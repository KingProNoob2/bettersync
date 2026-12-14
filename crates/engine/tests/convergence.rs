//! Property tests: random trees, random edits on both sides, then sync to
//! quiescence. Checked every time:
//!
//! 1. Every op the planner emits can run (no failed preconditions).
//! 2. Syncing settles: within a few runs a plan has no ops, and a further
//!    run still has none.
//! 3. Both sides agree, apart from items in conflict or with a problem.
//! 4. Nothing new is lost: every file content written since the last sync
//!    still exists on one side or in a trash.
//! 5. Leaving out settled folders (`reconcile::trim`) doesn't change the
//!    plan.
//!
//! More cases: `PROPTEST_CASES=5000 cargo test --release -p engine --test convergence`.

use std::collections::BTreeSet;

use engine::reconcile::{Kind, Plan};
use proptest::prelude::*;
use testkit::{SyncPath, World, p};

/// Paths over a small set of names, so edits collide often.
fn path() -> impl Strategy<Value = String> {
    let name = prop::sample::select(vec!["a", "b", "c", "A", "d"]);
    prop::collection::vec(name, 1..=3).prop_map(|v| v.join("/"))
}

#[derive(Debug, Clone)]
enum Edit {
    Write(String),
    /// Editor-style save (new inode); local only.
    Replace(String),
    Touch(String),
    Mkdir(String),
    Remove(String),
    Rename(String, String),
    /// Write with a checksum, as another BetterSync would (remote only).
    WriteWithChecksum(String),
    /// Edits of existing items, picked by index into the side's sorted
    /// listing (so they mostly succeed).
    WriteAt(usize),
    RemoveAt(usize),
    /// Move item `.0` into the directory at index `.2` (or the root) under
    /// name `.1`.
    MoveAt(usize, String, Option<usize>),
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        3 => path().prop_map(Edit::Write),
        1 => path().prop_map(Edit::Replace),
        1 => path().prop_map(Edit::Touch),
        2 => path().prop_map(Edit::Mkdir),
        2 => path().prop_map(Edit::Remove),
        3 => (path(), path()).prop_map(|(a, b)| Edit::Rename(a, b)),
        1 => path().prop_map(Edit::WriteWithChecksum),
        3 => any::<usize>().prop_map(Edit::WriteAt),
        2 => any::<usize>().prop_map(Edit::RemoveAt),
        4 => (any::<usize>(), prop::sample::select(vec!["a", "b", "c", "A", "d", "e"]), prop::option::of(any::<usize>()))
            .prop_map(|(i, n, d)| Edit::MoveAt(i, n.to_owned(), d)),
    ]
}

#[derive(Debug, Clone)]
struct Case {
    case_insensitive: bool,
    initial: Vec<(String, bool)>,
    local: Vec<Edit>,
    remote: Vec<Edit>,
    /// Applied to both sides (same or diverging renames, deletes, edits).
    both: Vec<Edit>,
}

fn case() -> impl Strategy<Value = Case> {
    (
        any::<bool>(),
        prop::collection::vec((path(), any::<bool>()), 0..12),
        prop::collection::vec(edit(), 0..10),
        prop::collection::vec(edit(), 0..10),
        prop::collection::vec(edit(), 0..3),
    )
        .prop_map(|(case_insensitive, initial, local, remote, both)| Case {
            case_insensitive,
            initial,
            local,
            remote,
            both,
        })
}

struct Content(usize);

impl Content {
    fn next(&mut self) -> String {
        self.0 += 1;
        format!("content-{}", self.0)
    }
}

/// The `i`th item of a sorted listing, and the target of a `MoveAt`.
fn pick(items: &[(SyncPath, Kind)], i: usize) -> Option<&SyncPath> {
    (!items.is_empty()).then(|| &items[i % items.len()].0)
}

fn move_target(items: &[(SyncPath, Kind)], name: &str, dir: Option<usize>) -> SyncPath {
    let dirs: Vec<(SyncPath, Kind)> = items
        .iter()
        .filter(|(_, k)| *k == Kind::Dir)
        .cloned()
        .collect();
    let parent = dir
        .and_then(|d| pick(&dirs, d).cloned())
        .unwrap_or_default();
    parent.join(name).expect("valid name")
}

fn local_items(w: &World) -> Vec<(SyncPath, Kind)> {
    let mut v: Vec<_> = w.local.nodes().map(|n| (n.path.clone(), n.kind)).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn remote_items(w: &World) -> Vec<(SyncPath, Kind)> {
    let mut v: Vec<_> = w.remote.nodes().map(|n| (n.path.clone(), n.kind)).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// Apply edits; failing ones (missing parent, existing target) are
/// skipped, like a user who couldn't do that.
fn apply_local(w: &mut World, edits: &[Edit], c: &mut Content) {
    for e in edits {
        let items = local_items(w);
        let _ = match e {
            Edit::WriteAt(i) => match pick(&items, *i) {
                Some(x) => w.local.write(x, &c.next()),
                None => Ok(()),
            },
            Edit::RemoveAt(i) => match pick(&items, *i) {
                Some(x) => w.local.remove(x),
                None => Ok(()),
            },
            Edit::MoveAt(i, name, dir) => match pick(&items, *i) {
                Some(x) => w.local.rename(x, &move_target(&items, name, *dir)),
                None => Ok(()),
            },
            Edit::Write(x) | Edit::WriteWithChecksum(x) => w.local.write(&p(x), &c.next()),
            Edit::Replace(x) => w.local.replace(&p(x), &c.next()),
            Edit::Touch(x) => w.local.touch(&p(x)),
            Edit::Mkdir(x) => w.local.mkdir(&p(x)),
            Edit::Remove(x) => w.local.remove(&p(x)),
            Edit::Rename(a, b) => w.local.rename(&p(a), &p(b)),
        };
    }
}

fn apply_remote(w: &mut World, edits: &[Edit], c: &mut Content) {
    for e in edits {
        let items = remote_items(w);
        let _ = match e {
            Edit::WriteAt(i) => match pick(&items, *i) {
                Some(x) => w.remote.write(x, &c.next()),
                None => Ok(()),
            },
            Edit::RemoveAt(i) => match pick(&items, *i) {
                Some(x) => w.remote.remove(x),
                None => Ok(()),
            },
            Edit::MoveAt(i, name, dir) => match pick(&items, *i) {
                Some(x) => w.remote.rename(x, &move_target(&items, name, *dir)),
                None => Ok(()),
            },
            Edit::Write(x) | Edit::Replace(x) => w.remote.write(&p(x), &c.next()),
            Edit::WriteWithChecksum(x) => {
                let content = c.next();
                let sum = testkit::checksum(&content);
                w.remote.put(&p(x), &content, None, Some(sum))
            }
            Edit::Touch(_) => Ok(()),
            Edit::Mkdir(x) => w.remote.mkdir(&p(x)),
            Edit::Remove(x) => w.remote.remove(&p(x)),
            Edit::Rename(a, b) => w.remote.rename(&p(a), &p(b)),
        };
    }
}

/// The initial tree, with missing parent folders created.
fn seed(w: &mut World, initial: &[(String, bool)], c: &mut Content) {
    for (path, is_dir) in initial {
        let path = p(path);
        let mut parents = vec![];
        let mut cur = path.parent();
        while let Some(d) = cur {
            if d.is_root() {
                break;
            }
            parents.push(d.clone());
            cur = d.parent();
        }
        for d in parents.into_iter().rev() {
            let _ = w.local.mkdir(&d);
        }
        let _ = if *is_dir {
            w.local.mkdir(&path)
        } else {
            w.local.write(&path, &c.next())
        };
    }
}

fn contents_now(w: &World) -> BTreeSet<String> {
    w.local
        .nodes()
        .filter(|n| n.kind == Kind::File)
        .map(|n| n.content.clone())
        .chain(
            w.remote
                .nodes()
                .filter(|n| n.kind == Kind::File)
                .map(|n| n.content.clone()),
        )
        .collect()
}

/// Paths left out of the comparison: everything in conflict or with a
/// problem, on any side.
fn skipped(plan: &Plan) -> Vec<SyncPath> {
    let mut skip = vec![];
    for c in &plan.conflicts {
        skip.push(c.path.clone());
        skip.extend(c.local.as_ref().map(|l| l.path.clone()));
        skip.extend(c.remote.as_ref().map(|r| r.path.clone()));
        skip.extend(c.base.as_ref().map(|b| b.path.clone()));
    }
    for h in &plan.held {
        skip.extend(h.local.clone());
        skip.extend(h.remote.clone());
    }
    for pr in &plan.problems {
        skip.push(pr.path.clone());
        skip.extend(pr.local.clone());
        skip.extend(pr.remote.clone());
    }
    skip
}

/// Both sides hold the same files and directories, except skipped
/// subtrees; a directory may be missing on one side only if something
/// skipped is inside it (it's kept for that).
fn check_agreement(w: &World, skip: &[SyncPath]) -> Result<(), String> {
    use std::collections::BTreeMap;
    let in_skip = |p: &SyncPath| skip.iter().any(|s| s == p || s.is_ancestor_of(p));
    let holds_skip = |p: &SyncPath| skip.iter().any(|s| p.is_ancestor_of(s));
    let key = |p: &SyncPath| {
        if w.local.case_insensitive {
            p.case_key()
        } else {
            p.as_str().to_owned()
        }
    };
    let local: BTreeMap<String, (SyncPath, Kind, String)> = w
        .local
        .nodes()
        .filter(|n| w.visible(&n.path, n.kind == Kind::Dir) && !in_skip(&n.path))
        .map(|n| (key(&n.path), (n.path.clone(), n.kind, n.content.clone())))
        .collect();
    let remote: BTreeMap<String, (SyncPath, Kind, String)> = w
        .remote
        .nodes()
        .filter(|n| w.visible(&n.path, n.kind == Kind::Dir) && !in_skip(&n.path))
        .map(|n| (key(&n.path), (n.path.clone(), n.kind, n.content.clone())))
        .collect();
    let mut diff = vec![];
    let keys: BTreeSet<&String> = local.keys().chain(remote.keys()).collect();
    for k in keys {
        let (l, r) = (local.get(k), remote.get(k));
        let same = match (l, r) {
            (Some(a), Some(b)) => a.1 == b.1 && a.2 == b.2,
            _ => false,
        };
        if same {
            continue;
        }
        let kept_dir = |x: Option<&(SyncPath, Kind, String)>| {
            x.is_none_or(|(p, kind, _)| *kind == Kind::Dir && holds_skip(p))
        };
        if kept_dir(l) && kept_dir(r) {
            continue;
        }
        diff.push(format!("{k}: local {l:?} remote {r:?}"));
    }
    if diff.is_empty() {
        Ok(())
    } else {
        Err(diff.join("\n"))
    }
}

fn run(case: &Case) -> Result<(), TestCaseError> {
    let mut w = World::new(case.case_insensitive);
    // Plan as the engine does, skipping server folders whose ETag didn't
    // change: the journal must know everything in them.
    w.skip_unchanged = true;
    let mut c = Content(0);
    // Initial state, created locally and synced.
    seed(&mut w, &case.initial, &mut c);
    w.sync_until_quiet(6).map_err(TestCaseError::fail)?;
    let before = contents_now(&w);

    apply_local(&mut w, &case.local, &mut c);
    apply_remote(&mut w, &case.remote, &mut c);
    apply_local(&mut w, &case.both, &mut c);
    apply_remote(&mut w, &case.both, &mut c);
    let fresh: BTreeSet<String> = contents_now(&w).difference(&before).cloned().collect();
    // Leaving out settled folders, and not listing unchanged server
    // folders, changes nothing.
    prop_assert_eq!(w.plan_with(true), w.plan_with(false));

    let plan = w.sync_until_quiet(6).map_err(TestCaseError::fail)?;
    // A further run still has nothing to do, and the same conflicts.
    let (again, failures) = w.sync();
    prop_assert!(
        failures.is_empty() && again.ops.is_empty(),
        "second run: {:#?}",
        again.ops
    );
    prop_assert_eq!(&again.conflicts, &plan.conflicts);

    if plan.guard.is_none() {
        check_agreement(&w, &skipped(&plan)).map_err(|d| {
            TestCaseError::fail(format!(
                "sides differ:\n{d}\nconflicts: {:#?}\nproblems: {:#?}",
                plan.conflicts, plan.problems
            ))
        })?;
    }

    if plan.conflicts.is_empty()
        && plan.problems.is_empty()
        && plan.held.is_empty()
        && plan.guard.is_none()
    {
        prop_assert!(
            plan.complete,
            "nothing held back, but the plan isn't complete"
        );
    }

    let everywhere = w.all_contents();
    for content in &fresh {
        prop_assert!(everywhere.contains_key(content), "lost {content}");
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct RacyCase {
    base: Case,
    /// Edits that land after planning, before the plan runs.
    local_during: Vec<Edit>,
    remote_during: Vec<Edit>,
}

fn racy_case() -> impl Strategy<Value = RacyCase> {
    (
        case(),
        prop::collection::vec(edit(), 0..4),
        prop::collection::vec(edit(), 0..4),
    )
        .prop_map(|(base, local_during, remote_during)| RacyCase {
            base,
            local_during,
            remote_during,
        })
}

/// Edits racing with the executor: ops may fail their guards, but nothing
/// is lost and later runs still converge.
fn run_racy(case: &RacyCase) -> Result<(), TestCaseError> {
    let mut w = World::new(case.base.case_insensitive);
    let mut c = Content(0);
    seed(&mut w, &case.base.initial, &mut c);
    w.sync_until_quiet(6).map_err(TestCaseError::fail)?;
    let before = contents_now(&w);
    apply_local(&mut w, &case.base.local, &mut c);
    apply_remote(&mut w, &case.base.remote, &mut c);
    apply_local(&mut w, &case.base.both, &mut c);
    apply_remote(&mut w, &case.base.both, &mut c);

    let plan = w.plan();
    prop_assert_eq!(&plan, &w.plan_with(false));
    apply_local(&mut w, &case.local_during, &mut c);
    apply_remote(&mut w, &case.remote_during, &mut c);
    let fresh: BTreeSet<String> = contents_now(&w).difference(&before).cloned().collect();
    // Failures are expected here: the guards refuse stale ops.
    let _ = w.apply(&plan);
    let everywhere = w.all_contents();
    for content in &fresh {
        prop_assert!(
            everywhere.contains_key(content),
            "lost {content} while racing"
        );
    }

    let plan = w.sync_until_quiet(6).map_err(TestCaseError::fail)?;
    if plan.guard.is_none() {
        check_agreement(&w, &skipped(&plan))
            .map_err(|d| TestCaseError::fail(format!("sides differ:\n{d}")))?;
    }
    let everywhere = w.all_contents();
    for content in &fresh {
        prop_assert!(everywhere.contains_key(content), "lost {content}");
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(512),
        max_shrink_iters: 20_000,
        ..ProptestConfig::default()
    })]

    #[test]
    fn random_edits_converge_without_loss(case in case()) {
        run(&case)?;
    }

    #[test]
    fn edits_during_a_run_lose_nothing(case in racy_case()) {
        run_racy(&case)?;
    }
}

/// What the random cases exercise (run with `--ignored --nocapture`).
#[test]
#[ignore = "statistics"]
fn coverage_statistics() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    use std::collections::BTreeMap;
    let mut runner = TestRunner::deterministic();
    let mut stats: BTreeMap<String, usize> = BTreeMap::new();
    let cases = 5000;
    for _ in 0..cases {
        let case = case().new_tree(&mut runner).unwrap().current();
        let mut w = World::new(case.case_insensitive);
        let mut c = Content(0);
        seed(&mut w, &case.initial, &mut c);
        w.sync_until_quiet(6).unwrap();
        apply_local(&mut w, &case.local, &mut c);
        apply_remote(&mut w, &case.remote, &mut c);
        apply_local(&mut w, &case.both, &mut c);
        apply_remote(&mut w, &case.both, &mut c);
        let plan = w.plan();
        let mut seen = BTreeSet::new();
        for o in &plan.ops {
            let name = format!("{:?}", o.op);
            seen.insert(format!(
                "op {}",
                name.split([' ', '{']).next().unwrap_or("")
            ));
        }
        for cf in &plan.conflicts {
            let name = format!("{:?}", cf.kind);
            seen.insert(format!(
                "conflict {}",
                name.split([' ', '{']).next().unwrap_or("")
            ));
        }
        for pr in &plan.problems {
            let name = format!("{:?}", pr.kind);
            seen.insert(format!(
                "problem {}",
                name.split([' ', '{', '(']).next().unwrap_or("")
            ));
        }
        if !plan.held.is_empty() {
            seen.insert("held".into());
        }
        if let Some(g) = &plan.guard {
            let name = format!("{g:?}");
            seen.insert(format!(
                "guard {}",
                name.split([' ', '{']).next().unwrap_or("")
            ));
        }
        if plan.ops.is_empty() {
            seen.insert("no ops".into());
        }
        for s in seen {
            *stats.entry(s).or_default() += 1;
        }
    }
    #[allow(clippy::print_stderr)]
    for (k, v) in stats {
        eprintln!("{k:30} {v:5} of {cases}");
    }
}
