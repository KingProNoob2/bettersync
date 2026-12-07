//! Unit tests for what the decision-table and property tests
//! (`crates/engine/tests/`) don't reach directly: hash candidates, scopes,
//! and speed at 100k items.

use std::time::Instant;

use super::*;

fn p(s: &str) -> SyncPath {
    SyncPath::new(s).unwrap()
}

fn local(path: &str, kind: Kind, inode: u64, size: u64, mtime_ns: i64) -> LocalItem {
    LocalItem {
        path: p(path),
        kind,
        size,
        mtime_ns,
        device: 1,
        inode,
        checksum: None,
    }
}

fn remote(path: &str, kind: Kind, id: u64, etag: &str, size: u64) -> RemoteItem {
    RemoteItem {
        path: p(path),
        kind,
        file_id: format!("{id}"),
        etag: etag.into(),
        mtime: 1_700_000_000,
        size,
        permissions: "RGDNVWCK".into(),
        checksum: None,
    }
}

fn base(l: &LocalItem, r: &RemoteItem) -> Item {
    Item {
        path: l.path.clone(),
        kind: l.kind,
        local: Some(l.state()),
        remote: Some(r.state()),
        checksum: None,
    }
}

struct Fixture {
    scope: SyncPath,
    base: Vec<Item>,
    local: Vec<LocalItem>,
    remote: Vec<RemoteItem>,
    rules: IgnoreRules,
}

impl Fixture {
    fn new() -> Self {
        Self {
            scope: SyncPath::root(),
            base: vec![],
            local: vec![],
            remote: vec![],
            rules: IgnoreRules::with_case("", false).unwrap(),
        }
    }

    /// A file in sync on both sides.
    fn synced(&mut self, path: &str, id: u64) {
        let l = local(path, Kind::File, id, 10, 1_000_000_000 * 1_700_000_000);
        let r = remote(path, Kind::File, id, &format!("e{id}"), 10);
        self.base.push(base(&l, &r));
        self.local.push(l);
        self.remote.push(r);
    }

    fn input(&self) -> Input<'_> {
        Input {
            scope: &self.scope,
            base: &self.base,
            local: &self.local,
            local_unknown: &[],
            remote: &self.remote,
            remote_unknown: &[],
            local_kept: &[],
            remote_scope_permissions: "RGDNVCK",
            journal_total: self.base.len(),
        }
    }

    fn opts(&self) -> Options<'_> {
        let mut o = Options::new(&self.rules);
        o.case_insensitive = false;
        o.windows_names = false;
        o
    }
}

#[test]
fn hash_candidates_are_the_ambiguous_files() {
    let mut f = Fixture::new();
    f.synced("touched", 1);
    f.synced("grown", 2);
    f.synced("both", 3);
    f.synced("same", 4);
    // Touched: same size, new mtime. Maybe unchanged: hash it.
    f.local[0].mtime_ns += 5;
    // Grew: certainly changed, remote untouched: no need to hash.
    f.local[1].size = 99;
    // Changed on both sides: hash to tell a conflict from equal content.
    f.local[2].size = 99;
    f.remote[2].etag = "new".into();
    // Created on both sides with the same size.
    f.local.push(local("new", Kind::File, 50, 7, 1));
    f.remote.push(remote("new", Kind::File, 50, "x", 7));
    let mut got = hash_candidates(&f.input(), &f.opts());
    got.sort();
    assert_eq!(got, [p("both"), p("new"), p("touched")]);
}

#[test]
fn subtree_scope_only_sees_its_items() {
    let mut f = Fixture::new();
    f.scope = p("dir");
    let dl = local("dir", Kind::Dir, 1, 0, 0);
    let dr = remote("dir", Kind::Dir, 1, "d", 0);
    f.base.push(base(&dl, &dr));
    f.synced("dir/a", 2);
    f.synced("outside", 3);
    // Outside the scope and missing locally: not this run's business.
    f.local.retain(|l| l.path != p("outside"));
    f.local.retain(|l| l.path != p("dir/a"));
    let plan = reconcile(&f.input(), &f.opts());
    let ops: Vec<_> = plan.ops.iter().map(|o| &o.op).collect();
    assert!(
        matches!(ops[..], [Op::DeleteRemote { path, .. }] if *path == p("dir/a")),
        "{ops:#?}"
    );
    // Not the root, so no lost-root guard for an emptied folder.
    assert_eq!(plan.guard, None);
}

#[test]
fn unchanged_tree_has_an_empty_complete_plan() {
    let mut f = Fixture::new();
    for i in 0..50 {
        f.synced(&format!("f{i}"), i);
    }
    let plan = reconcile(&f.input(), &f.opts());
    assert!(plan.ops.is_empty() && plan.complete);
}

/// 100k items: nothing changed, and everything new (first upload).
#[test]
#[ignore = "benchmark"]
fn hundred_thousand_items() {
    let mut f = Fixture::new();
    let mut id = 0;
    for d in 0..1000 {
        id += 1;
        let path = format!("d{d:04}");
        let l = local(&path, Kind::Dir, id, 0, 0);
        let r = remote(&path, Kind::Dir, id, "d", 0);
        f.base.push(base(&l, &r));
        f.local.push(l);
        f.remote.push(r);
        for i in 0..100 {
            id += 1;
            f.synced(&format!("d{d:04}/f{i:03}"), id);
        }
    }
    let t = Instant::now();
    let plan = reconcile(&f.input(), &f.opts());
    let unchanged = t.elapsed();
    assert!(plan.ops.is_empty());

    f.base.clear();
    f.remote.clear();
    let t = Instant::now();
    let plan = reconcile(&f.input(), &f.opts());
    let fresh = t.elapsed();
    assert_eq!(plan.ops.len(), 101_000);
    #[allow(clippy::print_stderr)]
    {
        eprintln!("reconcile 101k items: unchanged {unchanged:.2?}, all new {fresh:.2?}");
    }
}
