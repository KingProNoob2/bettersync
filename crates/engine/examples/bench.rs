//! The benchmark suite for docs/PLAN.md §4, against the Docker test server.
//!
//! ```text
//! cargo run --release -p engine --example bench -- <scenario> [options]
//! ```
//!
//! Scenarios: `seed`, `upload`, `download`, `startup`, `idle`, `notify`,
//! `large`, `all`, and `gen` (only writes the small dataset to a local
//! folder, for timing other clients on the same files). Options: `--files N`, `--mb N`, `--runs N`, `--secs N`.
//! See docs/BENCHMARKS.md for what each measures, the results, and how to
//! run the same datasets with the official client.
//!
//! The datasets live on the server under `bench/`, so any client can sync
//! the same folders. Big ones are written straight into the server's data
//! folder and indexed with `occ files:scan`, which is much faster than
//! uploading them. Settings come from the environment:
//!
//! | Variable | Default |
//! |---|---|
//! | `BENCH_SERVER` | `http://localhost:8080` |
//! | `BENCH_USER`, `BENCH_PASSWORD` | the Docker server's throwaway test user |
//! | `BENCH_CONTAINER` | `bettersync-test-nextcloud-1` |
//! | `BENCH_DIR` | `target/bench` (local copies and `results.jsonl`) |

// A command-line tool: printing results is its job.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use engine::exec::{Event, ExecOptions, OpStatus};
use engine::ignore::IgnoreRules;
use engine::reconcile::Op;
use engine::remote::DavRemote;
use engine::runner::{FolderRunner, RunnerEvent, RunnerOptions};
use engine::sync::{Folder, Report, SyncOptions, sync_once};
use engine::watch::{LocalWatcher, PushWatcher};
use journal::Journal;
use nc_api::{Client, Url, login};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

struct Settings {
    server: Url,
    user: String,
    password: String,
    container: String,
    dir: PathBuf,
}

impl Settings {
    fn from_env() -> Res<Self> {
        let var = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
        let server =
            nc_api::client::normalize_server_url(&var("BENCH_SERVER", "http://localhost:8080"))?;
        Ok(Self {
            server,
            user: var("BENCH_USER", "alice"),
            password: var("BENCH_PASSWORD", "bettersync-alice-dev"),
            container: var("BENCH_CONTAINER", "bettersync-test-nextcloud-1"),
            dir: PathBuf::from(var("BENCH_DIR", "target/bench")),
        })
    }
}

struct Args {
    scenario: String,
    files: Option<usize>,
    mb: u64,
    runs: usize,
    secs: u64,
}

fn args() -> Res<Args> {
    let mut it = std::env::args().skip(1);
    let scenario = it.next().ok_or(
        "usage: bench <seed|upload|download|startup|idle|notify|large|all|gen> [--files N] [--mb N] [--runs N] [--secs N]",
    )?;
    let mut a = Args {
        scenario,
        files: None,
        mb: 1024,
        runs: 5,
        secs: 30,
    };
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--files" => a.files = Some(v.parse()?),
            "--mb" => a.mb = v.parse()?,
            "--runs" => a.runs = v.parse()?,
            "--secs" => a.secs = v.parse()?,
            _ => return Err(format!("unknown option {flag}").into()),
        }
    }
    Ok(a)
}

/// A logged-in client with its own app password, revoked when done.
struct Session {
    client: Client,
    bulk: bool,
    push: Option<Url>,
}

impl Session {
    async fn new(s: &Settings) -> Res<Self> {
        let creds = login::app_password_from_password(&s.server, &s.user, &s.password).await?;
        let (client, _) = Client::connect(&s.server, creds).await?;
        let caps = client.capabilities().await?;
        Ok(Self {
            client,
            bulk: caps.bulk_upload.is_some(),
            push: caps.notify_push.map(|n| n.websocket),
        })
    }

    fn remote(&self, base: &str) -> DavRemote {
        DavRemote::new(self.client.clone(), base, self.bulk)
    }

    async fn mkdirs(&self, path: &str) -> Res<()> {
        let mut cur = String::new();
        for part in path.split('/') {
            cur = if cur.is_empty() {
                part.to_owned()
            } else {
                format!("{cur}/{part}")
            };
            match self.client.mkcol(&cur).await {
                Ok(_) => {}
                Err(e) if e.status() == Some(405) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    async fn exists(&self, path: &str) -> bool {
        self.client.stat(path).await.is_ok()
    }

    async fn end(self) {
        let _ = self.client.revoke_app_password().await;
    }
}

/// One local copy: a folder, its journal, the sync options.
struct Copy {
    root: PathBuf,
    journal: Journal,
    rules: IgnoreRules,
}

impl Copy {
    /// `name` under the bench dir, emptied first if `fresh`.
    fn open(s: &Settings, name: &str, fresh: bool) -> Res<Self> {
        let base = s.dir.join(name);
        if fresh && base.exists() {
            std::fs::remove_dir_all(&base)?;
        }
        let root = base.join("files");
        std::fs::create_dir_all(&root)?;
        Ok(Self {
            journal: Journal::open(&base.join("journal.db"))?,
            root,
            rules: IgnoreRules::new("")?,
        })
    }

    fn folder(&self) -> Folder<'_> {
        Folder {
            root: self.root.clone(),
            journal: &self.journal,
            ignore: &self.rules,
        }
    }

    async fn sync(&self, remote: &DavRemote) -> Res<Report> {
        let opts = SyncOptions {
            exec: ExecOptions::default(),
            confirmed: true,
            // Generated files are brand new: don't wait for them to settle.
            min_age: Duration::ZERO,
            new_folder_limit: None,
            ..SyncOptions::default()
        };
        Ok(sync_once(
            &self.folder(),
            remote,
            &opts,
            &CancellationToken::new(),
            None,
        )
        .await?)
    }
}

/// Uploads and downloads done by a run.
fn transfers(r: &Report) -> (usize, usize) {
    let Some(o) = &r.outcome else {
        return (0, 0);
    };
    let done = |f: fn(&Op) -> bool| {
        r.plan
            .ops
            .iter()
            .zip(&o.status)
            .filter(|(p, s)| f(&p.op) && **s == OpStatus::Done)
            .count()
    };
    (
        done(|op| matches!(op, Op::Upload { .. })),
        done(|op| matches!(op, Op::Download { .. })),
    )
}

fn small_size(i: usize) -> usize {
    1024 + (i * 7919) % 7168
}

/// N small files (1–8 KB, 100 per folder), as `seed` makes on the server.
fn write_small(root: &Path, n: usize) -> Res<u64> {
    let mut bytes = 0;
    for i in 0..n {
        let dir = root.join(format!("d{:04}", i / 100));
        if i % 100 == 0 {
            std::fs::create_dir_all(&dir)?;
        }
        let size = small_size(i);
        bytes += size as u64;
        std::fs::write(
            dir.join(format!("f{i:06}.txt")),
            vec![b'a' + (i % 26) as u8; size],
        )?;
    }
    Ok(bytes)
}

fn small_dataset(n: usize) -> String {
    format!("bench/small-{n}")
}

/// Write the small dataset straight into the server's data folder and let
/// Nextcloud index it. Skipped if it's there.
async fn seed(s: &Settings, session: &Session, n: usize) -> Res<()> {
    let path = small_dataset(n);
    if session.exists(&path).await {
        println!("seed: {path} is already on the server");
        return Ok(());
    }
    let t = Instant::now();
    let dir = format!("/var/www/html/data/{}/files/{path}", s.user);
    let php = r#"$d=$argv[1]; $n=(int)$argv[2];
        for ($i = 0; $i < $n; $i++) {
            $dir = sprintf("%s/d%04d", $d, intdiv($i, 100));
            if ($i % 100 == 0) { @mkdir($dir, 0770, true); }
            $size = 1024 + ($i * 7919) % 7168;
            file_put_contents(sprintf("%s/f%06d.txt", $dir, $i), str_repeat(chr(97 + $i % 26), $size));
        }"#;
    docker(s, &["php", "-r", php, &dir, &n.to_string()])?;
    docker(
        s,
        &[
            "php",
            "occ",
            "files:scan",
            "-q",
            &format!("--path={}/files/{path}", s.user),
        ],
    )?;
    println!(
        "seed: {n} files in {path} ({:.1} s)",
        t.elapsed().as_secs_f64()
    );
    Ok(())
}

fn docker(s: &Settings, cmd: &[&str]) -> Res<()> {
    let out = Command::new("docker")
        .args(["exec", "-u", "www-data", &s.container])
        .args(cmd)
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "docker exec {}: {}",
            cmd.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

/// Process memory as the OS reports it: macOS's physical footprint (what
/// Activity Monitor shows), else the resident set.
fn memory_mb() -> Option<f64> {
    if cfg!(target_os = "macos") {
        let out = Command::new("footprint")
            .arg(std::process::id().to_string())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.contains("Footprint:"))?;
        let mut words = line.split("Footprint:").nth(1)?.split_whitespace();
        let n: f64 = words.next()?.parse().ok()?;
        Some(match words.next()? {
            "KB" => n / 1024.0,
            "MB" => n,
            "GB" => n * 1024.0,
            _ => n / (1024.0 * 1024.0),
        })
    } else {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let kb: f64 = status
            .lines()
            .find(|l| l.starts_with("VmRSS:"))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()?;
        Some(kb / 1024.0)
    }
}

/// CPU time used by this process so far (to 10 ms).
fn cpu_time() -> Duration {
    let secs = if cfg!(target_os = "linux") {
        // utime and stime, in clock ticks (100 a second on Linux).
        std::fs::read_to_string("/proc/self/stat")
            .ok()
            .and_then(|s| {
                let rest = s.rsplit_once(')')?.1;
                let f: Vec<&str> = rest.split_whitespace().collect();
                Some((f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?) / 100.0)
            })
    } else {
        // `ps` says [[hh:]mm:]ss.cc.
        Command::new("ps")
            .args(["-o", "time=", "-p", &std::process::id().to_string()])
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .split(':')
                    .try_fold(0.0, |acc, part| {
                        Some(acc * 60.0 + part.parse::<f64>().ok()?)
                    })
            })
    };
    Duration::from_secs_f64(secs.unwrap_or(0.0))
}

/// Sample [`memory_mb`] every second while `work` runs; the highest seen.
async fn with_peak_memory<T>(work: impl std::future::Future<Output = T>) -> (T, Option<f64>) {
    let peak = std::sync::Arc::new(std::sync::Mutex::new(None::<f64>));
    let stop = CancellationToken::new();
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        tokio::task::spawn_blocking(move || {
            while !stop.is_cancelled() {
                if let Some(m) = memory_mb() {
                    let mut p = peak.lock().unwrap();
                    *p = Some(p.map_or(m, |p: f64| p.max(m)));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        })
    };
    let out = work.await;
    stop.cancel();
    let _ = sampler.await;
    let p = *peak.lock().unwrap();
    (out, p)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Print a result and append it to `results.jsonl`.
fn record(s: &Settings, scenario: &str, fields: &[(&str, String)]) -> Res<()> {
    let shown: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
    println!("{scenario}: {}", shown.join("  "));
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let json: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("\"{k}\":\"{}\"", v.replace('"', "'")))
        .collect();
    let line = format!(
        "{{\"at\":{now},\"scenario\":\"{scenario}\",\"os\":\"{}\",{}}}\n",
        std::env::consts::OS,
        json.join(",")
    );
    std::fs::create_dir_all(&s.dir)?;
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(s.dir.join("results.jsonl"))?
        .write_all(line.as_bytes())?;
    Ok(())
}

fn rand_tag() -> String {
    format!("{:08x}", fastrand::u32(..))
}

/// Initial sync of N new local files to a new server folder.
async fn upload(s: &Settings, session: &Session, n: usize) -> Res<()> {
    let tag = rand_tag();
    let base = format!("bench/up-{n}-{tag}");
    session.mkdirs(&base).await?;
    let copy = Copy::open(s, &format!("up-{n}-{tag}"), true)?;
    let bytes = write_small(&copy.root, n)?;
    let remote = session.remote(&base);
    let t = Instant::now();
    let r = copy.sync(&remote).await?;
    let secs = t.elapsed().as_secs_f64();
    let done = transfers(&r).0;
    record(
        s,
        "upload",
        &[
            ("files", n.to_string()),
            ("uploaded", done.to_string()),
            ("bulk", session.bulk.to_string()),
            ("secs", format!("{secs:.1}")),
            ("files_per_s", format!("{:.0}", n as f64 / secs)),
            (
                "mb_per_s",
                format!("{:.1}", bytes as f64 / 1048576.0 / secs),
            ),
        ],
    )?;
    session.client.delete(&base, None).await?;
    std::fs::remove_dir_all(s.dir.join(format!("up-{n}-{tag}")))?;
    Ok(())
}

/// Initial sync of the seeded dataset into an empty folder. Keeps the copy
/// for `startup` and `idle`.
async fn download(s: &Settings, session: &Session, n: usize) -> Res<()> {
    seed(s, session, n).await?;
    let copy = Copy::open(s, &format!("copy-small-{n}"), true)?;
    let remote = session.remote(&small_dataset(n));
    let t = Instant::now();
    let r = copy.sync(&remote).await?;
    let secs = t.elapsed().as_secs_f64();
    let done = transfers(&r).1;
    let bytes: u64 = (0..n).map(|i| small_size(i) as u64).sum();
    // The next run only records what the server says now (new folder
    // ETags): do it here, so `startup` measures a quiet run.
    for _ in 0..3 {
        if copy.sync(&remote).await?.plan.ops.is_empty() {
            break;
        }
    }
    record(
        s,
        "download",
        &[
            ("files", n.to_string()),
            ("downloaded", done.to_string()),
            ("secs", format!("{secs:.1}")),
            ("files_per_s", format!("{:.0}", n as f64 / secs)),
            (
                "mb_per_s",
                format!("{:.1}", bytes as f64 / 1048576.0 / secs),
            ),
        ],
    )?;
    Ok(())
}

async fn ensure_copy(s: &Settings, session: &Session, n: usize) -> Res<()> {
    if !s.dir.join(format!("copy-small-{n}/journal.db")).exists() {
        println!("(first downloading the {n}-file dataset)");
        download(s, session, n).await?;
    }
    Ok(())
}

/// From "process start" (log in with the stored app password, open the
/// journal) to "up to date", with nothing changed.
async fn startup(s: &Settings, session: &Session, n: usize, runs: usize) -> Res<()> {
    ensure_copy(s, session, n).await?;
    let creds = session.client.credentials().clone();
    let mut times = Vec::new();
    let mut last = None;
    for _ in 0..runs {
        let t = Instant::now();
        let (client, _) = Client::connect(&s.server, creds.clone()).await?;
        let caps = client.capabilities().await?;
        let remote = DavRemote::new(client, &small_dataset(n), caps.bulk_upload.is_some());
        let copy = Copy::open(s, &format!("copy-small-{n}"), false)?;
        let r = copy.sync(&remote).await?;
        times.push(t.elapsed().as_secs_f64());
        if !r.plan.ops.is_empty() {
            println!(
                "startup: warning: the run wasn't quiet ({} ops)",
                r.plan.ops.len()
            );
        }
        last = Some(r);
    }
    let r = last.ok_or("no runs")?;
    record(
        s,
        "startup",
        &[
            ("files", n.to_string()),
            ("runs", runs.to_string()),
            ("median_secs", format!("{:.2}", median(times.clone()))),
            (
                "worst_secs",
                format!("{:.2}", times.iter().copied().fold(0.0, f64::max)),
            ),
            ("scanned", r.scanned.to_string()),
            ("listed_dirs", r.listed.to_string()),
        ],
    )?;
    Ok(())
}

/// The folder runner (watchers, notify_push, polling) on the dataset:
/// memory and CPU once it's up to date and nothing happens.
async fn idle(s: &Settings, session: &Session, n: usize, secs: u64) -> Res<()> {
    ensure_copy(s, session, n).await?;
    let copy = Copy::open(s, &format!("copy-small-{n}"), false)?;
    let remote = session.remote(&small_dataset(n));
    let (tx, rx) = mpsc::unbounded_channel();
    let _local = LocalWatcher::start(&copy.root, copy.rules.clone(), tx.clone())?;
    let _push = session
        .push
        .clone()
        .map(|ws| PushWatcher::start(ws, session.client.credentials().clone(), tx.clone()));
    let runner = FolderRunner::new(copy.folder(), &remote, RunnerOptions::default());
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let measure = async {
        // Up to date first.
        while let Some(e) = ev_rx.recv().await {
            if matches!(e, RunnerEvent::Finished(_)) {
                break;
            }
        }
        let after_first = memory_mb();
        // Then quiet: the follow-ups (notify_push connecting asks for a
        // check, folder ETags get recorded) are done when no run has
        // started for 15 s.
        let mut settle_runs = 0;
        while let Ok(Some(e)) = tokio::time::timeout(Duration::from_secs(15), ev_rx.recv()).await {
            if matches!(e, RunnerEvent::Started { .. }) {
                settle_runs += 1;
            }
        }
        let settled = memory_mb();
        let cpu0 = cpu_time();
        let mut runs = 0;
        let quiet = tokio::time::sleep(Duration::from_secs(secs));
        tokio::pin!(quiet);
        loop {
            tokio::select! {
                () = &mut quiet => break,
                e = ev_rx.recv() => if matches!(e, Some(RunnerEvent::Started { .. })) { runs += 1 },
            }
        }
        let cpu = cpu_time() - cpu0;
        let mem = memory_mb();
        cancel.cancel();
        (after_first, settle_runs, settled, mem, cpu, runs)
    };
    let (_, (after_first, settle_runs, settled, mem, cpu, runs)) =
        tokio::join!(runner.run(rx, Some(ev_tx), &cancel), measure);
    let mb = |m: Option<f64>| m.map_or("?".into(), |m| format!("{m:.1}"));
    record(
        s,
        "idle",
        &[
            ("files", n.to_string()),
            ("secs", secs.to_string()),
            ("memory_mb", mb(mem)),
            ("memory_after_first_run_mb", mb(after_first)),
            ("memory_when_quiet_mb", mb(settled)),
            ("runs_before_quiet", settle_runs.to_string()),
            ("cpu_ms", cpu.as_millis().to_string()),
            (
                "cpu_percent",
                format!("{:.3}", cpu.as_secs_f64() * 100.0 / secs as f64),
            ),
            ("runs_while_idle", runs.to_string()),
            ("notify_push", session.push.is_some().to_string()),
        ],
    )?;
    Ok(())
}

/// A file put on the server by another client: time until its download
/// starts here.
async fn notify(s: &Settings, session: &Session, runs: usize) -> Res<()> {
    let ws = session
        .push
        .clone()
        .ok_or("the server has no notify_push")?;
    let tag = rand_tag();
    let base = format!("bench/notify-{tag}");
    session.mkdirs(&base).await?;
    let other = Session::new(s).await?;
    let copy = Copy::open(s, &format!("notify-{tag}"), true)?;
    let remote = session.remote(&base);
    let (tx, rx) = mpsc::unbounded_channel();
    let _push = PushWatcher::start(ws, session.client.credentials().clone(), tx.clone());
    let runner = FolderRunner::new(copy.folder(), &remote, RunnerOptions::default());
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let measure = async {
        let mut times = Vec::new();
        let result: Res<()> = async {
            while let Some(e) = ev_rx.recv().await {
                if matches!(e, RunnerEvent::Finished(_)) {
                    break;
                }
            }
            // Let the websocket connect and authenticate.
            tokio::time::sleep(Duration::from_secs(2)).await;
            for i in 0..runs {
                other
                    .client
                    .put(
                        &format!("{base}/n{i}.txt"),
                        b"hello".to_vec(),
                        &nc_api::dav::PutOptions::default(),
                    )
                    .await?;
                let t = Instant::now();
                let started = tokio::time::timeout(Duration::from_secs(60), async {
                    while let Some(e) = ev_rx.recv().await {
                        if matches!(e, RunnerEvent::Exec(Event::Started { .. })) {
                            return true;
                        }
                    }
                    false
                })
                .await;
                if !matches!(started, Ok(true)) {
                    return Err("no download started within 60 s".into());
                }
                times.push(t.elapsed().as_secs_f64());
                // Let that run finish before the next file.
                while let Some(e) = ev_rx.recv().await {
                    if matches!(e, RunnerEvent::Finished(_)) {
                        break;
                    }
                }
            }
            Ok(())
        }
        .await;
        cancel.cancel();
        result.map(|()| times)
    };
    let (_, times) = tokio::join!(runner.run(rx, Some(ev_tx), &cancel), measure);
    let times = times?;
    record(
        s,
        "notify",
        &[
            ("runs", runs.to_string()),
            ("median_secs", format!("{:.2}", median(times.clone()))),
            (
                "worst_secs",
                format!("{:.2}", times.iter().copied().fold(0.0, f64::max)),
            ),
        ],
    )?;
    other.end().await;
    session.client.delete(&base, None).await?;
    std::fs::remove_dir_all(s.dir.join(format!("notify-{tag}")))?;
    Ok(())
}

/// One big file up, then down into a second copy.
async fn large(s: &Settings, session: &Session, mb: u64) -> Res<()> {
    let tag = rand_tag();
    let base = format!("bench/large-{tag}");
    session.mkdirs(&base).await?;
    let up = Copy::open(s, &format!("large-up-{tag}"), true)?;
    {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(up.root.join("big.bin"))?);
        let mut block = vec![0u8; 1 << 20];
        for _ in 0..mb {
            fastrand::fill(&mut block);
            f.write_all(&block)?;
        }
        f.flush()?;
    }
    let before = memory_mb();
    let remote = session.remote(&base);
    let t = Instant::now();
    let (r, up_peak) = with_peak_memory(up.sync(&remote)).await;
    r?;
    let up_secs = t.elapsed().as_secs_f64();
    let down = Copy::open(s, &format!("large-down-{tag}"), true)?;
    let t = Instant::now();
    let (r, down_peak) = with_peak_memory(down.sync(&remote)).await;
    r?;
    let down_secs = t.elapsed().as_secs_f64();
    let mb_text = |m: Option<f64>| m.map_or("?".into(), |m| format!("{m:.0}"));
    let same = std::fs::metadata(down.root.join("big.bin"))?.len() == mb << 20;
    record(
        s,
        "large",
        &[
            ("mb", mb.to_string()),
            ("upload_secs", format!("{up_secs:.1}")),
            ("upload_mb_per_s", format!("{:.0}", mb as f64 / up_secs)),
            ("download_secs", format!("{down_secs:.1}")),
            ("download_mb_per_s", format!("{:.0}", mb as f64 / down_secs)),
            ("memory_before_mb", mb_text(before)),
            ("upload_peak_memory_mb", mb_text(up_peak)),
            ("download_peak_memory_mb", mb_text(down_peak)),
            ("complete", same.to_string()),
        ],
    )?;
    session.client.delete(&base, None).await?;
    std::fs::remove_dir_all(s.dir.join(format!("large-up-{tag}")))?;
    std::fs::remove_dir_all(s.dir.join(format!("large-down-{tag}")))?;
    Ok(())
}

#[tokio::main]
async fn main() -> Res<()> {
    if let Ok(filter) = std::env::var("BETTERSYNC_LOG") {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::io::stderr)
            .init();
    }
    let a = args()?;
    let s = Settings::from_env()?;
    if a.scenario == "gen" {
        let n = a.files.unwrap_or(10_000);
        let dir = s.dir.join(format!("gen-{n}"));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        let bytes = write_small(&dir, n)?;
        println!(
            "gen: {n} files, {:.1} MB, in {}",
            bytes as f64 / 1048576.0,
            std::path::absolute(&dir)?.display()
        );
        return Ok(());
    }
    let session = Session::new(&s).await?;
    let result = async {
        match a.scenario.as_str() {
            "seed" => seed(&s, &session, a.files.unwrap_or(10_000)).await,
            "upload" => upload(&s, &session, a.files.unwrap_or(10_000)).await,
            "download" => download(&s, &session, a.files.unwrap_or(10_000)).await,
            "startup" => startup(&s, &session, a.files.unwrap_or(100_000), a.runs).await,
            "idle" => idle(&s, &session, a.files.unwrap_or(100_000), a.secs).await,
            "notify" => notify(&s, &session, a.runs).await,
            "large" => large(&s, &session, a.mb).await,
            "all" => {
                upload(&s, &session, a.files.unwrap_or(10_000)).await?;
                download(&s, &session, a.files.unwrap_or(10_000)).await?;
                let big = a.files.map_or(100_000, |f| f * 10);
                startup(&s, &session, big, a.runs).await?;
                idle(&s, &session, big, a.secs).await?;
                notify(&s, &session, a.runs).await?;
                large(&s, &session, a.mb).await
            }
            other => Err(format!("unknown scenario {other}").into()),
        }
    }
    .await;
    session.end().await;
    result
}
