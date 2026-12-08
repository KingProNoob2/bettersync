//! What one sync run costs per file, in memory and allocations, against a
//! temp dir and `testkit`'s in-memory server.
//!
//! The 100k-file numbers come from the benchmark suite (`examples/bench.rs`,
//! docs/BENCHMARKS.md), which needs the Docker server. This is the small,
//! quick version: it counts what the process allocates during a run (all
//! threads), at two folder sizes, and takes the difference per file, which
//! leaves out fixed costs like the scanner's threads. A run that holds every
//! file several times over shows up here in a second or two.
//! `--nocapture` prints the numbers.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use engine::exec::{ExecOptions, Trash};
use engine::ignore::IgnoreRules;
use engine::local::{self, ScanOptions};
use engine::reconcile::{Item, Op};
use engine::sync::{Folder, LocalScope, Report, SyncOptions, sync_once};
use journal::Journal;
use nc_api::RetryPolicy;
use testkit::{MemRemote, SyncPath, p};
use tokio_util::sync::CancellationToken;

/// The system allocator, counting live bytes, their peak and allocations.
#[derive(Debug)]
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    let now = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: forwards to `System` unchanged; only counts.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grew(layout.size());
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            if new_size >= layout.size() {
                grew(new_size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The counts are for the whole process: one test at a time.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Subfolders per top folder, files per subfolder (like the benchmark's
/// 100 files per folder, halved).
const SUB: usize = 10;
const FILES: usize = 50;

struct Site {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    journal: Journal,
    remote: MemRemote,
    rules: IgnoreRules,
    opts: SyncOptions,
    /// Files and folders.
    items: usize,
}

/// What a run cost.
#[derive(Debug, Clone, Copy)]
struct Cost {
    /// Highest live heap during the run, above what was live before it.
    peak: usize,
    /// Allocations made.
    allocs: usize,
}

impl Site {
    /// `top` top folders, each with `SUB` subfolders of `FILES` files, on
    /// both sides and in the journal, as a sync would have left them.
    async fn new(top: usize) -> Self {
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
            case_sensitive: Some(false),
            ..SyncOptions::default()
        };
        let remote = MemRemote::default();
        remote.with(|s| {
            for t in 0..top {
                let top = format!("Photos {t}");
                s.mkdir(&p(&top)).unwrap();
                std::fs::create_dir(root.join(&top)).unwrap();
                for d in 0..SUB {
                    let sub = format!("{top}/2024-album-{d:02}");
                    s.mkdir(&p(&sub)).unwrap();
                    std::fs::create_dir(root.join(&sub)).unwrap();
                    for f in 0..FILES {
                        let file = format!("{sub}/IMG_{f:06}.jpg");
                        s.write(&p(&file), "x").unwrap();
                        std::fs::write(root.join(&file), "x").unwrap();
                    }
                }
            }
        });
        // The journal, as the first sync would have written it.
        let rules = IgnoreRules::new("").unwrap();
        let scan = local::scan(&root, &p(""), &rules, &ScanOptions::default()).unwrap();
        let server = remote.server().snapshot();
        let rows: Vec<journal::Op> = scan
            .entries
            .iter()
            .map(|e| {
                let r = server.iter().find(|r| r.path == e.path).unwrap();
                journal::Op::Put(Item {
                    path: e.path.clone(),
                    kind: e.kind,
                    local: Some(engine::reconcile::LocalItem::from(e).state()),
                    remote: Some(r.state()),
                    checksum: r.checksum.clone(),
                })
            })
            .collect();
        let items = rows.len();
        journal.write(rows).await.unwrap();
        let site = Self {
            _tmp: tmp,
            root,
            journal,
            remote,
            rules,
            opts,
            items,
        };
        site.quiet().await;
        site
    }

    async fn run(&self, scope: LocalScope) -> (Report, Cost) {
        let folder = Folder {
            root: self.root.clone(),
            journal: &self.journal,
            ignore: &self.rules,
        };
        let opts = SyncOptions {
            local_scope: scope,
            ..self.opts.clone()
        };
        let cancel = CancellationToken::new();
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let allocs = ALLOCS.load(Ordering::Relaxed);
        let report = sync_once(&folder, &self.remote, &opts, &cancel, None)
            .await
            .unwrap();
        let cost = Cost {
            peak: PEAK.load(Ordering::Relaxed).saturating_sub(before),
            allocs: ALLOCS.load(Ordering::Relaxed) - allocs,
        };
        (report, cost)
    }

    /// Full runs until one has nothing to do. (A changed folder's new
    /// state is recorded by the run after the change.)
    async fn quiet(&self) {
        for _ in 0..3 {
            let report = self.run(LocalScope::Full).await.0;
            assert!(report.clean(), "{:#?}", report.plan);
            if report.plan.ops.is_empty() {
                return;
            }
        }
        panic!("not quiet after 3 runs");
    }

    /// The costs of a full run, a server check and a run with one change
    /// on each side, in that order.
    async fn costs(&self) -> [Cost; 3] {
        // Nothing changed, everything scanned and checked.
        let (_, full) = self.run(LocalScope::Full).await;

        // A server check (notify_push connecting): nothing local is dirty.
        let (check, server_check) = self.run(LocalScope::Dirs(BTreeSet::new())).await;
        assert!(check.plan.ops.is_empty(), "{:#?}", check.plan.ops);
        assert_eq!(check.listed, 1, "only the root is listed");

        // One file changed on the server, one locally.
        self.remote
            .with(|s| s.write(&p("Photos 1/2024-album-07/IMG_000003.jpg"), "server"))
            .unwrap();
        std::fs::write(
            self.root.join("Photos 0/2024-album-04/IMG_000010.jpg"),
            "local edit",
        )
        .unwrap();
        let dirty = BTreeSet::from([p("Photos 0/2024-album-04")]);
        let (one, one_change) = self.run(LocalScope::Dirs(dirty)).await;
        let transfers = one
            .plan
            .ops
            .iter()
            .filter(|o| matches!(o.op, Op::Upload { .. } | Op::Download { .. }))
            .count();
        assert_eq!(transfers, 2, "{:#?}", one.plan.ops);
        assert!(one.clean(), "{:#?}", one.outcome);

        self.quiet().await;
        [full, server_check, one_change]
    }
}

#[tokio::test]
#[allow(clippy::print_stderr)]
async fn a_run_costs_little_per_file_when_little_changed() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let small = Site::new(2).await;
    let large = Site::new(6).await;
    let small_costs = small.costs().await;
    let large_costs = large.costs().await;
    let files = large.items - small.items;

    let names = [
        "full run, nothing changed",
        "server check",
        "one change on each side",
    ];
    let mut per_file = [(0, 0.0); 3];
    for (i, name) in names.iter().enumerate() {
        let (s, l) = (small_costs[i], large_costs[i]);
        let bytes = l.peak.saturating_sub(s.peak) / files;
        let allocs = l.allocs.saturating_sub(s.allocs) as f64 / files as f64;
        per_file[i] = (bytes, allocs);
        eprintln!(
            "{name}: {bytes} B and {allocs:.1} allocations per item \
             (peak {} KB with {} items, {} KB with {})",
            s.peak / 1024,
            small.items,
            l.peak / 1024,
            large.items,
        );
    }

    // Generous limits: what the journal and the local scan need for each
    // file, not several copies of everything (it was 1.7 KB and 85
    // allocations per item before runs left out settled folders).
    let [full, check, one] = per_file;
    assert!(full.0 < 800 && full.1 < 25.0, "full run: {full:?}");
    assert!(check.0 < 500 && check.1 < 12.0, "server check: {check:?}");
    assert!(one.0 < 500 && one.1 < 12.0, "one change: {one:?}");
}

/// After uploads into every folder (from this client: the journal has the
/// files already), each server folder has a new ETag and nothing else
/// changed. The run records the new ETags without holding every file.
#[tokio::test]
#[allow(clippy::print_stderr)]
async fn folders_with_only_a_new_etag_cost_little_per_file() {
    async fn cost(site: &Site) -> (usize, Cost) {
        let dirs: Vec<SyncPath> = site.remote.with(|s| {
            s.nodes()
                .filter(|n| n.kind == engine::reconcile::Kind::Dir)
                .map(|n| n.path.clone())
                .collect()
        });
        site.remote.with(|s| {
            for d in &dirs {
                s.set_etag(d, "after-uploads");
            }
        });
        let (report, cost) = site.run(LocalScope::Full).await;
        assert!(report.clean(), "{:#?}", report.outcome);
        assert_eq!(report.listed, dirs.len() + 1, "every folder listed");
        let records = report
            .plan
            .ops
            .iter()
            .filter(|o| matches!(o.op, Op::Record { .. }))
            .count();
        assert_eq!(records, dirs.len(), "{:#?}", report.plan.ops);
        assert_eq!(records, report.plan.ops.len());
        let (after, _) = site.run(LocalScope::Full).await;
        assert!(after.plan.ops.is_empty(), "{:#?}", after.plan.ops);
        (dirs.len(), cost)
    }
    let _turn = ONE_AT_A_TIME.lock().await;
    let small = Site::new(2).await;
    let large = Site::new(6).await;
    let (_, s) = cost(&small).await;
    let (_, l) = cost(&large).await;
    let files = large.items - small.items;
    let bytes = l.peak.saturating_sub(s.peak) / files;
    eprintln!("every folder with a new ETag: {bytes} B per item");
    // Was about 1.7 KB, as if nothing were settled. Now about 600 B on
    // macOS and Linux and 800 B on Windows (its allocator rounds up more).
    assert!(bytes < 1100, "{bytes} B per item");
}
