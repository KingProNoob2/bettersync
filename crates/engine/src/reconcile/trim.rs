//! Before reconciling: leave out what can't change the plan.
//!
//! An item is *settled* when the journal has it, and the local and the
//! server side have it at the same path, with the same kind and exactly the
//! state the journal recorded. A settled directory whose whole subtree is
//! settled too, on every side, needs nothing: its contents are left out of
//! all three sides together. The directory itself stays, so its name still
//! takes part in name clashes and its parent still sees it.
//!
//! Nothing that can change the plan is lost this way:
//!
//! - An item that moved on any side is not at its journal path there, so it
//!   and every ancestor of its old and new place keep their contents.
//! - An item deleted on a side is missing there; one created on a side has
//!   no journal row. Either way its parent keeps its contents, so deletions
//!   are checked against everything in the folder, and a new name is
//!   checked against all its siblings.
//! - Unknown places (failed listings, unreadable folders, items that can't
//!   be synced) and folders holding unsyncable items are never settled.
//!
//! The engine also doesn't copy what it knows is as in the journal: server
//! folders whose ETag didn't change (their contents aren't listed), and,
//! in a targeted run, everything outside the scanned local folders. Such
//! items are made from the journal here, and only where they aren't left
//! out. With 100 000 files and little changed, the reconciler sees a few
//! hundred items instead of 300 000.
//!
//! Pure, like the reconciler: no I/O.

use std::collections::{HashMap, HashSet};

use sync_path::SyncPath;

use super::{Item, Kind, LocalItem, RemoteItem, RemoteState};

/// The three sides of a run, each sorted by path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sides {
    /// The journal's items.
    pub base: Vec<Item>,
    /// The local items found. With [`Known::local_scanned`], only those
    /// strictly inside the scanned folders.
    pub local: Vec<LocalItem>,
    /// The server items found. Not those strictly inside
    /// [`Known::remote_unchanged`].
    pub remote: Vec<RemoteItem>,
}

/// What the engine knows about the parts of [`Sides`] it didn't fill in.
#[derive(Debug, Clone, Copy, Default)]
pub struct Known<'a> {
    /// The local folders scanned. Strictly inside them, [`Sides::local`]
    /// is complete; everywhere else the local side is as in the journal.
    /// The root for a full scan.
    pub local_scanned: &'a [SyncPath],
    /// Server folders whose contents are as in the journal (their ETag
    /// didn't change). Nothing strictly inside them is in
    /// [`Sides::remote`].
    pub remote_unchanged: &'a [SyncPath],
    /// Paths at or under which nothing is settled: unknown on either side,
    /// or holding items the scanner couldn't use.
    pub frozen: &'a [SyncPath],
}

/// Fill in the parts of `sides` that are as in the journal, leaving out the
/// contents of settled subtrees (see the module docs). The result covers
/// the whole scope, sorted by path, ready for [`super::Input`].
pub fn trim(sides: Sides, known: &Known<'_>) -> Sides {
    let Sides {
        mut base,
        mut local,
        mut remote,
    } = sides;
    sort(&mut base, |i| &i.path);
    sort(&mut local, |i| &i.path);
    sort(&mut remote, |i| &i.path);

    let (keep_base, keep_local, keep_remote) = {
        let t = Trimmer::new(&base, &local, &remote, known);
        let keep_base: Vec<bool> = base.iter().map(|b| t.keep(&b.path)).collect();
        let keep_local: Vec<bool> = local.iter().map(|l| t.keep(&l.path)).collect();
        let keep_remote: Vec<bool> = remote.iter().map(|r| t.keep(&r.path)).collect();
        (keep_base, keep_local, keep_remote)
    };

    let scanned = Roots::new(known.local_scanned);
    let unchanged = Roots::new(known.remote_unchanged);
    let mut base_out = Vec::new();
    for (item, keep) in base.into_iter().zip(keep_base) {
        if !keep {
            continue;
        }
        if let Some(state) = item.local
            && !scanned.strictly_inside(item.path.as_str())
        {
            local.push(LocalItem {
                path: item.path.clone(),
                kind: item.kind,
                size: state.size,
                mtime_ns: state.mtime_ns,
                device: state.device,
                inode: state.inode,
                checksum: item.checksum.clone(),
            });
        }
        if let Some(state) = &item.remote
            && unchanged.strictly_inside(item.path.as_str())
        {
            remote.push(RemoteItem {
                path: item.path.clone(),
                kind: item.kind,
                file_id: state.file_id.clone(),
                etag: state.etag.clone(),
                mtime: state.mtime,
                size: state.size,
                permissions: state.permissions.clone(),
                checksum: item.checksum.clone(),
            });
        }
        base_out.push(item);
    }
    let local = filtered(local, &keep_local, |i| &i.path);
    let remote = filtered(remote, &keep_remote, |i| &i.path);
    Sides {
        base: base_out,
        local,
        remote,
    }
}

fn sort<T>(items: &mut [T], path: impl Fn(&T) -> &SyncPath) {
    if !items.is_sorted_by(|a, b| path(a) <= path(b)) {
        items.sort_by(|a, b| path(a).cmp(path(b)));
    }
}

/// The first `keep.len()` items where `keep` says so, then the rest (added
/// from the journal), sorted, in a vector no larger than needed.
fn filtered<T>(items: Vec<T>, keep: &[bool], path: impl Fn(&T) -> &SyncPath) -> Vec<T> {
    let mut out: Vec<T> = items
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keep.get(*i).copied().unwrap_or(true))
        .map(|(_, item)| item)
        .collect();
    sort(&mut out, path);
    out.shrink_to_fit();
    out
}

/// The strict ancestors of `p`, nearest first, ending with the root (`""`).
fn ancestors(p: &str) -> impl Iterator<Item = &str> {
    let mut cur = Some(p);
    std::iter::from_fn(move || {
        let c = cur?;
        if c.is_empty() {
            cur = None;
            return None;
        }
        let parent = c.rfind('/').map_or("", |i| &c[..i]);
        cur = Some(parent);
        Some(parent)
    })
}

/// A set of folders, for "is this strictly inside one of them".
struct Roots<'a> {
    dirs: HashSet<&'a str>,
    /// The root is one of them.
    all: bool,
}

impl<'a> Roots<'a> {
    fn new(dirs: &'a [SyncPath]) -> Self {
        Self {
            dirs: dirs.iter().map(SyncPath::as_str).collect(),
            all: dirs.iter().any(SyncPath::is_root),
        }
    }

    fn strictly_inside(&self, p: &str) -> bool {
        if self.all {
            return !p.is_empty();
        }
        !self.dirs.is_empty() && ancestors(p).any(|a| self.dirs.contains(a))
    }

    fn at_or_inside(&self, p: &str) -> bool {
        !self.dirs.is_empty() && (self.dirs.contains(p) || self.strictly_inside(p))
    }
}

struct Trimmer<'a> {
    base: &'a [Item],
    local: &'a [LocalItem],
    remote: &'a [RemoteItem],
    scanned: Roots<'a>,
    unchanged: Roots<'a>,
    frozen: Roots<'a>,
    /// Folders with something not settled strictly inside, and the root.
    dirty: HashSet<&'a str>,
    /// Whether a folder's contents are left out, by folder.
    trimmed: std::cell::RefCell<HashMap<&'a str, bool>>,
}

fn find<'s, T>(items: &'s [T], p: &str, path: impl Fn(&T) -> &SyncPath) -> Option<&'s T> {
    items
        .binary_search_by(|i| path(i).as_str().cmp(p))
        .ok()
        .map(|i| &items[i])
}

fn same_remote(r: &RemoteItem, b: &RemoteState) -> bool {
    r.file_id == b.file_id
        && r.etag == b.etag
        && r.mtime == b.mtime
        && r.size == b.size
        && r.permissions == b.permissions
}

impl<'a> Trimmer<'a> {
    fn new(
        base: &'a [Item],
        local: &'a [LocalItem],
        remote: &'a [RemoteItem],
        known: &Known<'a>,
    ) -> Self {
        let mut t = Self {
            base,
            local,
            remote,
            scanned: Roots::new(known.local_scanned),
            unchanged: Roots::new(known.remote_unchanged),
            frozen: Roots::new(known.frozen),
            dirty: HashSet::from([""]),
            trimmed: std::cell::RefCell::default(),
        };
        let mut dirty = HashSet::from([""]);
        let mut mark = |p: &'a str| {
            for a in ancestors(p) {
                if !dirty.insert(a) {
                    break;
                }
            }
        };
        for b in base {
            if !t.settled(b) {
                mark(b.path.as_str());
            }
        }
        // Items the journal doesn't have are new.
        for l in local {
            if find(base, l.path.as_str(), |b| &b.path).is_none() {
                mark(l.path.as_str());
            }
        }
        for r in remote {
            if find(base, r.path.as_str(), |b| &b.path).is_none() {
                mark(r.path.as_str());
            }
        }
        for f in known.frozen {
            mark(f.as_str());
        }
        t.dirty = dirty;
        t
    }

    /// At its journal path, as the journal has it, on both sides.
    fn settled(&self, b: &Item) -> bool {
        self.settled_as(b, false)
    }

    /// At its journal path on both sides, as the journal has it, but for a
    /// folder's ETag, mtime and size: [`Self::settled`] with `summary_free`.
    /// Those only sum up what's inside it, and its contents are compared
    /// item by item (a folder holding anything unsettled is dirty). So the
    /// contents of a folder whose ETag changed only because of uploads the
    /// journal already has can be left out; the folder itself stays, and
    /// its new ETag is recorded.
    fn settled_as(&self, b: &Item, summary_free: bool) -> bool {
        let p = b.path.as_str();
        let (Some(bl), Some(br)) = (&b.local, &b.remote) else {
            return false;
        };
        if self.frozen.at_or_inside(p) {
            return false;
        }
        let summary_free = summary_free && b.kind == Kind::Dir;
        let local_ok = !self.scanned.strictly_inside(p)
            || find(self.local, p, |l| &l.path).is_some_and(|l| {
                l.kind == b.kind
                    && if summary_free {
                        l.device == bl.device && l.inode == bl.inode
                    } else {
                        l.state() == *bl
                    }
            });
        let remote_ok = self.unchanged.strictly_inside(p)
            || find(self.remote, p, |r| &r.path).is_some_and(|r| {
                r.kind == b.kind
                    && if summary_free {
                        r.file_id == br.file_id && r.permissions == br.permissions
                    } else {
                        same_remote(r, br)
                    }
            });
        local_ok && remote_ok
    }

    /// Whether the contents of folder `dir` are left out.
    fn trimmed(&self, dir: &'a str) -> bool {
        if self.dirty.contains(dir) {
            return false;
        }
        if let Some(&t) = self.trimmed.borrow().get(dir) {
            return t;
        }
        let t = find(self.base, dir, |b| &b.path)
            .is_some_and(|b| b.kind == Kind::Dir && self.settled_as(b, true));
        self.trimmed.borrow_mut().insert(dir, t);
        t
    }

    /// Whether the item at `p` is kept: its folder's contents aren't left
    /// out. (A folder inside a left-out one is settled and clean too, so
    /// its parent alone decides.)
    fn keep(&self, p: &'a SyncPath) -> bool {
        let parent = ancestors(p.as_str()).next().unwrap_or("");
        !self.trimmed(parent)
    }
}
