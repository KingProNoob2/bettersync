//! The reconciler: compares the base (the journal: what both sides last
//! agreed on) with the local and the remote side and decides what to do.
//!
//! It is a pure function, with no I/O, no clock and no randomness:
//! [`reconcile`] takes snapshots and returns a [`Plan`]. That's what makes
//! the decision table testable cell by cell, and the whole thing testable
//! with random histories (`crates/engine/tests/`).
//!
//! How it works (details in `docs/RECONCILER.md`):
//!
//! 1. **Nodes.** Every base item, local item and remote item is matched to a
//!    *node*. Local items match a base item by `(device, inode)`, remote
//!    items by `oc:fileid`, and otherwise by path. A matched item somewhere
//!    else than its base location is a move.
//! 2. **Placement.** Each node gets a final parent and name. A move on one
//!    side wins over the base, moves on both sides to different places are a
//!    conflict, and moves that would form a cycle are a conflict.
//! 3. **Deletions.** An item gone on one side is deleted on the other only
//!    if nothing in it changed there. Otherwise it's a conflict (§7 of the
//!    plan: always ask).
//! 4. **Names.** Two items that want the same name are a conflict, or a
//!    problem when only the case differs on a case-insensitive file system.
//! 5. **Content.** Changed on one side: transfer. On both: equal checksums
//!    mean nothing to do, otherwise a conflict.
//! 6. **Scheduling.** The actions are run against simulated local, remote
//!    and journal trees to find an order where every step is valid, with
//!    concrete paths. Dependencies between ops come from the paths they
//!    touch.
//!
//! Nothing inside a conflict, a problem, or a subtree one side couldn't read
//! is touched. Items absent from a side are deleted only when the side was
//! fully known.

mod build;
mod decide;
mod schedule;
#[cfg(test)]
mod tests;
mod trim;

pub use journal::{Item, Kind, LocalState, RemoteState};
pub use sync_path::NameProblem;
use sync_path::SyncPath;
pub use trim::{Known, Sides, trim};

use crate::ignore::IgnoreRules;
use crate::local::LocalEntry;

/// A file or directory on the local side, as the reconciler sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalItem {
    /// NFC path from the sync root.
    pub path: SyncPath,
    /// File or directory.
    pub kind: Kind,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// Device (Unix) or volume serial number (Windows).
    pub device: u64,
    /// Inode (Unix) or file index (Windows).
    pub inode: u64,
    /// `SHA1:<hex>` if it was computed (see [`hash_candidates`]).
    pub checksum: Option<String>,
}

impl LocalItem {
    /// The journal's view of this item.
    pub fn state(&self) -> LocalState {
        LocalState {
            device: self.device,
            inode: self.inode,
            mtime_ns: self.mtime_ns,
            size: self.size,
        }
    }

    fn guard(&self) -> LocalGuard {
        LocalGuard {
            size: self.size,
            mtime_ns: self.mtime_ns,
        }
    }
}

impl From<LocalEntry> for LocalItem {
    fn from(e: LocalEntry) -> Self {
        Self {
            path: e.path,
            kind: e.kind,
            size: e.size,
            mtime_ns: e.mtime_ns,
            device: e.device,
            inode: e.inode,
            checksum: None,
        }
    }
}

impl From<&LocalEntry> for LocalItem {
    fn from(e: &LocalEntry) -> Self {
        Self {
            path: e.path.clone(),
            kind: e.kind,
            size: e.size,
            mtime_ns: e.mtime_ns,
            device: e.device,
            inode: e.inode,
            checksum: None,
        }
    }
}

/// A file or directory on the server, as the reconciler sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteItem {
    /// NFC path from the sync root.
    pub path: SyncPath,
    /// File or directory.
    pub kind: Kind,
    /// `oc:fileid`.
    pub file_id: String,
    /// ETag without quotes. A directory's ETag changes when anything inside
    /// it changes.
    pub etag: String,
    /// Modification time, Unix seconds.
    pub mtime: i64,
    /// Size in bytes (for directories, the server's total of the contents).
    pub size: u64,
    /// `oc:permissions`.
    pub permissions: String,
    /// `SHA1:<hex>` if the server has one (`oc:checksums`).
    pub checksum: Option<String>,
}

impl RemoteItem {
    /// The journal's view of this item.
    pub fn state(&self) -> RemoteState {
        RemoteState {
            file_id: self.file_id.clone(),
            etag: self.etag.clone(),
            mtime: self.mtime,
            size: self.size,
            permissions: self.permissions.clone(),
        }
    }
}

/// What the reconciler looks at. All three sides cover the same subtree,
/// `scope`, completely, so an item missing from `remote` really is gone
/// from the server. The one exception: the contents of a folder that is
/// settled on every side, all the way down, may be left out of all three
/// together ([`trim`] does that, and fills in what the engine knows is
/// as in the journal).
#[derive(Debug, Clone, Copy)]
pub struct Input<'a> {
    /// The directory being reconciled (the sync root for a full run). The
    /// items are the ones strictly inside it.
    pub scope: &'a SyncPath,
    /// The journal's items inside `scope`.
    pub base: &'a [Item],
    /// The local scan of `scope`.
    pub local: &'a [LocalItem],
    /// Local paths whose contents are unknown: directories that couldn't be
    /// read, and paths the scanner reported problems for (symlinks, special
    /// files). Nothing at or below them is changed on either side.
    pub local_unknown: &'a [SyncPath],
    /// Local directories holding items that can't be synced (names the
    /// scanner can't use). They sync as usual, but aren't deleted locally
    /// when the server deletes them: the unsynced items would go with them.
    pub local_kept: &'a [SyncPath],
    /// Local folders that directly hold items the ignore rules skip and
    /// that aren't marked deletable (`]`). The scanner doesn't report such
    /// items as entries; a folder holding them isn't deleted here when the
    /// server deletes it, so they aren't deleted with it. (Ignored items
    /// that are in `local` or `remote` count too.)
    pub local_ignored: &'a [SyncPath],
    /// The remote listing of `scope`.
    pub remote: &'a [RemoteItem],
    /// Remote paths whose listing failed.
    pub remote_unknown: &'a [SyncPath],
    /// `oc:permissions` of the scope directory on the server.
    pub remote_scope_permissions: &'a str,
    /// Number of items in the whole journal, for the mass-delete guard.
    pub journal_total: usize,
}

/// Settings that shape the plan.
#[derive(Debug, Clone)]
pub struct Options<'a> {
    /// Ignored items are invisible on every side.
    pub ignore: &'a IgnoreRules,
    /// Selective sync: remote paths that aren't synced (and everything in
    /// them). Invisible on every side.
    pub excluded: &'a [SyncPath],
    /// Build output folders ([`crate::build_output`]), sorted: invisible on
    /// every side, and deletable like ignored items marked `]`.
    pub build_output: &'a [SyncPath],
    /// The local file system ignores case (APFS and NTFS by default).
    pub case_insensitive: bool,
    /// Refuse remote names Windows can't store.
    pub windows_names: bool,
    /// Names the server refuses: not uploaded.
    pub server_names: Option<&'a sync_path::ServerNames>,
    /// Treat two files with the same size and modification time (to the
    /// second) as equal when no checksums decide it. Used when adopting a
    /// folder (Phase 6).
    pub trust_size_and_mtime: bool,
    /// When the mass-delete guard trips.
    pub mass_delete: MassDelete,
}

impl<'a> Options<'a> {
    /// Defaults for this OS.
    pub fn new(ignore: &'a IgnoreRules) -> Self {
        Self {
            ignore,
            excluded: &[],
            build_output: &[],
            case_insensitive: cfg!(any(target_os = "macos", target_os = "windows")),
            windows_names: cfg!(windows),
            server_names: None,
            trust_size_and_mtime: false,
            mass_delete: MassDelete::default(),
        }
    }
}

/// Thresholds for the mass-delete guard: it trips when a plan deletes more
/// than `max_items` items on one side, or more than `fraction` of all items
/// and at least `min_items`.
#[derive(Debug, Clone, Copy)]
pub struct MassDelete {
    /// Absolute limit.
    pub max_items: usize,
    /// Relative limit (of the whole journal).
    pub fraction: f64,
    /// The relative limit applies from this many deletions on.
    pub min_items: usize,
}

impl Default for MassDelete {
    fn default() -> Self {
        Self {
            max_items: 500,
            fraction: 0.25,
            min_items: 10,
        }
    }
}

/// One side of the sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    /// This computer.
    Local,
    /// The server.
    Remote,
}

impl Side {
    /// The other side.
    pub fn other(self) -> Self {
        match self {
            Side::Local => Side::Remote,
            Side::Remote => Side::Local,
        }
    }
}

/// What a local file must still look like for an op to touch it. If it
/// changed since the scan, the executor skips the op; the next run sees the
/// change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalGuard {
    /// Size in bytes.
    pub size: u64,
    /// Modification time in nanoseconds.
    pub mtime_ns: i64,
}

/// One step of a plan. Paths are where things are at the moment the op
/// runs, after the ops it depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Create a local directory.
    MkdirLocal {
        /// Where.
        path: SyncPath,
        /// The server directory it mirrors (its path is `path`).
        remote: RemoteItem,
    },
    /// Create a directory on the server.
    MkdirRemote {
        /// Where.
        path: SyncPath,
    },
    /// Send a local file to the server.
    Upload {
        /// Where, on both sides.
        path: SyncPath,
        /// The local file as scanned.
        local: LocalItem,
        /// The server version being replaced (`If-Match`), or `None` for a
        /// new file (`If-None-Match: *`).
        if_match: Option<String>,
    },
    /// Fetch a file from the server.
    Download {
        /// Where, on both sides.
        path: SyncPath,
        /// The server file as listed.
        remote: RemoteItem,
        /// The local file being replaced, or `None` if there must be none.
        replace: Option<LocalGuard>,
    },
    /// Move or rename locally.
    MoveLocal {
        /// From.
        from: SyncPath,
        /// To (must not exist).
        to: SyncPath,
        /// Journal subtree move to apply with it.
        journal: Option<(SyncPath, SyncPath)>,
    },
    /// Move or rename on the server.
    MoveRemote {
        /// From.
        from: SyncPath,
        /// To (must not exist).
        to: SyncPath,
        /// Journal subtree move to apply with it.
        journal: Option<(SyncPath, SyncPath)>,
    },
    /// Move a local file or directory to the trash.
    DeleteLocal {
        /// What.
        path: SyncPath,
        /// File or directory.
        kind: Kind,
        /// For files: what it must still look like.
        guard: Option<LocalGuard>,
        /// Journal subtree to drop with it.
        journal: SyncPath,
    },
    /// Delete on the server (it goes to the server's trash bin).
    DeleteRemote {
        /// What.
        path: SyncPath,
        /// File or directory.
        kind: Kind,
        /// ETag it must still have (`If-Match`). For a directory this
        /// covers everything inside it. `None` when earlier ops of this
        /// plan changed something inside the directory (so its ETag
        /// changed too): the executor then lists it again and deletes it
        /// only if it holds nothing the plan doesn't know about.
        if_match: Option<String>,
        /// Journal subtree to drop with it.
        journal: SyncPath,
    },
    /// Write a journal item; no file changes.
    Record {
        /// The new base.
        item: Item,
    },
    /// Move a journal subtree; both sides already moved.
    JournalMove {
        /// From.
        from: SyncPath,
        /// To.
        to: SyncPath,
    },
    /// Drop a journal subtree; both sides already deleted it.
    Forget {
        /// What.
        path: SyncPath,
    },
}

/// An op and the ops (by index) that must finish first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedOp {
    /// The step.
    pub op: Op,
    /// Indexes of earlier ops in [`Plan::ops`].
    pub deps: Vec<usize>,
}

/// Why an item needs the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictKind {
    /// Changed on both sides, to different content.
    BothModified,
    /// Created on both sides at the same place, with different content or
    /// different kinds.
    BothCreated,
    /// Deleted (directly or with its folder) on one side, changed or moved
    /// on the other. Q1/§7: ask.
    DeletedChanged {
        /// Where it was deleted.
        deleted_on: Side,
    },
    /// Became a directory on one side (or a file), changed on the other.
    TypeChanged,
    /// Moved or renamed differently on the two sides. Q2/§7: ask.
    BothMoved {
        /// Where it is locally.
        local: SyncPath,
        /// Where it is on the server.
        remote: SyncPath,
    },
    /// Two different items want the same name.
    NameClash,
    /// Moves on the two sides would put a folder inside itself.
    MoveCycle,
}

/// An item paused until the user decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// The path it's known by (the base path, or where it is now).
    pub path: SyncPath,
    /// What kind of conflict.
    pub kind: ConflictKind,
    /// The base, if there is one.
    pub base: Option<Item>,
    /// The local item, if any.
    pub local: Option<LocalItem>,
    /// The remote item, if any.
    pub remote: Option<RemoteItem>,
}

/// Why an item can't be synced (it needs a fix, not a decision).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProblemKind {
    /// A server name that differs only in case from another item's; the
    /// local file system can't hold both.
    CaseClash {
        /// The item that keeps the name.
        other: SyncPath,
    },
    /// A server name the local file system can't store.
    InvalidName(NameProblem),
    /// The server doesn't allow this change here (a read-only share).
    ReadOnly {
        /// What was refused: "create", "modify", "delete", "move".
        action: &'static str,
    },
    /// A folder deleted on the server that holds local items with names
    /// that can't be synced. It stays here as it is, so they aren't lost.
    HoldsUnsyncable,
    /// A folder deleted here that holds server items this sync leaves
    /// alone: folders left out of syncing, or items that can't be synced.
    /// It stays on the server, so they aren't lost.
    HoldsUnsyncedOnServer,
    /// A folder deleted on one side that holds, on `kept_on`, items the
    /// ignore rules skip (not those marked deletable with `]`), or the
    /// kept local copy of a folder left out of syncing. Everything else in
    /// it is deleted as usual; the folder stays on `kept_on` with those
    /// items, until the user deletes it there.
    HoldsIgnored {
        /// The side where it stays.
        kept_on: Side,
    },
}

impl std::fmt::Display for ProblemKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CaseClash { other } => write!(
                f,
                "its name differs from {other} only in upper and lower case, which this \
                 disk can't tell apart"
            ),
            Self::InvalidName(problem) => write!(f, "its name {problem}"),
            Self::ReadOnly { action } => write!(
                f,
                "the server doesn't allow you to {action} it (a read-only share)"
            ),
            Self::HoldsUnsyncable => f.write_str(
                "deleted on the server, but kept here: it holds items whose names \
                 can't be synced",
            ),
            Self::HoldsUnsyncedOnServer => f.write_str(
                "deleted here, but kept on the server: it holds folders left out of \
                 syncing or items that can't be synced. Delete it on the server if you \
                 don't need them",
            ),
            Self::HoldsIgnored {
                kept_on: Side::Local,
            } => f.write_str(
                "deleted on the server, but kept here with the items in it that aren't \
                 synced (ignored, or in a folder left out of syncing). Delete it here if \
                 you don't need them",
            ),
            Self::HoldsIgnored {
                kept_on: Side::Remote,
            } => f.write_str(
                "deleted here, but kept on the server with the items in it that this \
                 computer ignores. Delete it on the server if you don't need them",
            ),
        }
    }
}

/// An item left as it is, on both sides, because it can't be synced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// What's wrong.
    pub kind: ProblemKind,
    /// The path the item would have after sync.
    pub path: SyncPath,
    /// Where it is locally, if it exists there.
    pub local: Option<SyncPath>,
    /// Where it is on the server, if it exists there.
    pub remote: Option<SyncPath>,
}

/// An item left alone because it would end up inside something in
/// conflict or with a problem (for example, moved on the server into a
/// folder that can't be created here). Listed only when it sits outside
/// that item on some side, so the UI can say what it waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// Where it is locally, if it exists there.
    pub local: Option<SyncPath>,
    /// Where it is on the server, if it exists there.
    pub remote: Option<SyncPath>,
    /// The conflict or problem it waits for.
    pub waiting_for: SyncPath,
}

/// A reason not to run a plan without the user's go-ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guard {
    /// One side's root is empty while the journal isn't: an unmounted
    /// drive, a wrong server path.
    LostRoot {
        /// The empty side.
        side: Side,
    },
    /// The plan deletes many items on one side.
    MassDelete {
        /// Where they would be deleted.
        side: Side,
        /// How many items (including everything inside folders).
        count: usize,
        /// Items in the journal.
        total: usize,
    },
}

impl Guard {
    /// Whether going past `approved` (a guard the user saw and accepted)
    /// covers this one too: the same side, and no more deleted. A run that
    /// would now delete more stops again.
    pub fn within(&self, approved: &Guard) -> bool {
        match (self, approved) {
            (Self::LostRoot { side: a }, Self::LostRoot { side: b }) => a == b,
            // Accepting that one side is empty accepts deleting its items
            // on the other side.
            (Self::MassDelete { side: a, .. }, Self::LostRoot { side: b }) => *a == b.other(),
            (
                Self::MassDelete { side: a, count, .. },
                Self::MassDelete {
                    side: b,
                    count: seen,
                    ..
                },
            ) => a == b && count <= seen,
            (Self::LostRoot { .. }, Self::MassDelete { .. }) => false,
        }
    }
}

/// What to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The ops, in an order where every op comes after its dependencies.
    pub ops: Vec<PlannedOp>,
    /// Items paused until the user decides.
    pub conflicts: Vec<Conflict>,
    /// Items that can't be synced.
    pub problems: Vec<Problem>,
    /// Items left alone because of a conflict or problem elsewhere.
    pub held: Vec<Held>,
    /// Set when the plan must not run without confirmation.
    pub guard: Option<Guard>,
    /// Nothing in the scope was left out (no conflicts, problems or unknown
    /// subtrees): the scope's ETag may be recorded once the plan succeeded.
    pub complete: bool,
}

impl Plan {
    /// Items deleted per side: (local, remote).
    pub fn deletions(&self) -> (usize, usize) {
        let mut local = 0;
        let mut remote = 0;
        for op in &self.ops {
            match op.op {
                Op::DeleteLocal { .. } => local += 1,
                Op::DeleteRemote { .. } => remote += 1,
                _ => {}
            }
        }
        (local, remote)
    }
}

/// Reconcile `input` under `opts`.
pub fn reconcile(input: &Input<'_>, opts: &Options<'_>) -> Plan {
    let graph = build::Graph::build(input, opts);
    let decisions = decide::decide(&graph, input, opts);
    let mut plan = schedule::schedule(&graph, &decisions);
    plan.guard = graph
        .lost_root()
        .map(|side| Guard::LostRoot { side })
        .or_else(|| decisions.mass_delete_guard(input, opts));
    plan
}

/// Local files whose checksum could change the plan: changed on both sides,
/// created on both sides, or with a new mtime but the same size (maybe only
/// touched). The engine hashes these and reconciles with the checksums
/// filled in; that avoids conflicts and transfers for equal content.
pub fn hash_candidates(input: &Input<'_>, opts: &Options<'_>) -> Vec<SyncPath> {
    build::Graph::build(input, opts).hash_candidates()
}
