//! Steps 3 to 5: deletions, name clashes, permissions and content.

use std::collections::HashMap;

use super::build::{Graph, NodeId, ROOT};
use super::{
    Conflict, ConflictKind, Guard, Held, Input, Kind, LocalItem, Options, Problem, ProblemKind,
    RemoteItem, Side,
};

/// What happens to a node as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fate {
    /// Exists on both sides afterwards (or is new and will be created).
    Live,
    /// Deleted on one side; delete it on `on` too.
    Delete { on: Side },
    /// Deleted on both sides; drop it from the journal.
    Gone,
    /// Missing on a side but can't be deleted (something in it changed):
    /// left as it is.
    Kept,
    /// Not a real node (absorbed by a merge).
    Dead,
}

/// What happens to a live node's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Content {
    Nothing,
    Upload,
    Download,
    /// Create the directory on this side.
    Mkdir(Side),
    /// Write the journal only (same content on both sides).
    Record,
    /// Directory created on both sides: give it a journal entry before its
    /// contents get theirs.
    RecordDir,
}

pub(super) struct Decisions {
    pub(super) fate: Vec<Fate>,
    pub(super) content: Vec<Content>,
    /// No ops for this node: it's in conflict, has a problem, is unknown, or
    /// sits inside such a node.
    pub(super) blocked: Vec<bool>,
    /// The node and everything in it will be in sync after the plan (for
    /// recording directory ETags).
    pub(super) clean: Vec<bool>,
    pub(super) conflicts: Vec<Conflict>,
    pub(super) problems: Vec<Problem>,
    pub(super) held: Vec<Held>,
    pub(super) complete: bool,
    /// Items deleted, by the side they're deleted on.
    deleted_local: usize,
    deleted_remote: usize,
}

impl Decisions {
    pub(super) fn mass_delete_guard(&self, input: &Input<'_>, opts: &Options<'_>) -> Option<Guard> {
        let total = input.journal_total.max(input.base.len());
        let limits = opts.mass_delete;
        #[allow(clippy::cast_precision_loss)] // counts far below 2^52
        let too_many = |count: usize| {
            count > limits.max_items
                || (count >= limits.min_items && count as f64 > total as f64 * limits.fraction)
        };
        for (side, count) in [
            (Side::Local, self.deleted_local),
            (Side::Remote, self.deleted_remote),
        ] {
            if too_many(count) {
                return Some(Guard::MassDelete { side, count, total });
            }
        }
        None
    }
}

struct Decider<'g, 'a> {
    g: &'g Graph<'a>,
    input: &'g Input<'a>,
    opts: &'g Options<'g>,
    base_children: Vec<Vec<NodeId>>,
    final_children: Vec<Vec<NodeId>>,
    /// deletable(n, side) memo, side index 0 = local, 1 = remote.
    memo: Vec<[Option<bool>; 2]>,
    conflict: Vec<Option<ConflictKind>>,
    problem: Vec<Option<ProblemKind>>,
    /// Frozen without a conflict or problem of its own.
    silent: Vec<bool>,
    /// For a type-changed conflict: the node holding the new item, whose
    /// side the conflict reports along with its own.
    partner: Vec<Option<NodeId>>,
    /// Folders kept on a side because they hold hidden items there
    /// ([`ProblemKind::HoldsIgnored`]). Reported, but not frozen: the
    /// rest of their contents syncs as usual.
    kept_on: Vec<Option<Side>>,
}

fn side_index(s: Side) -> usize {
    match s {
        Side::Local => 0,
        Side::Remote => 1,
    }
}

fn allows(perms: &str, flag: char) -> bool {
    // An empty string means the server didn't say: don't block on it.
    perms.is_empty() || perms.contains(flag)
}

pub(super) fn decide(g: &Graph<'_>, input: &Input<'_>, opts: &Options<'_>) -> Decisions {
    let n = g.nodes.len();
    let mut base_children = vec![Vec::new(); n];
    let mut final_children = vec![Vec::new(); n];
    for (id, node) in g.nodes.iter().enumerate().skip(1) {
        if let Some(p) = &node.base_place {
            base_children[p.parent].push(id);
        }
        if let Some(p) = &node.place {
            final_children[p.parent].push(id);
        }
    }
    let mut d = Decider {
        g,
        input,
        opts,
        base_children,
        final_children,
        memo: vec![[None, None]; n],
        conflict: g.nodes.iter().map(|node| node.conflict.clone()).collect(),
        problem: vec![None; n],
        silent: g.nodes.iter().map(|node| node.unknown).collect(),
        partner: vec![None; n],
        kept_on: vec![None; n],
    };

    let mut fate = d.fates();
    d.check_delete_permissions(&mut fate);
    d.clashes(&fate);
    d.names_and_permissions(&fate);
    let content = d.contents(&fate);
    d.finish(fate, content)
}

impl Decider<'_, '_> {
    fn frozen(&self, n: NodeId) -> bool {
        self.conflict[n].is_some() || self.problem[n].is_some() || self.silent[n]
    }

    fn set_conflict(&mut self, n: NodeId, kind: ConflictKind) {
        if self.conflict[n].is_none() {
            self.conflict[n] = Some(kind);
        }
    }

    fn fates(&mut self) -> Vec<Fate> {
        let mut fate = vec![Fate::Live; self.g.nodes.len()];
        for n in 1..self.g.nodes.len() {
            let node = &self.g.nodes[n];
            if node.place.is_none() {
                fate[n] = Fate::Dead;
                continue;
            }
            let Some(base) = node.base else {
                continue;
            };
            // A side the base has no state for wasn't synced there yet (a
            // resolved conflict leaves rows like that): missing there is
            // not a deletion.
            let gone_local = node.local.is_none() && base.local.is_some();
            let gone_remote = node.remote.is_none() && base.remote.is_some();
            let present = node.local.is_some() || node.remote.is_some();
            fate[n] = match (gone_local, gone_remote) {
                (false, false) if present => Fate::Live,
                (false, false) => Fate::Gone,
                (false, true) if self.deletable(n, Side::Remote) => {
                    if node.local.is_some() {
                        Fate::Delete { on: Side::Local }
                    } else {
                        Fate::Gone
                    }
                }
                (true, false) if self.deletable(n, Side::Local) => {
                    if node.remote.is_some() {
                        Fate::Delete { on: Side::Remote }
                    } else {
                        Fate::Gone
                    }
                }
                (true, true)
                    if self.deletable(n, Side::Local) && self.deletable(n, Side::Remote) =>
                {
                    Fate::Gone
                }
                _ => Fate::Kept,
            };
        }
        fate
    }

    /// Whether base node `n`, absent on `gone_on`, can go on the other side
    /// too: nothing in it changed there. Records a conflict for whatever
    /// did change.
    fn deletable(&mut self, n: NodeId, gone_on: Side) -> bool {
        if let Some(v) = self.memo[n][side_index(gone_on)] {
            return v;
        }
        // Guard against malformed input (cycles in the base).
        self.memo[n][side_index(gone_on)] = Some(false);
        let v = self.deletable_uncached(n, gone_on);
        self.memo[n][side_index(gone_on)] = Some(v);
        v
    }

    fn deletable_uncached(&mut self, n: NodeId, gone_on: Side) -> bool {
        if self.frozen(n) {
            return false;
        }
        // A folder that holds things this sync can't see on the side where
        // it would be deleted: they would go with it. It stays there.
        let node = &self.g.nodes[n];
        let below = |p: &sync_path::SyncPath, roots: &[sync_path::SyncPath]| {
            roots.iter().any(|r| p.is_ancestor_of(r))
        };
        match gone_on {
            Side::Remote => {
                if node.local.is_some_and(|l| {
                    self.input.local_kept.contains(&l.path)
                        || below(&l.path, self.input.local_unknown)
                }) {
                    self.problem[n] = Some(ProblemKind::HoldsUnsyncable);
                    return false;
                }
            }
            Side::Local => {
                if node.remote.is_some_and(|r| {
                    below(&r.path, self.input.remote_unknown) || below(&r.path, self.opts.excluded)
                }) {
                    self.problem[n] = Some(ProblemKind::HoldsUnsyncedOnServer);
                    return false;
                }
            }
        }
        // A folder holding hidden items that must survive (ignored ones
        // not marked deletable, kept copies of excluded folders): they have
        // no node, so nothing else stops a recursive delete. The folder
        // stays with them; its other contents are judged one by one below,
        // and deleted if they can be.
        let other = gone_on.other();
        let node = &self.g.nodes[n];
        let holds_hidden = match other {
            Side::Local => node.local.map(|l| &l.path),
            Side::Remote => node.remote.map(|r| &r.path),
        }
        .is_some_and(|p| self.g.holds_hidden(other, p));
        if holds_hidden {
            self.kept_on[n] = Some(other);
        }
        if node.present(other) {
            let changed = node.moved(other) || (!node.is_dir() && node.changed(other));
            if changed {
                self.set_conflict(
                    n,
                    ConflictKind::DeletedChanged {
                        deleted_on: gone_on,
                    },
                );
                return false;
            }
        }
        let mut children = self.base_children[n].clone();
        for &c in &self.final_children[n] {
            if !children.contains(&c) {
                children.push(c);
            }
        }
        let mut ok = true;
        for c in children {
            let child = &self.g.nodes[c];
            if child.place.is_none() {
                continue;
            }
            if child.base.is_none() || !child.known_on(gone_on) {
                // Created inside something deleted on the other side (or
                // not synced to that side yet).
                self.set_conflict(
                    c,
                    ConflictKind::DeletedChanged {
                        deleted_on: gone_on,
                    },
                );
                ok = false;
            } else if child.present(gone_on) {
                // Still there on the side where `n` is gone, so it was moved
                // out before the delete: fine, it moves out on the other side
                // first. Unless it ends up inside `n`: moved in on the other
                // side, which is like a file created there.
                if child.place.as_ref().is_some_and(|p| p.parent == n) {
                    self.set_conflict(
                        c,
                        ConflictKind::DeletedChanged {
                            deleted_on: gone_on,
                        },
                    );
                    ok = false;
                }
            } else if !self.deletable(c, gone_on) {
                ok = false;
            }
        }
        ok && !holds_hidden
    }

    /// An unknown path may have no node (a server item with a name that
    /// can't be used, a local symlink). The folders at and above it aren't
    /// clean either: recording their ETag would hide it from the next run.
    fn unclean_above_unknown(&self, clean: &mut [bool]) {
        let g = self.g;
        let unknown = [
            (Side::Local, self.input.local_unknown),
            (Side::Remote, self.input.remote_unknown),
        ];
        for (side, paths) in unknown {
            for u in paths {
                if !g.scope.is_ancestor_of(u) {
                    continue;
                }
                clean[ROOT] = false;
                for n in 1..g.nodes.len() {
                    let node = &g.nodes[n];
                    let path = match side {
                        Side::Local => node.local.map(|l| &l.path),
                        Side::Remote => node.remote.map(|r| &r.path),
                    };
                    if !path.is_some_and(|p| p == u || p.is_ancestor_of(u)) {
                        continue;
                    }
                    let mut cur = n;
                    while cur != ROOT && clean[cur] {
                        clean[cur] = false;
                        cur = g.nodes[cur].place.as_ref().map_or(ROOT, |p| p.parent);
                    }
                }
            }
        }
    }

    /// The top-most item of a remote deletion needs the `D` permission.
    fn check_delete_permissions(&mut self, fate: &mut [Fate]) {
        let mut order: Vec<NodeId> = (1..fate.len())
            .filter(|&n| fate[n] == Fate::Delete { on: Side::Remote })
            .collect();
        order.sort_by_key(|&n| self.g.nodes[n].base.map_or(0, |b| b.path.depth()));
        for n in order {
            let parent = self.g.nodes[n]
                .base_place
                .as_ref()
                .map_or(ROOT, |p| p.parent);
            if fate[parent] == (Fate::Delete { on: Side::Remote }) {
                continue;
            }
            let perms = self.g.nodes[n]
                .remote
                .map_or("", |r| r.permissions.as_str());
            if !allows(perms, 'D') {
                fate[n] = Fate::Kept;
                self.problem[n] = Some(ProblemKind::ReadOnly { action: "delete" });
            }
        }
    }

    fn path_of(&self, n: NodeId) -> sync_path::SyncPath {
        self.g.final_path[n]
            .clone()
            .or_else(|| self.g.nodes[n].any_path().cloned())
            .unwrap_or_default()
    }

    /// Step 4: two items wanting the same name.
    fn clashes(&mut self, fate: &[Fate]) {
        let ci = self.g.case_insensitive;
        let mut groups: HashMap<(NodeId, String), Vec<NodeId>> = HashMap::new();
        for n in 1..fate.len() {
            if !matches!(fate[n], Fate::Live | Fate::Kept) {
                continue;
            }
            let Some(place) = &self.g.nodes[n].place else {
                continue;
            };
            let key = if ci {
                sync_path::case_fold(&place.name)
            } else {
                place.name.clone()
            };
            groups.entry((place.parent, key)).or_default().push(n);
        }
        let mut groups: Vec<Vec<NodeId>> = groups.into_values().filter(|g| g.len() > 1).collect();
        groups.sort();
        for group in groups {
            let name = |n: NodeId| {
                self.g.nodes[n]
                    .place
                    .as_ref()
                    .map(|p| p.name.clone())
                    .unwrap_or_default()
            };
            // Exact duplicates first.
            let mut by_name: HashMap<String, Vec<NodeId>> = HashMap::new();
            for &n in &group {
                by_name.entry(name(n)).or_default().push(n);
            }
            let mut by_name: Vec<(String, Vec<NodeId>)> = by_name.into_iter().collect();
            by_name.sort();
            for (_, same) in &by_name {
                if same.len() > 1 {
                    self.exact_clash(same, fate);
                }
            }
            // Then names that only differ in case (case-insensitive local
            // file systems): only one of them can exist locally.
            if by_name.len() > 1 {
                let present_here = |n: NodeId| {
                    let node = &self.g.nodes[n];
                    node.local.is_some() && node.local_place == node.place
                };
                let keeper = group
                    .iter()
                    .copied()
                    .find(|&n| present_here(n))
                    .or_else(|| group.iter().copied().min_by_key(|&n| name(n)));
                let Some(keeper) = keeper else { continue };
                for &n in &group {
                    if n != keeper && name(n) != name(keeper) && !present_here(n) && !self.frozen(n)
                    {
                        self.problem[n] = Some(ProblemKind::CaseClash {
                            other: self.path_of(keeper),
                        });
                    }
                }
            }
        }
    }

    fn exact_clash(&mut self, same: &[NodeId], fate: &[Fate]) {
        // A file that became a directory (or the other way round) on one
        // side while the other side changed it: one conflict, not two.
        if let [a, b] = *same {
            for (old, new) in [(a, b), (b, a)] {
                let (o, w) = (&self.g.nodes[old], &self.g.nodes[new]);
                if let (Some(base), None, Some(ConflictKind::DeletedChanged { deleted_on })) =
                    (o.base, w.base, &self.conflict[old])
                    && fate[old] == Fate::Kept
                    && w.present(*deleted_on)
                    && !w.present(deleted_on.other())
                    && w.kind_on(*deleted_on) != Some(base.kind)
                {
                    self.conflict[old] = Some(ConflictKind::TypeChanged);
                    self.silent[new] = true;
                    self.partner[old] = Some(new);
                    return;
                }
            }
        }
        for &n in same {
            self.set_conflict(n, ConflictKind::NameClash);
        }
    }

    /// Windows names and server permissions for live nodes.
    fn names_and_permissions(&mut self, fate: &[Fate]) {
        for n in 1..fate.len() {
            if fate[n] != Fate::Live || self.frozen(n) {
                continue;
            }
            let node = &self.g.nodes[n];
            let Some(place) = node.place.clone() else {
                continue;
            };
            let needs_local_name =
                node.local.is_none() || node.local_place.as_ref() != Some(&place);
            if needs_local_name && sync_path::name_too_long(&place.name) {
                self.problem[n] = Some(ProblemKind::InvalidName(sync_path::NameProblem::TooLong));
                continue;
            }
            if self.opts.windows_names
                && needs_local_name
                && let Some(problem) = sync_path::portable_name_problem(&place.name)
            {
                self.problem[n] = Some(ProblemKind::InvalidName(problem));
                continue;
            }
            let needs_remote_name =
                node.remote.is_none() || node.remote_place.as_ref() != Some(&place);
            if needs_remote_name
                && let Some(problem) = self.opts.server_names.and_then(|r| r.problem(&place.name))
            {
                self.problem[n] = Some(ProblemKind::InvalidName(problem));
                continue;
            }
            if let Some(action) = self.refused_remote_change(n, &place) {
                self.problem[n] = Some(ProblemKind::ReadOnly { action });
            }
        }
    }

    fn remote_perms(&self, n: NodeId) -> &str {
        if n == ROOT {
            return self.input.remote_scope_permissions;
        }
        let node = &self.g.nodes[n];
        node.remote
            .map(|r| r.permissions.as_str())
            .or_else(|| {
                node.base
                    .and_then(|b| b.remote.as_ref())
                    .map(|r| r.permissions.as_str())
            })
            // Created by this plan: we'll own it.
            .unwrap_or("")
    }

    /// The remote change node `n` needs that the server forbids, if any.
    fn refused_remote_change(
        &self,
        n: NodeId,
        place: &super::build::Place,
    ) -> Option<&'static str> {
        let node = &self.g.nodes[n];
        let create_flag = if node.is_dir() { 'K' } else { 'C' };
        if node.remote.is_none() {
            return (!allows(self.remote_perms(place.parent), create_flag)).then_some("create");
        }
        let perms = self.remote_perms(n);
        if node.remote_place.as_ref() != Some(place) {
            let rp = node.remote_place.as_ref()?;
            let renamed = rp.name != place.name;
            let moved = rp.parent != place.parent;
            if (renamed && !allows(perms, 'N'))
                || (moved
                    && (!allows(perms, 'V')
                        || !allows(self.remote_perms(place.parent), create_flag)))
            {
                return Some("move");
            }
        }
        if node.base.is_some()
            && node.local_changed()
            && !node.remote_changed()
            && !allows(perms, 'W')
        {
            return Some("modify");
        }
        None
    }

    fn equal(&self, l: &LocalItem, r: &RemoteItem) -> bool {
        if l.kind != r.kind || l.size != r.size {
            return false;
        }
        match (&l.checksum, &r.checksum) {
            (Some(a), Some(b)) => return a == b,
            _ if l.kind == Kind::Dir => return true,
            _ => {}
        }
        self.opts.trust_size_and_mtime && l.mtime_ns.div_euclid(1_000_000_000) == r.mtime
    }

    fn contents(&mut self, fate: &[Fate]) -> Vec<Content> {
        let mut content = vec![Content::Nothing; fate.len()];
        for n in 1..fate.len() {
            if fate[n] != Fate::Live || self.frozen(n) {
                continue;
            }
            let node = &self.g.nodes[n];
            content[n] = match (node.base, node.local, node.remote) {
                (Some(base), Some(l), Some(r)) => {
                    if base.kind == Kind::Dir {
                        Content::Nothing
                    } else {
                        match (node.local_changed(), node.remote_changed()) {
                            (false, false) => {
                                let drift = base.local != Some(l.state())
                                    || base.remote.as_ref() != Some(&r.state());
                                if drift {
                                    Content::Record
                                } else {
                                    Content::Nothing
                                }
                            }
                            (true, false) => Content::Upload,
                            (false, true) => Content::Download,
                            (true, true) if self.equal(l, r) => Content::Record,
                            (true, true) => {
                                self.set_conflict(n, ConflictKind::BothModified);
                                Content::Nothing
                            }
                        }
                    }
                }
                (None, Some(l), Some(r)) => {
                    if l.kind != r.kind || (l.kind == Kind::File && !self.equal(l, r)) {
                        self.set_conflict(n, ConflictKind::BothCreated);
                        Content::Nothing
                    } else if l.kind == Kind::Dir {
                        Content::RecordDir
                    } else {
                        Content::Record
                    }
                }
                (None, Some(l), None) => match l.kind {
                    Kind::File => Content::Upload,
                    Kind::Dir => Content::Mkdir(Side::Remote),
                },
                (None, None, Some(r)) => match r.kind {
                    Kind::File => Content::Download,
                    Kind::Dir => Content::Mkdir(Side::Local),
                },
                // Known on one side only: create it on the other.
                (Some(base), Some(l), None) if base.remote.is_none() => match l.kind {
                    Kind::File => Content::Upload,
                    Kind::Dir => Content::Mkdir(Side::Remote),
                },
                (Some(base), None, Some(r)) if base.local.is_none() => match r.kind {
                    Kind::File => Content::Download,
                    Kind::Dir => Content::Mkdir(Side::Local),
                },
                _ => Content::Nothing,
            };
        }
        content
    }

    fn finish(self, mut fate: Vec<Fate>, content: Vec<Content>) -> Decisions {
        let g = self.g;
        let n = fate.len();
        // Blocked: frozen, or inside something blocked (by final placement;
        // deleted and gone nodes by their base placement).
        let mut order: Vec<NodeId> = (1..n).collect();
        let depth = |id: NodeId| {
            g.final_path[id]
                .as_ref()
                .or(g.nodes[id].any_path())
                .map_or(0, |p| p.depth())
        };
        order.sort_by_key(|&id| depth(id));
        let mut blocked = vec![false; n];
        for &id in &order {
            let parent = match fate[id] {
                Fate::Delete { .. } | Fate::Gone => {
                    g.nodes[id].base_place.as_ref().map(|p| p.parent)
                }
                _ => g.nodes[id].place.as_ref().map(|p| p.parent),
            };
            let unplaced =
                matches!(fate[id], Fate::Live | Fate::Kept) && g.final_path[id].is_none();
            blocked[id] = fate[id] == Fate::Dead
                || unplaced
                || self.frozen(id)
                || parent.is_none_or(|p| blocked[p]);
        }
        // A frozen node is kept as it is, whatever its fate was.
        for id in 1..n {
            if blocked[id] && matches!(fate[id], Fate::Delete { .. } | Fate::Gone) {
                fate[id] = Fate::Kept;
            }
        }

        // Clean: live, not blocked, and so is everything inside. Inside by
        // the journal's and the server's placement too, as a folder's ETag
        // sums up what the server has in it: a node held where the journal
        // or the server has it inside a folder (a move out or in that
        // doesn't happen in this plan) leaves the journal disagreeing with
        // that ETag, so the folder isn't clean either.
        let mut clean = vec![false; n];
        let mut deleted_local = 0;
        let mut deleted_remote = 0;
        let mut held_in = vec![false; n];
        for c in 1..n {
            if !blocked[c] || !matches!(fate[c], Fate::Live | Fate::Kept) {
                continue;
            }
            let node = &g.nodes[c];
            for place in [&node.base_place, &node.remote_place].into_iter().flatten() {
                held_in[place.parent] = true;
            }
        }
        for &id in order.iter().rev() {
            clean[id] = match fate[id] {
                Fate::Live => {
                    !blocked[id]
                        && self.final_children[id].iter().all(|&c| {
                            clean[c]
                                || matches!(fate[c], Fate::Delete { .. } | Fate::Gone | Fate::Dead)
                        })
                        && !held_in[id]
                }
                Fate::Delete { on } => {
                    match on {
                        Side::Local => deleted_local += 1,
                        Side::Remote => deleted_remote += 1,
                    }
                    true
                }
                Fate::Gone | Fate::Dead => true,
                Fate::Kept => false,
            };
        }
        clean[ROOT] = self.final_children[ROOT]
            .iter()
            .all(|&c| clean[c] || matches!(fate[c], Fate::Delete { .. } | Fate::Gone | Fate::Dead))
            && !held_in[ROOT];
        self.unclean_above_unknown(&mut clean);

        let mut conflicts = Vec::new();
        let mut problems = Vec::new();
        for id in 1..n {
            let node = &g.nodes[id];
            if let Some(kind) = &self.conflict[id] {
                let partner = self.partner[id].map(|p| &g.nodes[p]);
                conflicts.push(Conflict {
                    path: node.any_path().cloned().unwrap_or_default(),
                    kind: kind.clone(),
                    base: node.base.cloned(),
                    local: node.local.or(partner.and_then(|p| p.local)).cloned(),
                    remote: node.remote.or(partner.and_then(|p| p.remote)).cloned(),
                });
            }
            if let Some(kind) = &self.problem[id] {
                problems.push(Problem {
                    kind: kind.clone(),
                    path: self.path_of(id),
                    local: node.local.map(|l| l.path.clone()),
                    remote: node.remote.map(|r| r.path.clone()),
                });
            } else if let Some(kept_on) = self.kept_on[id]
                && fate[id] == Fate::Kept
                && !blocked[id]
            {
                // Only the top-most of nested kept folders.
                let parent = node.base_place.as_ref().map_or(ROOT, |p| p.parent);
                if self.kept_on[parent] != Some(kept_on) || fate[parent] != Fate::Kept {
                    problems.push(Problem {
                        kind: ProblemKind::HoldsIgnored { kept_on },
                        path: self.path_of(id),
                        local: node.local.map(|l| l.path.clone()),
                        remote: node.remote.map(|r| r.path.clone()),
                    });
                }
            }
        }
        conflicts.sort_by(|a, b| a.path.cmp(&b.path));

        // Held: blocked through an ancestor, and somewhere outside the
        // paths of what it waits for.
        let mut roots: Vec<sync_path::SyncPath> = vec![];
        for c in &conflicts {
            roots.push(c.path.clone());
            roots.extend(c.local.as_ref().map(|l| l.path.clone()));
            roots.extend(c.remote.as_ref().map(|r| r.path.clone()));
        }
        for pr in &problems {
            roots.push(pr.path.clone());
            roots.extend(pr.local.clone());
            roots.extend(pr.remote.clone());
        }
        let covered = |p: &sync_path::SyncPath| roots.iter().any(|r| r == p || r.is_ancestor_of(p));
        let mut held = Vec::new();
        for id in 1..n {
            let node = &g.nodes[id];
            if !blocked[id] || self.frozen(id) || fate[id] == Fate::Dead {
                continue;
            }
            let local = node.local.map(|l| l.path.clone());
            let remote = node.remote.map(|r| r.path.clone());
            let outside = local.as_ref().is_some_and(|p| !covered(p))
                || remote.as_ref().is_some_and(|p| !covered(p));
            if !outside {
                continue;
            }
            // The nearest frozen ancestor by final placement.
            let mut cur = node.place.as_ref().map(|p| p.parent);
            let mut waiting_for = None;
            while let Some(c) = cur {
                if c == ROOT {
                    break;
                }
                if self.frozen(c) {
                    waiting_for = Some(self.path_of(c));
                    break;
                }
                cur = g.nodes[c].place.as_ref().map(|p| p.parent);
            }
            if let Some(waiting_for) = waiting_for {
                held.push(Held {
                    local,
                    remote,
                    waiting_for,
                });
            }
        }
        problems.sort_by(|a, b| a.path.cmp(&b.path));
        let any_unknown = g.nodes.iter().any(|node| node.unknown);
        let complete = conflicts.is_empty() && problems.is_empty() && !any_unknown && clean[ROOT];
        Decisions {
            fate,
            content,
            blocked,
            clean,
            conflicts,
            problems,
            held,
            complete,
            deleted_local,
            deleted_remote,
        }
    }
}
