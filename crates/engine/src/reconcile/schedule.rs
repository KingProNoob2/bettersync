//! Step 6: turn decisions into ops with concrete paths, in a valid order.
//!
//! Three simulated trees (local, remote, journal) start as the input
//! describes them. Actions are applied to them in rounds; an action runs
//! only when it's valid in the simulation at that moment (its parent is in
//! place, its target name is free, nothing that must survive is inside what
//! it deletes). The paths an op gets are the simulated paths at that
//! moment, so the executor can run ops one after another without
//! recomputing anything. Moves that block each other (a swap) go through a
//! temporary name. Whatever can't be ordered safely is left for the next
//! run.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sync_path::SyncPath;

use super::build::{Graph, NodeId, ROOT};
use super::decide::{Content, Decisions, Fate};
use super::{
    Conflict, ConflictKind, Held, Item, Kind, Op, Plan, PlannedOp, Problem, ProblemKind, Side,
};

/// A simulated tree: which node is at which path.
struct Sim {
    case_insensitive: bool,
    by_key: BTreeMap<String, NodeId>,
    path: HashMap<NodeId, SyncPath>,
}

/// Keys of the paths strictly inside `key`.
fn inside(key: &str) -> (std::ops::Bound<String>, std::ops::Bound<String>) {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    if key.is_empty() {
        (Excluded(String::new()), Unbounded)
    } else {
        // '0' is the byte after '/'.
        (Included(format!("{key}/")), Excluded(format!("{key}0")))
    }
}

impl Sim {
    fn new(case_insensitive: bool, scope: &SyncPath) -> Self {
        let mut sim = Self {
            case_insensitive,
            by_key: BTreeMap::new(),
            path: HashMap::new(),
        };
        sim.insert(ROOT, scope.clone());
        sim
    }

    fn key(&self, p: &SyncPath) -> String {
        if self.case_insensitive {
            p.case_key()
        } else {
            p.as_str().to_owned()
        }
    }

    fn insert(&mut self, n: NodeId, p: SyncPath) {
        self.by_key.insert(self.key(&p), n);
        self.path.insert(n, p);
    }

    fn path(&self, n: NodeId) -> Option<&SyncPath> {
        self.path.get(&n)
    }

    fn occupant(&self, p: &SyncPath) -> Option<NodeId> {
        self.by_key.get(&self.key(p)).copied()
    }

    /// Whether `p` is free for `n` (empty, or already `n`, as in a
    /// case-only rename).
    fn free_for(&self, p: &SyncPath, n: NodeId) -> bool {
        self.occupant(p).is_none_or(|o| o == n)
    }

    fn at(&self, n: NodeId, p: &SyncPath) -> bool {
        self.path(n) == Some(p)
    }

    /// Nodes strictly inside `n`.
    fn descendants(&self, n: NodeId) -> Vec<NodeId> {
        let Some(p) = self.path(n) else {
            return Vec::new();
        };
        self.by_key
            .range(inside(&self.key(p)))
            .map(|(_, &id)| id)
            .collect()
    }

    fn remove_subtree(&mut self, n: NodeId) {
        for d in self.descendants(n) {
            if let Some(p) = self.path.remove(&d) {
                self.by_key.remove(&self.key(&p));
            }
        }
        if let Some(p) = self.path.remove(&n) {
            self.by_key.remove(&self.key(&p));
        }
    }

    fn move_subtree(&mut self, n: NodeId, to: &SyncPath) {
        let Some(from) = self.path(n).cloned() else {
            return;
        };
        let moved: Vec<(NodeId, SyncPath)> = std::iter::once(n)
            .chain(self.descendants(n))
            .filter_map(|id| {
                let old = self.path.get(&id)?;
                Some((id, old.rebase(&from, to)?))
            })
            .collect();
        for (id, _) in &moved {
            if let Some(p) = self.path.remove(id) {
                self.by_key.remove(&self.key(&p));
            }
        }
        for (id, p) in moved {
            self.insert(id, p);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Move(NodeId, Side),
    JournalMove(NodeId),
    Delete(NodeId, Side),
    Forget(NodeId),
    Create(NodeId),
    Transfer(NodeId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ns {
    Local,
    Remote,
    Journal,
}

/// Dependencies from the paths ops touch: an op waits for earlier ops on
/// the same path, an ancestor, or (for ops on whole subtrees) anything
/// inside.
struct Deps {
    case_insensitive: bool,
    last: BTreeMap<(Ns, String), usize>,
}

impl Deps {
    fn key(&self, ns: Ns, p: &SyncPath) -> String {
        if ns == Ns::Local && self.case_insensitive {
            p.case_key()
        } else {
            p.as_str().to_owned()
        }
    }

    fn add(&mut self, op: usize, touches: &[(Ns, &SyncPath, bool)]) -> Vec<usize> {
        let mut deps = BTreeSet::new();
        for &(ns, p, subtree) in touches {
            let key = self.key(ns, p);
            // The path itself and its ancestors.
            let mut prefix = key.as_str();
            loop {
                if let Some(&d) = self.last.get(&(ns, prefix.to_owned())) {
                    deps.insert(d);
                }
                match prefix.rfind('/') {
                    Some(i) => prefix = &prefix[..i],
                    None => break,
                }
            }
            if subtree {
                let (lo, hi) = inside(&key);
                let lo = lo.map(|k| (ns, k));
                let hi = hi.map(|k| (ns, k));
                let within: Vec<(Ns, String)> =
                    self.last.range((lo, hi)).map(|(k, _)| k.clone()).collect();
                for k in within {
                    if let Some(d) = self.last.remove(&k) {
                        deps.insert(d);
                    }
                }
            }
        }
        for &(ns, p, _) in touches {
            let key = self.key(ns, p);
            self.last.insert((ns, key), op);
        }
        deps.remove(&op);
        deps.into_iter().collect()
    }
}

struct Scheduler<'g, 'a> {
    g: &'g Graph<'a>,
    d: &'g Decisions,
    local: Sim,
    remote: Sim,
    journal: Sim,
    deps: Deps,
    ops: Vec<PlannedOp>,
    swaps: usize,
    /// Nodes whose ops couldn't be ordered.
    skipped: BTreeSet<NodeId>,
    conflicts: Vec<Conflict>,
    problems: Vec<Problem>,
    held: Vec<Held>,
    /// Server items whose ETag ops of this plan change (anything changed
    /// inside them, or they moved).
    remote_dirty: BTreeSet<NodeId>,
}

pub(super) fn schedule(g: &Graph<'_>, d: &Decisions) -> Plan {
    let mut s = Scheduler {
        g,
        d,
        local: Sim::new(g.case_insensitive, &g.scope),
        remote: Sim::new(false, &g.scope),
        journal: Sim::new(false, &g.scope),
        deps: Deps {
            case_insensitive: g.case_insensitive,
            last: BTreeMap::new(),
        },
        ops: Vec::new(),
        swaps: 0,
        skipped: BTreeSet::new(),
        conflicts: d.conflicts.clone(),
        problems: d.problems.clone(),
        held: d.held.clone(),
        remote_dirty: BTreeSet::new(),
    };
    for (n, node) in g.nodes.iter().enumerate().skip(1) {
        if node.place.is_none() {
            continue;
        }
        if let (Some(l), Some(_)) = (node.local, &node.local_place) {
            s.local.insert(n, l.path.clone());
        }
        if let (Some(r), Some(_)) = (node.remote, &node.remote_place) {
            s.remote.insert(n, r.path.clone());
        }
        if let (Some(b), Some(_)) = (node.base, &node.base_place) {
            s.journal.insert(n, b.path.clone());
        }
    }

    let acts = s.actions();
    s.run(acts);
    s.record_dirs();

    s.conflicts.sort_by(|a, b| a.path.cmp(&b.path));
    s.problems.sort_by(|a, b| a.path.cmp(&b.path));
    Plan {
        ops: s.ops,
        conflicts: s.conflicts,
        problems: s.problems,
        held: s.held,
        guard: None,
        complete: d.complete && s.skipped.is_empty(),
    }
}

impl Scheduler<'_, '_> {
    fn fin(&self, n: NodeId) -> &SyncPath {
        self.g.final_path[n]
            .as_ref()
            .expect("placed nodes have a final path")
    }

    fn parent(&self, n: NodeId) -> NodeId {
        self.g.nodes[n].place.as_ref().map_or(ROOT, |p| p.parent)
    }

    fn sim(&self, side: Side) -> &Sim {
        match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        }
    }

    fn sim_mut(&mut self, side: Side) -> &mut Sim {
        match side {
            Side::Local => &mut self.local,
            Side::Remote => &mut self.remote,
        }
    }

    /// The node's final parent is in its final place in `sim`.
    fn parent_ready(&self, sim: &Sim, n: NodeId) -> bool {
        let p = self.parent(n);
        p == ROOT
            || self.g.final_path[p]
                .as_ref()
                .is_some_and(|fp| sim.at(p, fp))
    }

    fn actions(&self) -> Vec<Act> {
        let g = self.g;
        let d = self.d;
        let mut moves = Vec::new();
        let mut journal_moves = Vec::new();
        let mut deletes = Vec::new();
        let mut forgets = Vec::new();
        let mut creates = Vec::new();
        let mut transfers = Vec::new();
        for (n, node) in g.nodes.iter().enumerate().skip(1) {
            if d.blocked[n] {
                continue;
            }
            match d.fate[n] {
                Fate::Live => {
                    let Some(place) = &node.place else { continue };
                    let mut side_moves = 0;
                    for side in [Side::Local, Side::Remote] {
                        if node.present(side) && node.side_place(side) != Some(place) {
                            moves.push(Act::Move(n, side));
                            side_moves += 1;
                        }
                    }
                    if side_moves == 0
                        && node.base.is_some()
                        && node.base_place.as_ref() != Some(place)
                    {
                        journal_moves.push(Act::JournalMove(n));
                    }
                    match d.content[n] {
                        Content::Nothing => {}
                        Content::Mkdir(_) | Content::RecordDir => creates.push(Act::Create(n)),
                        Content::Upload | Content::Download | Content::Record => {
                            if node.base.is_some() && node.local.is_some() && node.remote.is_some()
                            {
                                transfers.push(Act::Transfer(n));
                            } else {
                                creates.push(Act::Create(n));
                            }
                        }
                    }
                }
                Fate::Delete { on } => {
                    let parent = node.base_place.as_ref().map_or(ROOT, |p| p.parent);
                    if !matches!(d.fate[parent], Fate::Delete { .. } | Fate::Gone)
                        || d.blocked[parent]
                    {
                        deletes.push(Act::Delete(n, on));
                    }
                }
                Fate::Gone => {
                    let parent = node.base_place.as_ref().map_or(ROOT, |p| p.parent);
                    if !matches!(d.fate[parent], Fate::Delete { .. } | Fate::Gone)
                        || d.blocked[parent]
                    {
                        forgets.push(Act::Forget(n));
                    }
                }
                Fate::Kept | Fate::Dead => {}
            }
        }
        let depth = |a: &Act| match *a {
            Act::Move(n, _) | Act::JournalMove(n) | Act::Create(n) | Act::Transfer(n) => {
                self.g.final_path[n].as_ref().map_or(0, SyncPath::depth)
            }
            Act::Delete(n, _) | Act::Forget(n) => {
                self.g.nodes[n].any_path().map_or(0, SyncPath::depth)
            }
        };
        let path = |a: &Act| match *a {
            Act::Move(n, _) | Act::JournalMove(n) | Act::Create(n) | Act::Transfer(n) => {
                self.g.final_path[n].clone()
            }
            Act::Delete(n, _) | Act::Forget(n) => self.g.nodes[n].any_path().cloned(),
        };
        let mut all = Vec::new();
        for mut group in [moves, journal_moves, deletes, forgets, creates, transfers] {
            group.sort_by(|a, b| depth(a).cmp(&depth(b)).then_with(|| path(a).cmp(&path(b))));
            all.extend(group);
        }
        all
    }

    fn run(&mut self, mut pending: Vec<Act>) {
        let max_swaps = pending.len();
        loop {
            let mut progress = false;
            let mut rest = Vec::with_capacity(pending.len());
            for act in pending {
                if self.try_act(act) {
                    progress = true;
                } else {
                    rest.push(act);
                }
            }
            pending = rest;
            if pending.is_empty() {
                return;
            }
            if !progress && (self.swaps >= max_swaps || !self.break_swap(&pending)) {
                break;
            }
        }
        self.report_skipped(&pending);
    }

    /// What couldn't be ordered. A move or creation whose name is held by
    /// another item (one in conflict, typically, which stays where it is)
    /// becomes a clash of its own; everything else waits for it.
    fn report_skipped(&mut self, pending: &[Act]) {
        let mut blamed: Vec<(NodeId, SyncPath)> = vec![];
        for &act in pending {
            let (Act::Move(n, _)
            | Act::JournalMove(n)
            | Act::Delete(n, _)
            | Act::Forget(n)
            | Act::Create(n)
            | Act::Transfer(n)) = act;
            self.skipped.insert(n);
            let sides: Vec<Side> = match act {
                Act::Move(_, side) => vec![side],
                Act::Create(_) => vec![Side::Local, Side::Remote],
                _ => vec![],
            };
            let target = self.fin(n).clone();
            for side in sides {
                let sim = self.sim(side);
                let Some(occupant) = sim.occupant(&target) else {
                    continue;
                };
                if occupant == n
                    || !self.parent_ready(sim, n)
                    || blamed.iter().any(|(b, _)| *b == n)
                {
                    continue;
                }
                let other = sim.path(occupant).cloned().unwrap_or_default();
                let node = &self.g.nodes[n];
                if other.as_str() == target.as_str() {
                    self.conflicts.push(Conflict {
                        path: node.any_path().cloned().unwrap_or_default(),
                        kind: ConflictKind::NameClash,
                        base: node.base.cloned(),
                        local: node.local.cloned(),
                        remote: node.remote.cloned(),
                    });
                } else {
                    self.problems.push(Problem {
                        kind: ProblemKind::CaseClash { other },
                        path: target.clone(),
                        local: node.local.map(|l| l.path.clone()),
                        remote: node.remote.map(|r| r.path.clone()),
                    });
                }
                blamed.push((n, target.clone()));
            }
        }
        for &n in &self.skipped {
            if blamed.iter().any(|(b, _)| *b == n) {
                continue;
            }
            let node = &self.g.nodes[n];
            let target = self.fin(n);
            let waiting_for = blamed
                .iter()
                .find(|(_, p)| p.is_ancestor_of(target))
                .map_or_else(|| target.clone(), |(_, p)| p.clone());
            self.held.push(Held {
                local: node.local.map(|l| l.path.clone()),
                remote: node.remote.map(|r| r.path.clone()),
                waiting_for,
            });
        }
    }

    /// Two moves waiting on each other's names: send one through a
    /// temporary name in its current folder.
    fn break_swap(&mut self, pending: &[Act]) -> bool {
        for &act in pending {
            let Act::Move(n, side) = act else { continue };
            let target = self.fin(n).clone();
            let Some(occupant) = self.sim(side).occupant(&target) else {
                continue;
            };
            if occupant == n || !pending.contains(&Act::Move(occupant, side)) {
                continue;
            }
            let Some(from) = self.sim(side).path(occupant).cloned() else {
                continue;
            };
            let Some(dir) = from.parent() else { continue };
            self.swaps += 1;
            let name = swap_name(self.swaps, from.name());
            let Ok(tmp) = dir.join(&name) else { continue };
            if !self.sim(side).free_for(&tmp, occupant) {
                continue;
            }
            // The journal follows when it agreed with this side.
            let journal =
                (self.journal.path(occupant) == Some(&from)).then(|| (from.clone(), tmp.clone()));
            self.emit_move(occupant, side, from, tmp, journal);
            return true;
        }
        false
    }

    fn emit(&mut self, op: Op, touches: &[(Ns, &SyncPath, bool)]) {
        let idx = self.ops.len();
        let deps = self.deps.add(idx, touches);
        self.ops.push(PlannedOp { op, deps });
    }

    fn emit_move(
        &mut self,
        n: NodeId,
        side: Side,
        from: SyncPath,
        to: SyncPath,
        journal: Option<(SyncPath, SyncPath)>,
    ) {
        if side == Side::Remote {
            self.dirty_remote(&from);
        }
        self.sim_mut(side).move_subtree(n, &to);
        if side == Side::Remote {
            self.dirty_remote(&to);
        }
        if journal.is_some() {
            self.journal.move_subtree(n, &to);
        }
        let ns = match side {
            Side::Local => Ns::Local,
            Side::Remote => Ns::Remote,
        };
        let mut touches = vec![(ns, &from, true), (ns, &to, true)];
        if let Some((jf, jt)) = &journal {
            touches.push((Ns::Journal, jf, true));
            touches.push((Ns::Journal, jt, true));
        }
        let touches: Vec<(Ns, SyncPath, bool)> = touches
            .into_iter()
            .map(|(a, b, c)| (a, b.clone(), c))
            .collect();
        let refs: Vec<(Ns, &SyncPath, bool)> =
            touches.iter().map(|(a, b, c)| (*a, b, *c)).collect();
        let op = match side {
            Side::Local => Op::MoveLocal { from, to, journal },
            Side::Remote => Op::MoveRemote { from, to, journal },
        };
        self.emit(op, &refs);
    }

    fn try_act(&mut self, act: Act) -> bool {
        match act {
            Act::Move(n, side) => self.try_move(n, side),
            Act::JournalMove(n) => self.try_journal_move(n),
            Act::Delete(n, side) => self.try_delete(n, side),
            Act::Forget(n) => self.try_forget(n),
            Act::Create(n) => self.try_create(n),
            Act::Transfer(n) => self.try_transfer(n),
        }
    }

    fn try_move(&mut self, n: NodeId, side: Side) -> bool {
        let target = self.fin(n).clone();
        let sim = self.sim(side);
        let Some(from) = sim.path(n).cloned() else {
            return false;
        };
        if from == target {
            return true;
        }
        if !self.parent_ready(sim, n) || !sim.free_for(&target, n) || from.is_ancestor_of(&target) {
            return false;
        }
        let journal = match self.journal.path(n).cloned() {
            Some(jp) if jp != target => {
                if !self.parent_ready(&self.journal, n) || !self.journal.free_for(&target, n) {
                    return false;
                }
                Some((jp, target.clone()))
            }
            _ => None,
        };
        self.emit_move(n, side, from, target, journal);
        true
    }

    fn try_journal_move(&mut self, n: NodeId) -> bool {
        let target = self.fin(n).clone();
        let Some(from) = self.journal.path(n).cloned() else {
            return true;
        };
        if from == target {
            return true;
        }
        if !self.parent_ready(&self.journal, n)
            || !self.journal.free_for(&target, n)
            || from.is_ancestor_of(&target)
        {
            return false;
        }
        self.journal.move_subtree(n, &target);
        self.emit(
            Op::JournalMove {
                from: from.clone(),
                to: target.clone(),
            },
            &[(Ns::Journal, &from, true), (Ns::Journal, &target, true)],
        );
        true
    }

    /// Everything inside `n` in `sim` is being deleted or forgotten with it.
    fn only_doomed_inside(&self, sim: &Sim, n: NodeId) -> bool {
        sim.descendants(n).iter().all(|&m| {
            matches!(self.d.fate[m], Fate::Delete { .. } | Fate::Gone) && !self.d.blocked[m]
        })
    }

    fn try_delete(&mut self, n: NodeId, side: Side) -> bool {
        let Some(path) = self.sim(side).path(n).cloned() else {
            return false;
        };
        let Some(jpath) = self.journal.path(n).cloned() else {
            return false;
        };
        if !self.only_doomed_inside(self.sim(side), n) || !self.only_doomed_inside(&self.journal, n)
        {
            return false;
        }
        let node = &self.g.nodes[n];
        let kind = node.kind();
        let op = match side {
            Side::Local => Op::DeleteLocal {
                path: path.clone(),
                kind,
                guard: node
                    .local
                    .filter(|l| l.kind == Kind::File)
                    .map(super::LocalItem::guard),
                journal: jpath.clone(),
            },
            Side::Remote => Op::DeleteRemote {
                path: path.clone(),
                kind,
                if_match: node
                    .remote
                    .map(|r| r.etag.clone())
                    .filter(|_| !self.remote_dirty.contains(&n)),
                journal: jpath.clone(),
            },
        };
        if side == Side::Remote {
            self.dirty_remote(&path);
        }
        self.sim_mut(side).remove_subtree(n);
        self.journal.remove_subtree(n);
        let ns = match side {
            Side::Local => Ns::Local,
            Side::Remote => Ns::Remote,
        };
        self.emit(op, &[(ns, &path, true), (Ns::Journal, &jpath, true)]);
        true
    }

    /// Mark the server item at `path` and everything above it as changed.
    fn dirty_remote(&mut self, path: &SyncPath) {
        let mut cur = Some(path.clone());
        while let Some(p) = cur {
            if let Some(n) = self.remote.occupant(&p) {
                self.remote_dirty.insert(n);
            }
            cur = p.parent();
        }
    }

    fn try_forget(&mut self, n: NodeId) -> bool {
        let Some(jpath) = self.journal.path(n).cloned() else {
            return true;
        };
        if !self.only_doomed_inside(&self.journal, n) {
            return false;
        }
        self.journal.remove_subtree(n);
        self.emit(
            Op::Forget {
                path: jpath.clone(),
            },
            &[(Ns::Journal, &jpath, true)],
        );
        true
    }

    fn item(&self, n: NodeId, path: &SyncPath, keep_etag: bool) -> Item {
        let node = &self.g.nodes[n];
        let checksum = node
            .local
            .and_then(|l| l.checksum.clone())
            .or_else(|| node.remote.and_then(|r| r.checksum.clone()))
            .or_else(|| node.base.and_then(|b| b.checksum.clone()));
        let mut remote = node.remote.map(super::RemoteItem::state);
        if !keep_etag && let Some(r) = &mut remote {
            r.etag.clear();
        }
        Item {
            path: path.clone(),
            kind: node.kind(),
            local: node.local.map(super::LocalItem::state),
            remote,
            checksum: if node.kind() == Kind::Dir {
                None
            } else {
                checksum
            },
        }
    }

    /// A new node: create it on the side that lacks it.
    fn try_create(&mut self, n: NodeId) -> bool {
        let target = self.fin(n).clone();
        let node = &self.g.nodes[n];
        let jready = self.parent_ready(&self.journal, n) && self.journal.free_for(&target, n);
        if !jready {
            return false;
        }
        let touches = [
            (Ns::Local, &target, false),
            (Ns::Remote, &target, false),
            (Ns::Journal, &target, false),
        ];
        let op = match self.d.content[n] {
            Content::Mkdir(_) | Content::Upload | Content::Download
                if !self.creatable(n, &target) =>
            {
                return false;
            }
            Content::Mkdir(Side::Local) => {
                let Some(r) = node.remote else { return false };
                self.local.insert(n, target.clone());
                let mut remote = r.clone();
                remote.path = target.clone();
                Op::MkdirLocal {
                    path: target.clone(),
                    remote,
                }
            }
            Content::Mkdir(Side::Remote) => {
                self.remote.insert(n, target.clone());
                self.dirty_remote(&target);
                Op::MkdirRemote {
                    path: target.clone(),
                }
            }
            Content::Upload => {
                let Some(l) = node.local else { return false };
                self.remote.insert(n, target.clone());
                self.dirty_remote(&target);
                let mut local = l.clone();
                local.path = target.clone();
                Op::Upload {
                    path: target.clone(),
                    local,
                    if_match: None,
                }
            }
            Content::Download => {
                let Some(r) = node.remote else { return false };
                self.local.insert(n, target.clone());
                let mut remote = r.clone();
                remote.path = target.clone();
                Op::Download {
                    path: target.clone(),
                    remote,
                    replace: None,
                }
            }
            Content::Record | Content::RecordDir => {
                if !self.local.at(n, &target) || !self.remote.at(n, &target) {
                    return false;
                }
                // A directory's ETag is recorded only once its contents
                // are in sync (a later run does it).
                let keep_etag = self.d.content[n] == Content::Record;
                Op::Record {
                    item: self.item(n, &target, keep_etag),
                }
            }
            Content::Nothing => return true,
        };
        self.journal.insert(n, target.clone());
        self.emit(op, &touches);
        true
    }

    /// The side that has the node has it in place, and the other side has
    /// room for it.
    fn creatable(&self, n: NodeId, target: &SyncPath) -> bool {
        let node = &self.g.nodes[n];
        let (have, lack) = if node.local.is_some() {
            (&self.local, &self.remote)
        } else {
            (&self.remote, &self.local)
        };
        have.at(n, target) && self.parent_ready(lack, n) && lack.free_for(target, n)
    }

    /// Content of a node both sides and the journal already have, in place.
    fn try_transfer(&mut self, n: NodeId) -> bool {
        let target = self.fin(n).clone();
        if !self.local.at(n, &target) || !self.remote.at(n, &target) || !self.journal.at(n, &target)
        {
            return false;
        }
        let node = &self.g.nodes[n];
        let (Some(l), Some(r)) = (node.local, node.remote) else {
            return true;
        };
        let op = match self.d.content[n] {
            Content::Upload => {
                let mut local = l.clone();
                local.path = target.clone();
                self.dirty_remote(&target);
                Op::Upload {
                    path: target.clone(),
                    local,
                    if_match: Some(r.etag.clone()),
                }
            }
            Content::Download => {
                let mut remote = r.clone();
                remote.path = target.clone();
                Op::Download {
                    path: target.clone(),
                    remote,
                    replace: Some(l.guard()),
                }
            }
            Content::Record => Op::Record {
                item: self.item(n, &target, true),
            },
            _ => return true,
        };
        self.emit(
            op,
            &[
                (Ns::Local, &target, false),
                (Ns::Remote, &target, false),
                (Ns::Journal, &target, false),
            ],
        );
        true
    }

    /// Directories whose server ETag (or local identity) changed get their
    /// new state recorded after everything inside them, deepest first, and
    /// only if nothing inside was left out.
    fn record_dirs(&mut self) {
        let g = self.g;
        let mut unclean = vec![false; g.nodes.len()];
        for &n in &self.skipped {
            // Above where it would go, and above where the journal and
            // the server have it (a move that didn't happen leaves the
            // journal disagreeing with those folders' ETags).
            let mut cur = n;
            while cur != ROOT {
                unclean[cur] = true;
                cur = g.nodes[cur].place.as_ref().map_or(ROOT, |p| p.parent);
            }
            let node = &g.nodes[n];
            for place in [&node.base_place, &node.remote_place].into_iter().flatten() {
                let mut cur = place.parent;
                while cur != ROOT && !unclean[cur] {
                    unclean[cur] = true;
                    cur = g.nodes[cur].place.as_ref().map_or(ROOT, |p| p.parent);
                }
            }
        }
        let mut dirs: Vec<NodeId> = (1..g.nodes.len())
            .filter(|&n| {
                let node = &g.nodes[n];
                let (Some(base), Some(l), Some(r)) = (node.base, node.local, node.remote) else {
                    return false;
                };
                base.kind == Kind::Dir
                    && self.d.fate[n] == Fate::Live
                    && self.d.clean[n]
                    && !unclean[n]
                    && (base.local != Some(l.state()) || base.remote.as_ref() != Some(&r.state()))
            })
            .collect();
        dirs.sort_by_key(|&n| std::cmp::Reverse(self.fin(n).depth()));
        for n in dirs {
            let target = self.fin(n).clone();
            if !self.local.at(n, &target)
                || !self.remote.at(n, &target)
                || !self.journal.at(n, &target)
            {
                continue;
            }
            let item = self.item(n, &target, true);
            self.emit(
                Op::Record { item },
                &[
                    (Ns::Local, &target, false),
                    (Ns::Remote, &target, false),
                    (Ns::Journal, &target, true),
                ],
            );
        }
    }
}

/// The longest temporary name: the server takes 250 characters, and 250
/// bytes fit every local file system.
const MAX_SWAP_NAME: usize = 250;

/// `.bsync-swap-N-<name>`, with `name` cut short (on a character boundary)
/// so the whole stays within [`MAX_SWAP_NAME`] bytes.
pub(super) fn swap_name(n: usize, name: &str) -> String {
    let mut out = format!(".bsync-swap-{n}-");
    let mut end = name.len().min(MAX_SWAP_NAME.saturating_sub(out.len()));
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&name[..end]);
    out
}
