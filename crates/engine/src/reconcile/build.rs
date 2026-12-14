//! Steps 1 and 2: nodes, matching, moves and final placement.

use std::collections::{HashMap, HashSet};

use sync_path::SyncPath;

use super::{ConflictKind, Input, Item, Kind, LocalItem, Options, RemoteItem, Side};
use crate::ignore::Verdict;

pub(super) type NodeId = usize;

/// The scope directory itself.
pub(super) const ROOT: NodeId = 0;

/// Where a node sits: its parent node and its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Place {
    pub(super) parent: NodeId,
    pub(super) name: String,
}

#[derive(Debug, Default)]
pub(super) struct Node<'a> {
    pub(super) base: Option<&'a Item>,
    pub(super) local: Option<&'a LocalItem>,
    pub(super) remote: Option<&'a RemoteItem>,
    pub(super) base_place: Option<Place>,
    pub(super) local_place: Option<Place>,
    pub(super) remote_place: Option<Place>,
    /// Where it ends up.
    pub(super) place: Option<Place>,
    /// At or under a path one side couldn't read.
    pub(super) unknown: bool,
    /// Conflicts found while placing (both moved, cycles).
    pub(super) conflict: Option<ConflictKind>,
}

impl Node<'_> {
    pub(super) fn present(&self, side: Side) -> bool {
        match side {
            Side::Local => self.local.is_some(),
            Side::Remote => self.remote.is_some(),
        }
    }

    /// The base has a state for `side`: it was synced there.
    pub(super) fn known_on(&self, side: Side) -> bool {
        self.base.is_some_and(|b| match side {
            Side::Local => b.local.is_some(),
            Side::Remote => b.remote.is_some(),
        })
    }

    pub(super) fn side_place(&self, side: Side) -> Option<&Place> {
        match side {
            Side::Local => self.local_place.as_ref(),
            Side::Remote => self.remote_place.as_ref(),
        }
    }

    /// Moved or renamed on `side` since the base.
    pub(super) fn moved(&self, side: Side) -> bool {
        match (&self.base_place, self.side_place(side)) {
            (Some(b), Some(s)) => b != s,
            _ => false,
        }
    }

    /// The kind on `side`, else the base kind.
    pub(super) fn kind_on(&self, side: Side) -> Option<Kind> {
        match side {
            Side::Local => self.local.map(|l| l.kind),
            Side::Remote => self.remote.map(|r| r.kind),
        }
    }

    pub(super) fn kind(&self) -> Kind {
        self.base
            .map(|b| b.kind)
            .or(self.local.map(|l| l.kind))
            .or(self.remote.map(|r| r.kind))
            .unwrap_or(Kind::Dir)
    }

    pub(super) fn is_dir(&self) -> bool {
        self.kind() == Kind::Dir
    }

    /// Content changed locally since the base (files only).
    pub(super) fn local_changed(&self) -> bool {
        let (Some(base), Some(local)) = (self.base, self.local) else {
            return false;
        };
        if base.kind == Kind::Dir {
            return false;
        }
        let same_meta = base
            .local
            .is_some_and(|b| b.size == local.size && b.mtime_ns == local.mtime_ns);
        let base_size = base
            .local
            .map(|b| b.size)
            .or(base.remote.as_ref().map(|b| b.size));
        let same_sum =
            base_size == Some(local.size) && same_checksum(base, local.checksum.as_ref());
        !same_meta && !same_sum
    }

    /// Content changed on the server since the base (files only). A new
    /// size is a change even with the same ETag: Nextcloud can keep a
    /// file's ETag when it's written again within the same second. An
    /// equal checksum counts only with the same size: the server's stored
    /// checksum can be stale.
    pub(super) fn remote_changed(&self) -> bool {
        let (Some(base), Some(remote)) = (self.base, self.remote) else {
            return false;
        };
        if base.kind == Kind::Dir {
            return false;
        }
        let same_etag = base
            .remote
            .as_ref()
            .is_some_and(|b| b.etag == remote.etag && b.size == remote.size);
        let base_size = base
            .remote
            .as_ref()
            .map(|b| b.size)
            .or(base.local.map(|b| b.size));
        let same_sum =
            base_size == Some(remote.size) && same_checksum(base, remote.checksum.as_ref());
        !same_etag && !same_sum
    }

    pub(super) fn changed(&self, side: Side) -> bool {
        match side {
            Side::Local => self.local_changed(),
            Side::Remote => self.remote_changed(),
        }
    }

    /// The best path to report this node by.
    pub(super) fn any_path(&self) -> Option<&SyncPath> {
        self.base
            .map(|b| &b.path)
            .or(self.local.map(|l| &l.path))
            .or(self.remote.map(|r| &r.path))
    }
}

/// The base has a checksum and `sum` is the same.
fn same_checksum(base: &Item, sum: Option<&String>) -> bool {
    base.checksum.as_ref().is_some_and(|a| Some(a) == sum)
}

pub(super) struct Graph<'a> {
    pub(super) scope: SyncPath,
    pub(super) nodes: Vec<Node<'a>>,
    /// Final path of every placed node.
    pub(super) final_path: Vec<Option<SyncPath>>,
    pub(super) case_insensitive: bool,
    trust_size_and_mtime: bool,
    base_count: usize,
    local_count: usize,
    remote_count: usize,
    any_unknown: bool,
    /// Local folders holding, at any depth, items the plan has no node for
    /// that a recursive delete would take along (see `visible`).
    local_holders: HashSet<SyncPath>,
    /// The same on the server.
    remote_holders: HashSet<SyncPath>,
}

/// The items of one side inside `scope` that aren't ignored or excluded,
/// sorted by path, without duplicates. Also the folders that hold hidden
/// items a recursive delete must not take along: excluded ones, and ignored
/// ones not marked deletable (`]`). Each such folder is listed with all
/// its ancestors inside the scope.
fn visible<'a, T>(
    items: &'a [T],
    path: impl Fn(&T) -> &SyncPath,
    kind: impl Fn(&T) -> Kind,
    scope: &SyncPath,
    opts: &Options<'_>,
) -> (Vec<&'a T>, HashSet<SyncPath>) {
    let mut v: Vec<&T> = items
        .iter()
        .filter(|i| scope.is_ancestor_of(path(i)))
        .collect();
    v.sort_by(|a, b| path(a).cmp(path(b)));
    v.dedup_by(|a, b| path(a) == path(b));
    let mut hidden: HashSet<SyncPath> = HashSet::new();
    let mut holders: HashSet<SyncPath> = HashSet::new();
    v.retain(|i| {
        let p = path(i);
        let parent = p.parent().unwrap_or_default();
        if hidden.contains(&parent) {
            if kind(i) == Kind::Dir {
                hidden.insert(p.clone());
            }
            return false;
        }
        let keeps_parent = if opts.excluded.iter().any(|e| e == p || e.is_ancestor_of(p)) {
            Some(true)
        } else if kind(i) == Kind::Dir && opts.build_output.binary_search(p).is_ok() {
            Some(false)
        } else {
            match opts.ignore.check(&parent, p.name(), kind(i) == Kind::Dir) {
                Verdict::Keep => None,
                Verdict::Ignore { deletable } => Some(!deletable),
            }
        };
        let Some(keeps_parent) = keeps_parent else {
            return true;
        };
        if kind(i) == Kind::Dir {
            hidden.insert(p.clone());
        }
        if keeps_parent {
            add_holder(&mut holders, &parent, scope);
        }
        false
    });
    (v, holders)
}

/// Add `dir` and its ancestors inside `scope` to `holders`.
pub(super) fn add_holder(holders: &mut HashSet<SyncPath>, dir: &SyncPath, scope: &SyncPath) {
    let mut cur = Some(dir.clone());
    while let Some(d) = cur {
        if !scope.is_ancestor_of(&d) || !holders.insert(d.clone()) {
            break;
        }
        cur = d.parent();
    }
}

fn under_any(p: &SyncPath, roots: &[SyncPath]) -> bool {
    roots.iter().any(|r| r == p || r.is_ancestor_of(p))
}

impl<'a> Graph<'a> {
    /// The folder at `path` on `side` holds something hidden there that a
    /// recursive delete would take along.
    pub(super) fn holds_hidden(&self, side: Side, path: &SyncPath) -> bool {
        match side {
            Side::Local => self.local_holders.contains(path),
            Side::Remote => self.remote_holders.contains(path),
        }
    }

    pub(super) fn build(input: &Input<'a>, opts: &Options<'_>) -> Self {
        let scope = input.scope.clone();
        let (base, _) = visible(input.base, |i| &i.path, |i| i.kind, &scope, opts);
        let (local, mut local_holders) =
            visible(input.local, |i| &i.path, |i| i.kind, &scope, opts);
        let (remote, remote_holders) = visible(input.remote, |i| &i.path, |i| i.kind, &scope, opts);
        for dir in input.local_ignored {
            add_holder(&mut local_holders, dir, &scope);
        }

        let mut g = Graph {
            scope: scope.clone(),
            nodes: vec![Node {
                place: None,
                ..Node::default()
            }],
            final_path: Vec::new(),
            case_insensitive: opts.case_insensitive,
            trust_size_and_mtime: opts.trust_size_and_mtime,
            base_count: base.len(),
            local_count: local.len(),
            remote_count: remote.len(),
            any_unknown: !input.local_unknown.is_empty() || !input.remote_unknown.is_empty(),
            local_holders,
            remote_holders,
        };

        // Base nodes. The journal is a tree; an item whose parent is missing
        // is skipped (its path then looks new on both sides).
        let mut base_at: HashMap<&SyncPath, NodeId> = HashMap::new();
        for item in base {
            let parent = item.path.parent().unwrap_or_default();
            let parent_id = if parent == scope {
                Some(ROOT)
            } else {
                base_at
                    .get(&parent)
                    .copied()
                    .filter(|&p| g.nodes[p].is_dir())
            };
            let Some(parent_id) = parent_id else { continue };
            let id = g.nodes.len();
            g.nodes.push(Node {
                base: Some(item),
                base_place: Some(Place {
                    parent: parent_id,
                    name: item.path.name().to_owned(),
                }),
                ..Node::default()
            });
            base_at.insert(&item.path, id);
        }

        g.match_side(Side::Local, &local, &base_at);
        g.match_side(Side::Remote, &remote, &base_at);

        // Unknown subtrees, on either side, freeze everything they touch.
        let unknown: Vec<SyncPath> = input
            .local_unknown
            .iter()
            .chain(input.remote_unknown)
            .cloned()
            .collect();
        if !unknown.is_empty() {
            for n in &mut g.nodes[1..] {
                let paths = [
                    n.base.map(|b| &b.path),
                    n.local.map(|l| &l.path),
                    n.remote.map(|r| &r.path),
                ];
                if paths.into_iter().flatten().any(|p| under_any(p, &unknown)) {
                    n.unknown = true;
                }
            }
        }

        g.merge_new();
        g.place();
        g
    }

    /// Items created on both sides with the same name in the same parent
    /// become one node (the local one absorbs the remote one), top-down so
    /// that the contents of a folder created on both sides merge too.
    fn merge_new(&mut self) {
        let mut local_new: HashMap<(NodeId, String), NodeId> = HashMap::new();
        for (n, node) in self.nodes.iter().enumerate().skip(1) {
            if node.base.is_none()
                && node.remote.is_none()
                && let Some(p) = &node.local_place
            {
                local_new.insert((p.parent, p.name.clone()), n);
            }
        }
        let mut remote_new: Vec<NodeId> = (1..self.nodes.len())
            .filter(|&n| self.nodes[n].base.is_none() && self.nodes[n].local.is_none())
            .collect();
        remote_new.sort_by(|&a, &b| {
            let pa = self.nodes[a].remote.map(|r| &r.path);
            let pb = self.nodes[b].remote.map(|r| &r.path);
            pa.cmp(&pb)
        });
        let mut alias: HashMap<NodeId, NodeId> = HashMap::new();
        for r in remote_new {
            let Some(place) = self.nodes[r].remote_place.clone() else {
                continue;
            };
            let parent = alias.get(&place.parent).copied().unwrap_or(place.parent);
            if parent != place.parent {
                self.nodes[r].remote_place = Some(Place {
                    parent,
                    name: place.name.clone(),
                });
            }
            let Some(&l) = local_new.get(&(parent, place.name.clone())) else {
                continue;
            };
            let remote = self.nodes[r].remote.take();
            let remote_place = self.nodes[r].remote_place.take();
            let unknown = self.nodes[r].unknown;
            let node = &mut self.nodes[l];
            node.remote = remote;
            node.remote_place = remote_place;
            node.unknown |= unknown;
            alias.insert(r, l);
        }
        if alias.is_empty() {
            return;
        }
        // Children of an absorbed node now hang off the merged one.
        for node in &mut self.nodes[1..] {
            if let Some(p) = &mut node.remote_place
                && let Some(&to) = alias.get(&p.parent)
            {
                p.parent = to;
            }
        }
    }

    /// Match one side's items to base nodes, or make new nodes for them,
    /// then record each item's parent node and name.
    fn match_side<T: SideItem>(
        &mut self,
        side: Side,
        items: &[&'a T],
        base_at: &HashMap<&SyncPath, NodeId>,
    ) {
        let mut owner: Vec<Option<NodeId>> = vec![None; items.len()];
        let taken =
            |nodes: &mut Vec<Node<'a>>, n: NodeId, item: &'a T, owner: &mut Option<NodeId>| {
                item.attach(&mut nodes[n], side);
                *owner = Some(n);
            };

        // Identity of base nodes on this side; ambiguous ids are dropped.
        let mut by_id: HashMap<T::Id, NodeId> = HashMap::new();
        let mut dup: HashSet<T::Id> = HashSet::new();
        for (n, node) in self.nodes.iter().enumerate().skip(1) {
            if let Some(id) = node.base.and_then(T::base_id)
                && by_id.insert(id.clone(), n).is_some()
            {
                dup.insert(id);
            }
        }
        for id in &dup {
            by_id.remove(id);
        }

        // 1. Same identity at the same path.
        for (i, item) in items.iter().enumerate() {
            if let Some(&n) = by_id.get(&item.id())
                && self.nodes[n]
                    .base
                    .is_some_and(|b| b.path == *item.path() && b.kind == item.kind())
                && !self.nodes[n].present(side)
            {
                taken(&mut self.nodes, n, item, &mut owner[i]);
            }
        }
        // 2. Same identity elsewhere: a move. Or only a folder above it
        // moved, and the item kept its own place (parent node and name):
        // then it's the same item without asking whether a move is
        // plausible, as in pass 1. Items come sorted, so the parent's node
        // is known by now if it matched in pass 1 or 2.
        let index: HashMap<&SyncPath, usize> = items
            .iter()
            .enumerate()
            .map(|(i, item)| (item.path(), i))
            .collect();
        for (i, item) in items.iter().enumerate() {
            if owner[i].is_some() {
                continue;
            }
            if let Some(&n) = by_id.get(&item.id())
                && let Some(base) = self.nodes[n].base
                && base.kind == item.kind()
                && !self.nodes[n].present(side)
                && (item.plausible_move(base) || self.kept_place(n, item.path(), &index, &owner))
            {
                taken(&mut self.nodes, n, item, &mut owner[i]);
            }
        }
        // 3. Same path, same kind, base node still unmatched.
        for (i, item) in items.iter().enumerate() {
            if owner[i].is_some() {
                continue;
            }
            if let Some(&n) = base_at.get(item.path())
                && self.nodes[n].base.is_some_and(|b| b.kind == item.kind())
                && !self.nodes[n].present(side)
            {
                taken(&mut self.nodes, n, item, &mut owner[i]);
            }
        }
        // 3b. A folder the server deleted and created again under a name
        // that differs only in case, on a disk that ignores case, while
        // the local copy holds hidden items (so it can't be deleted here,
        // and both can't exist): the same folder, renamed. (Under the same
        // name, pass 3 already makes it the same.)
        if side == Side::Remote && self.case_insensitive {
            let by_key: HashMap<String, NodeId> = base_at
                .iter()
                .filter(|&(_, &n)| {
                    let node = &self.nodes[n];
                    node.is_dir()
                        && !node.present(side)
                        && node
                            .local
                            .is_some_and(|l| self.holds_hidden(Side::Local, &l.path))
                })
                .map(|(p, &n)| (p.case_key(), n))
                .collect();
            for (i, item) in items.iter().enumerate() {
                if owner[i].is_some() || item.kind() != Kind::Dir {
                    continue;
                }
                if let Some(&n) = by_key.get(&item.path().case_key())
                    && !self.nodes[n].present(side)
                {
                    taken(&mut self.nodes, n, item, &mut owner[i]);
                }
            }
        }
        // 4. Everything else is new.
        for (i, item) in items.iter().enumerate() {
            if owner[i].is_none() {
                let n = self.nodes.len();
                self.nodes.push(Node::default());
                taken(&mut self.nodes, n, item, &mut owner[i]);
            }
        }

        // Parents. Items come sorted, so a parent is always seen first.
        let mut at: HashMap<&SyncPath, NodeId> = HashMap::new();
        for (i, item) in items.iter().enumerate() {
            let n = owner[i].expect("every item has a node");
            let parent = item.path().parent().unwrap_or_default();
            let parent_id = if parent == self.scope {
                Some(ROOT)
            } else {
                at.get(&parent).copied()
            };
            match parent_id {
                Some(p) => {
                    let place = Place {
                        parent: p,
                        name: item.path().name().to_owned(),
                    };
                    match side {
                        Side::Local => self.nodes[n].local_place = Some(place),
                        Side::Remote => self.nodes[n].remote_place = Some(place),
                    }
                }
                // Incomplete input: don't act on it.
                None => self.nodes[n].unknown = true,
            }
            at.insert(item.path(), n);
        }
    }

    /// Whether `path` puts base node `n` at its base place: the same name,
    /// in the node its parent path matched (so far).
    fn kept_place(
        &self,
        n: NodeId,
        path: &SyncPath,
        index: &HashMap<&SyncPath, usize>,
        owner: &[Option<NodeId>],
    ) -> bool {
        let Some(base_place) = &self.nodes[n].base_place else {
            return false;
        };
        if path.name() != base_place.name {
            return false;
        }
        let parent = path.parent().unwrap_or_default();
        let parent_node = if parent == self.scope {
            Some(ROOT)
        } else {
            index.get(&parent).and_then(|&j| owner[j])
        };
        parent_node == Some(base_place.parent)
    }

    /// Step 2: final placement, conflicts for different moves on both
    /// sides, and for cycles.
    fn place(&mut self) {
        for n in 1..self.nodes.len() {
            let node = &self.nodes[n];
            let lm = node.moved(Side::Local);
            let rm = node.moved(Side::Remote);
            let place = match (lm, rm) {
                (true, true) if node.local_place == node.remote_place => node.local_place.clone(),
                (true, true) => {
                    let (Some(l), Some(r)) = (node.local, node.remote) else {
                        unreachable!()
                    };
                    let conflict = ConflictKind::BothMoved {
                        local: l.path.clone(),
                        remote: r.path.clone(),
                    };
                    self.nodes[n].conflict = Some(conflict);
                    self.nodes[n].base_place.clone()
                }
                (true, false) => node.local_place.clone(),
                (false, true) => node.remote_place.clone(),
                (false, false)
                    if node.base.is_none() && node.local.is_none() && node.remote.is_none() =>
                {
                    None
                }
                (false, false) => node
                    .base_place
                    .clone()
                    .or_else(|| node.local_place.clone())
                    .or_else(|| node.remote_place.clone()),
            };
            self.nodes[n].place = place;
        }

        // A node whose chain of final parents loops back: undo the moves in
        // the loop (back to the base placement) and flag them.
        while let Some(cycle) = self.find_cycle() {
            // Only moved nodes can close a loop (the base is a tree); the
            // others in it are just on the way.
            let moved: Vec<NodeId> = cycle
                .iter()
                .copied()
                .filter(|&n| self.nodes[n].moved(Side::Local) || self.nodes[n].moved(Side::Remote))
                .collect();
            if moved.is_empty() {
                // Malformed input: leave the loop alone entirely.
                for n in cycle {
                    self.nodes[n].unknown = true;
                    self.nodes[n].place = None;
                }
                continue;
            }
            for n in moved {
                self.nodes[n].conflict = Some(ConflictKind::MoveCycle);
                self.nodes[n].place = self.nodes[n].base_place.clone();
            }
        }

        self.final_path = vec![None; self.nodes.len()];
        self.final_path[ROOT] = Some(self.scope.clone());
        for n in 1..self.nodes.len() {
            self.compute_final_path(n);
        }
    }

    fn find_cycle(&self) -> Option<Vec<NodeId>> {
        // 0 = unvisited, 1 = on the current chain, 2 = done.
        let mut state = vec![0u8; self.nodes.len()];
        state[ROOT] = 2;
        for start in 1..self.nodes.len() {
            let mut chain = Vec::new();
            let mut n = start;
            loop {
                match state[n] {
                    2 => break,
                    1 => {
                        let from = chain.iter().position(|&c| c == n).unwrap_or(0);
                        return Some(chain[from..].to_vec());
                    }
                    _ => {}
                }
                state[n] = 1;
                chain.push(n);
                match &self.nodes[n].place {
                    Some(p) => n = p.parent,
                    None => break,
                }
            }
            for c in chain {
                state[c] = 2;
            }
        }
        None
    }

    fn compute_final_path(&mut self, n: NodeId) -> Option<SyncPath> {
        if let Some(p) = &self.final_path[n] {
            return Some(p.clone());
        }
        // Iterative: collect the chain up to a node with a known path.
        let mut chain = vec![n];
        let mut cur = n;
        loop {
            let parent = self.nodes[cur].place.as_ref()?.parent;
            if self.final_path[parent].is_some() {
                break;
            }
            if chain.contains(&parent) {
                return None;
            }
            chain.push(parent);
            cur = parent;
        }
        for &c in chain.iter().rev() {
            let place = self.nodes[c].place.as_ref()?;
            let parent_path = self.final_path[place.parent].clone()?;
            let path = parent_path.join(&place.name).ok()?;
            self.final_path[c] = Some(path);
        }
        self.final_path[n].clone()
    }

    /// One side is empty while the journal and the other side are not.
    pub(super) fn lost_root(&self) -> Option<Side> {
        if !self.scope.is_root() || self.base_count == 0 || self.any_unknown {
            return None;
        }
        if self.local_count == 0 && self.remote_count > 0 {
            Some(Side::Local)
        } else if self.remote_count == 0 && self.local_count > 0 {
            Some(Side::Remote)
        } else {
            None
        }
    }

    pub(super) fn hash_candidates(&self) -> Vec<SyncPath> {
        let mut out = Vec::new();
        for node in &self.nodes[1..] {
            let Some(local) = node.local else { continue };
            if local.kind != Kind::File || local.checksum.is_some() {
                continue;
            }
            let wanted = match (node.base, node.remote) {
                // Changed on both sides, or maybe only touched.
                (Some(base), _) => {
                    let lc = node.local_changed();
                    let same_size = base.local.is_some_and(|b| b.size == local.size);
                    lc && (node.remote_changed() || same_size)
                }
                // Created on both sides. When adopting, the same size and
                // modification time is enough if the server has no checksum
                // to check against.
                (None, Some(remote)) => {
                    remote.kind == Kind::File
                        && remote.size == local.size
                        && !(self.trust_size_and_mtime
                            && remote.checksum.is_none()
                            && local.mtime_ns.div_euclid(1_000_000_000) == remote.mtime)
                }
                (None, None) => false,
            };
            if wanted {
                out.push(local.path.clone());
            }
        }
        out
    }
}

/// What matching needs from a local or remote item.
trait SideItem {
    type Id: std::hash::Hash + Eq + Clone;
    fn id(&self) -> Self::Id;
    fn base_id(base: &Item) -> Option<Self::Id>;
    fn path(&self) -> &SyncPath;
    fn kind(&self) -> Kind;
    /// Whether matching `self` to `base` by identity alone is believable.
    fn plausible_move(&self, base: &Item) -> bool;
    fn attach<'a>(&'a self, node: &mut Node<'a>, side: Side);
}

impl SideItem for LocalItem {
    type Id = (u64, u64);
    fn id(&self) -> (u64, u64) {
        (self.device, self.inode)
    }
    fn base_id(base: &Item) -> Option<(u64, u64)> {
        base.local.map(|l| (l.device, l.inode))
    }
    fn path(&self) -> &SyncPath {
        &self.path
    }
    fn kind(&self) -> Kind {
        self.kind
    }
    /// Inode numbers get reused. A file counts as moved only if it also
    /// kept its size and mtime; otherwise it's a delete and a new file
    /// (which costs an upload, never data). Directories have no content to
    /// compare.
    fn plausible_move(&self, base: &Item) -> bool {
        self.kind == Kind::Dir
            || base
                .local
                .is_some_and(|b| b.size == self.size && b.mtime_ns == self.mtime_ns)
    }
    fn attach<'a>(&'a self, node: &mut Node<'a>, side: Side) {
        debug_assert_eq!(side, Side::Local);
        node.local = Some(self);
    }
}

impl SideItem for RemoteItem {
    type Id = String;
    fn id(&self) -> String {
        self.file_id.clone()
    }
    fn base_id(base: &Item) -> Option<String> {
        base.remote
            .as_ref()
            .map(|r| r.file_id.clone())
            .filter(|id| !id.is_empty())
    }
    fn path(&self) -> &SyncPath {
        &self.path
    }
    fn kind(&self) -> Kind {
        self.kind
    }
    /// File ids are never reused.
    fn plausible_move(&self, _base: &Item) -> bool {
        !self.file_id.is_empty()
    }
    fn attach<'a>(&'a self, node: &mut Node<'a>, side: Side) {
        debug_assert_eq!(side, Side::Remote);
        node.remote = Some(self);
    }
}
