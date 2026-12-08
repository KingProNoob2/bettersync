//! What a full run costs at the size of a real folder: 122 000 items
//! (100 000 files in 22 000 folders), against a temp dir and `testkit`'s
//! in-memory server. Peak heap, time and allocations of a run with nothing
//! changed, and of one where every server folder has a new ETag (as after
//! an upload into each). Takes about 15 s, so it doesn't run by default:
//!
//! ```text
//! cargo test --release -p engine --test scale -- --ignored --nocapture
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use engine::exec::{ExecOptions, Trash};
use engine::ignore::IgnoreRules;
use engine::local::{self, ScanOptions};
use engine::reconcile::Item;
use engine::sync::{Folder, SyncOptions, sync_once};
use journal::Journal;
use nc_api::RetryPolicy;
use testkit::{MemRemote, p};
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

const TOP: usize = 2000;
const SUB: usize = 10;
const FILES: usize = 5;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "15 s: run with --release -- --ignored"]
#[allow(clippy::print_stderr)]
async fn a_large_folder() {
    let t0 = std::time::Instant::now();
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
    let mut dirs = Vec::new();
    remote.with(|s| {
        for t in 0..TOP {
            let top = format!("Projects {t}");
            s.mkdir(&p(&top)).unwrap();
            std::fs::create_dir(root.join(&top)).unwrap();
            dirs.push(top.clone());
            for d in 0..SUB {
                let sub = format!("{top}/some-sub-folder-{d:02}");
                s.mkdir(&p(&sub)).unwrap();
                std::fs::create_dir(root.join(&sub)).unwrap();
                dirs.push(sub.clone());
                for f in 0..FILES {
                    let file = format!("{sub}/a-file-with-a-longer-name-{f:06}.txt");
                    s.write(&p(&file), "x").unwrap();
                    std::fs::write(root.join(&file), "x").unwrap();
                }
            }
        }
    });
    let rules = IgnoreRules::new("").unwrap();
    let scan = local::scan(&root, &p(""), &rules, &ScanOptions::default()).unwrap();
    let server: std::collections::HashMap<_, _> = remote
        .server()
        .snapshot()
        .into_iter()
        .map(|r| (r.path.clone(), r))
        .collect();
    let rows: Vec<journal::Op> = scan
        .entries
        .iter()
        .map(|e| {
            let r = &server[&e.path];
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
    drop(server);
    drop(scan);
    eprintln!("setup: {items} items in {:?}", t0.elapsed());
    let folder = Folder {
        root: root.clone(),
        journal: &journal,
        ignore: &rules,
    };
    let run = |label: &'static str| {
        let folder = &folder;
        let remote = &remote;
        let opts = &opts;
        async move {
            let cancel = CancellationToken::new();
            let before = LIVE.load(Ordering::Relaxed);
            PEAK.store(before, Ordering::Relaxed);
            let allocs = ALLOCS.load(Ordering::Relaxed);
            let t = std::time::Instant::now();
            let report = sync_once(folder, remote, opts, &cancel, None)
                .await
                .unwrap();
            eprintln!(
                "{label}: {:?}, peak {} MB, {} allocations, {} ops, listed {}, hashed {}",
                t.elapsed(),
                PEAK.load(Ordering::Relaxed).saturating_sub(before) >> 20,
                ALLOCS.load(Ordering::Relaxed) - allocs,
                report.plan.ops.len(),
                report.listed,
                report.hashed
            );
            report
        }
    };
    for _ in 0..3 {
        if run("settle").await.plan.ops.is_empty() {
            break;
        }
    }
    let quiet = run("full run, nothing changed").await;
    assert!(quiet.plan.ops.is_empty(), "not settled");
    remote.with(|s| {
        for d in &dirs {
            s.set_etag(&p(d), "changed");
        }
        s.set_etag(&p(""), "changed-root");
    });
    let changed = run("full run, every server folder changed").await;
    // Only the folders' new ETags to record.
    assert_eq!(changed.plan.ops.len(), dirs.len());
    assert!(changed.clean(), "{:#?}", changed.outcome);
    let after = run("full run after").await;
    assert!(after.plan.ops.is_empty(), "{:#?}", after.plan.ops);
}
