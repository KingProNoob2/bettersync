//! Test helpers: an in-memory local file system ([`MemFs`]), an in-memory
//! server ([`MemServer`]), an in-memory journal ([`MemJournal`]), and a
//! [`World`] that plans with the real reconciler and applies plans with
//! [`World::apply`], a model of the executor.
//!
//! The model executor checks every precondition the real one does
//! (`If-Match`, local guards, "target must not exist"), so a plan that
//! passes here is one the real executor can run.
//!
//! [`MemRemote`] puts a [`MemServer`] behind the engine's `Remote` trait, so
//! the real executor can run against it, and [`Faulty`] wraps any `Remote`
//! (this one or the real server) to inject faults at chosen calls.

mod remote;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use engine::ignore::IgnoreRules;
use engine::reconcile::{
    self, Input, Item, Kind, Known, LocalItem, Op, Options, Plan, RemoteItem, Sides,
};
pub use remote::{CallLog, Fault, Faulty, MemRemote};
use sha1::{Digest, Sha1};
pub use sync_path::SyncPath;

/// `SyncPath::new(s).unwrap()`, for tests.
pub fn p(s: &str) -> SyncPath {
    SyncPath::new(s).unwrap_or_else(|e| panic!("bad test path {s:?}: {e}"))
}

/// `SHA1:<hex>` of a string.
pub fn checksum(content: &str) -> String {
    format!("SHA1:{}", hex::encode(Sha1::digest(content.as_bytes())))
}

fn subtree_keys<V>(map: &BTreeMap<String, V>, key: &str) -> Vec<String> {
    let mut keys = vec![];
    if map.contains_key(key) {
        keys.push(key.to_owned());
    }
    keys.extend(
        map.range(format!("{key}/")..format!("{key}0"))
            .map(|(k, _)| k.clone()),
    );
    keys
}

/// Something moved to a trash: the path and every file's content in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trashed {
    /// Where it was.
    pub path: SyncPath,
    /// The contents of all files in it.
    pub contents: Vec<String>,
}

/// A local file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalNode {
    /// Its path, with its actual case.
    pub path: SyncPath,
    /// File or directory.
    pub kind: Kind,
    /// File content (empty for directories).
    pub content: String,
    /// Inode.
    pub inode: u64,
    /// Modification time in nanoseconds.
    pub mtime_ns: i64,
}

/// An in-memory local file system.
#[derive(Debug, Clone)]
pub struct MemFs {
    nodes: BTreeMap<String, LocalNode>,
    /// Whether names that differ only in case are the same file.
    pub case_insensitive: bool,
    next_inode: u64,
    clock: i64,
    /// Deleted by sync.
    pub trash: Vec<Trashed>,
}

impl MemFs {
    /// An empty file system.
    pub fn new(case_insensitive: bool) -> Self {
        Self {
            nodes: BTreeMap::new(),
            case_insensitive,
            next_inode: 100,
            clock: 1_700_000_000_000_000_000,
            trash: vec![],
        }
    }

    fn key(&self, p: &SyncPath) -> String {
        if self.case_insensitive {
            p.case_key()
        } else {
            p.as_str().to_owned()
        }
    }

    fn tick(&mut self) -> i64 {
        self.clock += 1_000_000_007;
        self.clock
    }

    fn inode(&mut self) -> u64 {
        self.next_inode += 1;
        self.next_inode
    }

    /// The node at `p`.
    pub fn get(&self, p: &SyncPath) -> Option<&LocalNode> {
        self.nodes.get(&self.key(p))
    }

    /// `p` with its parent spelled as it is on disk (on a case-insensitive
    /// file system, `a/x` inside `A` is `A/x`).
    fn canonical(&self, p: &SyncPath) -> SyncPath {
        match p.parent() {
            Some(parent) if !parent.is_root() => match self.get(&parent) {
                Some(n) => n.path.join(p.name()).expect("valid name"),
                None => p.clone(),
            },
            _ => p.clone(),
        }
    }

    fn parent_is_dir(&self, p: &SyncPath) -> Result<(), String> {
        let parent = p.parent().ok_or("no parent")?;
        if parent.is_root() || self.get(&parent).is_some_and(|n| n.kind == Kind::Dir) {
            Ok(())
        } else {
            Err(format!("local: parent of {p} is not a directory"))
        }
    }

    /// Write a file in place (keeps its inode), creating it if needed.
    pub fn write(&mut self, p: &SyncPath, content: &str) -> Result<(), String> {
        self.parent_is_dir(p)?;
        let p = &self.canonical(p);
        let mtime = self.tick();
        let key = self.key(p);
        if let Some(n) = self.nodes.get_mut(&key) {
            if n.kind == Kind::Dir {
                return Err(format!("local: {p} is a directory"));
            }
            n.content = content.to_owned();
            n.mtime_ns = mtime;
            return Ok(());
        }
        let inode = self.inode();
        self.nodes.insert(
            key,
            LocalNode {
                path: p.clone(),
                kind: Kind::File,
                content: content.to_owned(),
                inode,
                mtime_ns: mtime,
            },
        );
        Ok(())
    }

    /// Write a file the way editors save: a new file renamed over the old
    /// one (new inode).
    pub fn replace(&mut self, p: &SyncPath, content: &str) -> Result<(), String> {
        if self.get(p).is_some_and(|n| n.kind == Kind::Dir) {
            return Err(format!("local: {p} is a directory"));
        }
        let key = self.key(p);
        self.nodes.remove(&key);
        self.write(p, content)
    }

    /// Change only the modification time.
    pub fn touch(&mut self, p: &SyncPath) -> Result<(), String> {
        let mtime = self.tick();
        let key = self.key(p);
        let n = self.nodes.get_mut(&key).ok_or(format!("local: no {p}"))?;
        n.mtime_ns = mtime;
        Ok(())
    }

    /// Create a directory.
    pub fn mkdir(&mut self, p: &SyncPath) -> Result<(), String> {
        self.parent_is_dir(p)?;
        let p = &self.canonical(p);
        if self.get(p).is_some() {
            return Err(format!("local: {p} exists"));
        }
        let inode = self.inode();
        let mtime = self.tick();
        let key = self.key(p);
        self.nodes.insert(
            key,
            LocalNode {
                path: p.clone(),
                kind: Kind::Dir,
                content: String::new(),
                inode,
                mtime_ns: mtime,
            },
        );
        Ok(())
    }

    fn take_subtree(&mut self, p: &SyncPath) -> Result<Vec<LocalNode>, String> {
        let key = self.key(p);
        if !self.nodes.contains_key(&key) {
            return Err(format!("local: no {p}"));
        }
        Ok(subtree_keys(&self.nodes, &key)
            .into_iter()
            .filter_map(|k| self.nodes.remove(&k))
            .collect())
    }

    /// Delete a file or directory (with everything inside).
    pub fn remove(&mut self, p: &SyncPath) -> Result<(), String> {
        self.take_subtree(p).map(|_| ())
    }

    /// Move to the trash.
    pub fn trash(&mut self, p: &SyncPath) -> Result<(), String> {
        let nodes = self.take_subtree(p)?;
        let contents = nodes
            .into_iter()
            .filter(|n| n.kind == Kind::File)
            .map(|n| n.content)
            .collect();
        self.trash.push(Trashed {
            path: p.clone(),
            contents,
        });
        Ok(())
    }

    /// Rename a file or directory; the target must not exist (except as
    /// the same node, for a case-only rename).
    pub fn rename(&mut self, from: &SyncPath, to: &SyncPath) -> Result<(), String> {
        let from_node = self.get(from).ok_or(format!("local: no {from}"))?.clone();
        self.parent_is_dir(to)?;
        let from = &from_node.path.clone();
        let to = &self.canonical(to);
        if from.is_ancestor_of(to) {
            return Err(format!("local: can't move {from} into itself"));
        }
        if let Some(existing) = self.get(to)
            && existing.inode != from_node.inode
        {
            return Err(format!("local: {to} exists"));
        }
        let nodes = self.take_subtree(from)?;
        for mut n in nodes {
            n.path = n.path.rebase(from, to).expect("inside the moved subtree");
            let key = self.key(&n.path);
            self.nodes.insert(key, n);
        }
        Ok(())
    }

    /// What the scanner would report (no checksums).
    pub fn snapshot(&self) -> Vec<LocalItem> {
        self.nodes
            .values()
            .map(|n| LocalItem {
                path: n.path.clone(),
                kind: n.kind,
                size: n.content.len() as u64,
                mtime_ns: n.mtime_ns,
                device: 1,
                inode: n.inode,
                checksum: None,
            })
            .collect()
    }

    /// Every node.
    pub fn nodes(&self) -> impl Iterator<Item = &LocalNode> {
        self.nodes.values()
    }
}

/// A file or directory on the in-memory server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNode {
    /// Its path.
    pub path: SyncPath,
    /// File or directory.
    pub kind: Kind,
    /// File content.
    pub content: String,
    /// `oc:fileid`.
    pub file_id: String,
    /// ETag.
    pub etag: String,
    /// Modification time, seconds.
    pub mtime: i64,
    /// `oc:permissions`.
    pub permissions: String,
    /// Stored checksum (only when the uploader sent one).
    pub checksum: Option<String>,
}

/// An in-memory Nextcloud: file ids survive renames, ETags change with the
/// content, and a directory's ETag changes whenever anything inside it does.
#[derive(Debug, Clone)]
pub struct MemServer {
    nodes: BTreeMap<String, RemoteNode>,
    next_id: u64,
    next_etag: u64,
    clock: i64,
    /// Permissions of the sync root.
    pub root_permissions: String,
    /// ETag of the sync root.
    pub root_etag: String,
    /// Deleted (the server's trash bin).
    pub trash: Vec<Trashed>,
}

impl Default for MemServer {
    fn default() -> Self {
        Self::new()
    }
}

/// Full permissions for files and directories.
pub const FILE_PERMS: &str = "RGDNVW";
/// Full permissions for directories.
pub const DIR_PERMS: &str = "RGDNVCK";

impl MemServer {
    /// An empty server.
    pub fn new() -> Self {
        Self {
            nodes: BTreeMap::new(),
            next_id: 1000,
            next_etag: 1,
            clock: 1_700_000_000,
            root_permissions: DIR_PERMS.into(),
            root_etag: "root-0".into(),
            trash: vec![],
        }
    }

    fn etag(&mut self) -> String {
        self.next_etag += 1;
        format!("e{}", self.next_etag)
    }

    /// New ETags for `p`'s ancestors and the root.
    fn bump_parents(&mut self, p: &SyncPath) {
        let mut cur = p.parent();
        while let Some(dir) = cur {
            if dir.is_root() {
                self.root_etag = self.etag();
                break;
            }
            let etag = self.etag();
            if let Some(n) = self.nodes.get_mut(dir.as_str()) {
                n.etag = etag;
            }
            cur = dir.parent();
        }
    }

    /// The node at `p`.
    pub fn get(&self, p: &SyncPath) -> Option<&RemoteNode> {
        self.nodes.get(p.as_str())
    }

    fn parent_writable(&self, p: &SyncPath, flag: char) -> Result<(), String> {
        let parent = p.parent().ok_or("no parent")?;
        let perms = if parent.is_root() {
            &self.root_permissions
        } else {
            match self.get(&parent) {
                Some(n) if n.kind == Kind::Dir => &n.permissions,
                _ => return Err(format!("remote: parent of {p} is not a directory")),
            }
        };
        if perms.contains(flag) {
            Ok(())
        } else {
            Err(format!("remote: 403 creating {p}"))
        }
    }

    /// Store a file (as another client would, or as an upload does).
    pub fn put(
        &mut self,
        p: &SyncPath,
        content: &str,
        mtime: Option<i64>,
        checksum: Option<String>,
    ) -> Result<(), String> {
        self.clock += 1;
        let mtime = mtime.unwrap_or(self.clock);
        let etag = self.etag();
        if let Some(n) = self.nodes.get_mut(p.as_str()) {
            if n.kind == Kind::Dir {
                return Err(format!("remote: {p} is a directory"));
            }
            if !n.permissions.contains('W') {
                return Err(format!("remote: 403 writing {p}"));
            }
            n.content = content.to_owned();
            n.etag = etag;
            n.mtime = mtime;
            n.checksum = checksum;
        } else {
            self.parent_writable(p, 'C')?;
            self.next_id += 1;
            let node = RemoteNode {
                path: p.clone(),
                kind: Kind::File,
                content: content.to_owned(),
                file_id: self.next_id.to_string(),
                etag,
                mtime,
                permissions: FILE_PERMS.into(),
                checksum,
            };
            self.nodes.insert(p.as_str().to_owned(), node);
        }
        self.bump_parents(p);
        Ok(())
    }

    /// Another client writes a file (no checksum stored).
    pub fn write(&mut self, p: &SyncPath, content: &str) -> Result<(), String> {
        self.put(p, content, None, None)
    }

    /// Create a directory.
    pub fn mkdir(&mut self, p: &SyncPath) -> Result<(), String> {
        if self.get(p).is_some() {
            return Err(format!("remote: 405 {p} exists"));
        }
        self.parent_writable(p, 'K')?;
        self.next_id += 1;
        self.clock += 1;
        let node = RemoteNode {
            path: p.clone(),
            kind: Kind::Dir,
            content: String::new(),
            file_id: self.next_id.to_string(),
            etag: self.etag(),
            mtime: self.clock,
            permissions: DIR_PERMS.into(),
            checksum: None,
        };
        self.nodes.insert(p.as_str().to_owned(), node);
        self.bump_parents(p);
        Ok(())
    }

    fn take_subtree(&mut self, p: &SyncPath) -> Result<Vec<RemoteNode>, String> {
        if !self.nodes.contains_key(p.as_str()) {
            return Err(format!("remote: 404 {p}"));
        }
        Ok(subtree_keys(&self.nodes, p.as_str())
            .into_iter()
            .filter_map(|k| self.nodes.remove(&k))
            .collect())
    }

    /// Delete (to the trash bin).
    pub fn remove(&mut self, p: &SyncPath) -> Result<(), String> {
        let nodes = self.take_subtree(p)?;
        let contents = nodes
            .into_iter()
            .filter(|n| n.kind == Kind::File)
            .map(|n| n.content)
            .collect();
        self.trash.push(Trashed {
            path: p.clone(),
            contents,
        });
        self.bump_parents(p);
        Ok(())
    }

    /// Move or rename; the target must not exist.
    pub fn rename(&mut self, from: &SyncPath, to: &SyncPath) -> Result<(), String> {
        if self.get(to).is_some() {
            return Err(format!("remote: 412 {to} exists"));
        }
        if from.is_ancestor_of(to) {
            return Err(format!("remote: can't move {from} into itself"));
        }
        let kind = self.get(from).ok_or(format!("remote: 404 {from}"))?.kind;
        self.parent_writable(to, if kind == Kind::Dir { 'K' } else { 'C' })?;
        let nodes = self.take_subtree(from)?;
        for mut n in nodes {
            n.path = n.path.rebase(from, to).expect("inside the moved subtree");
            self.nodes.insert(n.path.as_str().to_owned(), n);
        }
        self.bump_parents(from);
        self.bump_parents(to);
        Ok(())
    }

    /// Set an item's ETag (as Nextcloud sometimes leaves a file's ETag
    /// after a quick rewrite).
    pub fn set_etag(&mut self, p: &SyncPath, etag: &str) {
        if let Some(n) = self.nodes.get_mut(p.as_str()) {
            n.etag = etag.to_owned();
        }
    }

    /// Set an item's permissions.
    pub fn set_permissions(&mut self, p: &SyncPath, perms: &str) {
        if let Some(n) = self.nodes.get_mut(p.as_str()) {
            n.permissions = perms.to_owned();
        }
    }

    /// The full listing.
    pub fn snapshot(&self) -> Vec<RemoteItem> {
        self.nodes
            .values()
            .map(|n| RemoteItem {
                path: n.path.clone(),
                kind: n.kind,
                file_id: n.file_id.clone(),
                etag: n.etag.clone(),
                mtime: n.mtime,
                size: n.content.len() as u64,
                permissions: n.permissions.clone(),
                checksum: n.checksum.clone(),
            })
            .collect()
    }

    /// Every node.
    pub fn nodes(&self) -> impl Iterator<Item = &RemoteNode> {
        self.nodes.values()
    }

    /// Everything inside `dir`, at any depth, without walking the rest of
    /// the tree (a folder's contents are one range of the sorted paths).
    pub fn descendants<'a>(
        &'a self,
        dir: &SyncPath,
    ) -> impl Iterator<Item = (&'a str, &'a RemoteNode)> + 'a {
        // Its path relative to `dir`, and the node.
        let prefix = if dir.is_root() {
            String::new()
        } else {
            format!("{}/", dir.as_str())
        };
        let len = prefix.len();
        self.nodes
            .range(prefix.clone()..)
            .take_while(move |(k, _)| k.starts_with(&prefix))
            .filter(|(k, _)| !k.is_empty())
            .map(move |(k, n)| (&k[len..], n))
    }

    /// The items directly in `dir`.
    pub fn children<'a>(&'a self, dir: &SyncPath) -> impl Iterator<Item = &'a RemoteNode> + 'a {
        self.descendants(dir)
            .filter(|(rest, _)| !rest.contains('/'))
            .map(|(_, n)| n)
    }
}

/// The journal, in memory, with the same rules as the SQLite one.
#[derive(Debug, Clone, Default)]
pub struct MemJournal {
    items: BTreeMap<SyncPath, Item>,
}

impl MemJournal {
    /// All items, sorted.
    pub fn items(&self) -> Vec<Item> {
        self.items.values().cloned().collect()
    }

    /// The item at `p`.
    pub fn get(&self, p: &SyncPath) -> Option<&Item> {
        self.items.get(p)
    }

    fn check_parent(&self, p: &SyncPath) -> Result<(), String> {
        let parent = p.parent().unwrap_or_default();
        if parent.is_root() || self.items.get(&parent).is_some_and(|i| i.kind == Kind::Dir) {
            Ok(())
        } else {
            Err(format!("journal: parent of {p} missing"))
        }
    }

    /// Insert or replace.
    pub fn put(&mut self, item: Item) -> Result<(), String> {
        self.check_parent(&item.path)?;
        self.items.insert(item.path.clone(), item);
        Ok(())
    }

    /// Remove a subtree.
    pub fn remove_tree(&mut self, p: &SyncPath) -> Result<(), String> {
        let keys: Vec<SyncPath> = self
            .items
            .keys()
            .filter(|k| *k == p || p.is_ancestor_of(k))
            .cloned()
            .collect();
        if keys.is_empty() {
            return Err(format!("journal: nothing at {p}"));
        }
        for k in keys {
            self.items.remove(&k);
        }
        Ok(())
    }

    /// Move a subtree; the destination must not exist.
    pub fn move_tree(&mut self, from: &SyncPath, to: &SyncPath) -> Result<(), String> {
        if !self.items.contains_key(from) {
            return Err(format!("journal: nothing at {from}"));
        }
        if self.items.contains_key(to) {
            return Err(format!("journal: {to} exists"));
        }
        self.check_parent(to)?;
        let keys: Vec<SyncPath> = self
            .items
            .keys()
            .filter(|k| *k == from || from.is_ancestor_of(k))
            .cloned()
            .collect();
        for k in keys {
            if let Some(mut item) = self.items.remove(&k) {
                item.path = k.rebase(from, to).expect("inside");
                self.items.insert(item.path.clone(), item);
            }
        }
        Ok(())
    }
}

/// One failed op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// Index in the plan.
    pub op: usize,
    /// Why.
    pub message: String,
}

/// A sync folder in memory: local side, server, journal.
#[derive(Debug, Clone)]
pub struct World {
    /// The local file system.
    pub local: MemFs,
    /// The server.
    pub remote: MemServer,
    /// The journal.
    pub journal: MemJournal,
    /// Ignore rules.
    pub ignore: IgnoreRules,
    /// Selective sync exclusions.
    pub excluded: Vec<SyncPath>,
    /// Paths reported as unknown on the local side.
    pub local_unknown: Vec<SyncPath>,
    /// Paths reported as unknown on the remote side.
    pub remote_unknown: Vec<SyncPath>,
    /// Local directories holding unsyncable names.
    pub local_kept: Vec<SyncPath>,
    /// Refuse names Windows can't store.
    pub windows_names: bool,
    /// Plan like discovery lists: a server folder whose ETag and file id
    /// match the journal isn't listed, and [`reconcile::trim`] fills in its
    /// contents from the journal.
    pub skip_unchanged: bool,
}

impl World {
    /// An empty world; `case_insensitive` sets the local file system's
    /// case handling.
    pub fn new(case_insensitive: bool) -> Self {
        Self {
            local: MemFs::new(case_insensitive),
            remote: MemServer::new(),
            journal: MemJournal::default(),
            ignore: IgnoreRules::with_case("", case_insensitive).expect("built-in rules"),
            excluded: vec![],
            local_unknown: vec![],
            remote_unknown: vec![],
            local_kept: vec![],
            windows_names: false,
            skip_unchanged: false,
        }
    }

    /// Plan like the engine will: leave out settled folders
    /// ([`reconcile::trim`]), reconcile, hash the candidates, reconcile
    /// again with their checksums.
    pub fn plan(&self) -> Plan {
        self.plan_with(true)
    }

    /// [`plan`](Self::plan), with or without leaving out settled folders.
    /// The plans must be the same.
    pub fn plan_with(&self, trim: bool) -> Plan {
        let scope = SyncPath::root();
        let mut sides = Sides {
            base: self.journal.items(),
            local: self.local.snapshot(),
            remote: self.remote.snapshot(),
        };
        let journal_total = sides.base.len();
        let mut unchanged: Vec<SyncPath> = vec![];
        if trim && self.skip_unchanged {
            // Like the engine, list folders that may be deleted here in
            // full, and the folders on the way to them.
            let gone_here: Vec<SyncPath> = sides
                .base
                .iter()
                .filter(|b| b.kind == Kind::Dir && b.local.is_some() && b.remote.is_some())
                .filter(|b| self.local.get(&b.path).is_none_or(|l| l.kind != Kind::Dir))
                .map(|b| b.path.clone())
                .collect();
            sides.remote.sort_by(|a, b| a.path.cmp(&b.path));
            sides.remote.retain(|r| {
                if unchanged.iter().any(|u| u.is_ancestor_of(&r.path)) {
                    return false;
                }
                let forced = gone_here
                    .iter()
                    .any(|g| *g == r.path || r.path.is_ancestor_of(g) || g.is_ancestor_of(&r.path));
                let same = !forced
                    && r.kind == Kind::Dir
                    && self.journal.get(&r.path).is_some_and(|b| {
                        b.kind == Kind::Dir
                            && b.remote.as_ref().is_some_and(|br| {
                                !br.etag.is_empty() && br.etag == r.etag && br.file_id == r.file_id
                            })
                    });
                if same {
                    unchanged.push(r.path.clone());
                }
                true
            });
        }
        if trim {
            let frozen: Vec<SyncPath> = self
                .local_unknown
                .iter()
                .chain(&self.remote_unknown)
                .chain(&self.local_kept)
                .cloned()
                .collect();
            let known = Known {
                local_scanned: &[SyncPath::root()],
                remote_unchanged: &unchanged,
                frozen: &frozen,
            };
            sides = reconcile::trim(sides, &known);
        }
        let Sides {
            base,
            mut local,
            remote,
        } = sides;
        let mut opts = Options::new(&self.ignore);
        opts.excluded = &self.excluded;
        opts.case_insensitive = self.local.case_insensitive;
        opts.windows_names = self.windows_names;
        let input = |local: &[LocalItem]| -> Plan {
            let input = Input {
                scope: &scope,
                base: &base,
                local,
                local_unknown: &self.local_unknown,
                local_ignored: &[],
                remote: &remote,
                remote_unknown: &self.remote_unknown,
                local_kept: &self.local_kept,
                remote_scope_permissions: &self.remote.root_permissions,
                journal_total,
            };
            reconcile::reconcile(&input, &opts)
        };
        let candidates = {
            let input = Input {
                scope: &scope,
                base: &base,
                local: &local,
                local_unknown: &self.local_unknown,
                local_ignored: &[],
                remote: &remote,
                remote_unknown: &self.remote_unknown,
                local_kept: &self.local_kept,
                remote_scope_permissions: &self.remote.root_permissions,
                journal_total,
            };
            reconcile::hash_candidates(&input, &opts)
        };
        let wanted: BTreeSet<&SyncPath> = candidates.iter().collect();
        for item in &mut local {
            if wanted.contains(&item.path)
                && let Some(n) = self.local.get(&item.path)
            {
                item.checksum = Some(checksum(&n.content));
            }
        }
        input(&local)
    }

    /// Plan and apply. Returns the plan and the ops that failed.
    pub fn sync(&mut self) -> (Plan, Vec<Failure>) {
        let plan = self.plan();
        let failures = self.apply(&plan);
        (plan, failures)
    }

    /// Sync until a plan has no ops (at most `max_runs` times). Returns the
    /// last plan, or an error describing failed ops or no quiescence.
    pub fn sync_until_quiet(&mut self, max_runs: usize) -> Result<Plan, String> {
        for _ in 0..max_runs {
            let (plan, failures) = self.sync();
            if !failures.is_empty() {
                return Err(format!("ops failed: {failures:#?}\nplan: {:#?}", plan.ops));
            }
            if plan.ops.is_empty() {
                return Ok(plan);
            }
        }
        Err(format!(
            "no quiescence after {max_runs} runs; last plan: {:#?}",
            self.plan().ops
        ))
    }

    /// Apply a plan the way the executor will, op by op in order. An op
    /// whose dependencies failed is skipped (and counts as failed).
    pub fn apply(&mut self, plan: &Plan) -> Vec<Failure> {
        let mut failed: BTreeSet<usize> = BTreeSet::new();
        let mut failures = vec![];
        for (i, planned) in plan.ops.iter().enumerate() {
            if let Some(d) = planned.deps.iter().find(|d| failed.contains(d)) {
                failed.insert(i);
                failures.push(Failure {
                    op: i,
                    message: format!("dependency {d} failed"),
                });
                continue;
            }
            if let Some(&d) = planned.deps.iter().find(|&&d| d >= i) {
                failed.insert(i);
                failures.push(Failure {
                    op: i,
                    message: format!("depends on later op {d}"),
                });
                continue;
            }
            if let Err(message) = self.apply_op(&planned.op) {
                failed.insert(i);
                failures.push(Failure { op: i, message });
            }
        }
        failures
    }

    fn local_state(&self, p: &SyncPath) -> Result<engine::reconcile::LocalState, String> {
        let n = self.local.get(p).ok_or(format!("local: no {p}"))?;
        Ok(engine::reconcile::LocalState {
            device: 1,
            inode: n.inode,
            mtime_ns: n.mtime_ns,
            size: n.content.len() as u64,
        })
    }

    fn remote_state(&self, p: &SyncPath) -> Result<engine::reconcile::RemoteState, String> {
        let n = self.remote.get(p).ok_or(format!("remote: no {p}"))?;
        Ok(engine::reconcile::RemoteState {
            file_id: n.file_id.clone(),
            etag: n.etag.clone(),
            mtime: n.mtime,
            size: n.content.len() as u64,
            permissions: n.permissions.clone(),
        })
    }

    #[allow(clippy::too_many_lines)]
    fn apply_op(&mut self, op: &Op) -> Result<(), String> {
        match op {
            Op::MkdirLocal { path, .. } => {
                let r = self.remote.get(path).ok_or(format!("remote: no {path}"))?;
                if r.kind != Kind::Dir {
                    return Err(format!("remote: {path} is not a directory"));
                }
                self.local.mkdir(path)?;
                self.journal.put(Item {
                    path: path.clone(),
                    kind: Kind::Dir,
                    local: Some(self.local_state(path)?),
                    remote: Some(engine::reconcile::RemoteState {
                        etag: String::new(),
                        ..self.remote_state(path)?
                    }),
                    checksum: None,
                })
            }
            Op::MkdirRemote { path } => {
                let l = self.local.get(path).ok_or(format!("local: no {path}"))?;
                if l.kind != Kind::Dir {
                    return Err(format!("local: {path} is not a directory"));
                }
                self.remote.mkdir(path)?;
                self.journal.put(Item {
                    path: path.clone(),
                    kind: Kind::Dir,
                    local: Some(self.local_state(path)?),
                    remote: Some(engine::reconcile::RemoteState {
                        etag: String::new(),
                        ..self.remote_state(path)?
                    }),
                    checksum: None,
                })
            }
            Op::Upload {
                path,
                local,
                if_match,
            } => {
                let l = self
                    .local
                    .get(path)
                    .ok_or(format!("local: no {path}"))?
                    .clone();
                if l.kind != Kind::File
                    || l.content.len() as u64 != local.size
                    || l.mtime_ns != local.mtime_ns
                {
                    return Err(format!("local: {path} changed since the scan"));
                }
                match (if_match, self.remote.get(path)) {
                    (None, Some(_)) => return Err(format!("remote: 412 {path} exists")),
                    (Some(e), Some(r)) if &r.etag != e => {
                        return Err(format!("remote: 412 {path} etag {} != {e}", r.etag));
                    }
                    (Some(_), None) => return Err(format!("remote: 412 {path} gone")),
                    _ => {}
                }
                let sum = checksum(&l.content);
                self.remote.put(
                    path,
                    &l.content,
                    Some(l.mtime_ns.div_euclid(1_000_000_000)),
                    Some(sum.clone()),
                )?;
                self.journal.put(Item {
                    path: path.clone(),
                    kind: Kind::File,
                    local: Some(self.local_state(path)?),
                    remote: Some(self.remote_state(path)?),
                    checksum: Some(sum),
                })
            }
            Op::Download {
                path,
                remote,
                replace,
            } => {
                let r = self
                    .remote
                    .get(path)
                    .ok_or(format!("remote: 404 {path}"))?
                    .clone();
                if r.etag != remote.etag || r.kind != Kind::File {
                    return Err(format!("remote: {path} changed since the listing"));
                }
                match (replace, self.local.get(path)) {
                    (None, Some(_)) => return Err(format!("local: {path} exists")),
                    (Some(g), Some(l))
                        if l.kind != Kind::File
                            || l.content.len() as u64 != g.size
                            || l.mtime_ns != g.mtime_ns =>
                    {
                        return Err(format!("local: {path} changed since the scan"));
                    }
                    (Some(_), None) => return Err(format!("local: {path} gone")),
                    _ => {}
                }
                // Atomic: a new file renamed over the old one.
                self.local.replace(path, &r.content)?;
                let key = self.local.key(path);
                if let Some(n) = self.local.nodes.get_mut(&key) {
                    n.mtime_ns = r.mtime * 1_000_000_000;
                }
                self.journal.put(Item {
                    path: path.clone(),
                    kind: Kind::File,
                    local: Some(self.local_state(path)?),
                    remote: Some(self.remote_state(path)?),
                    checksum: Some(checksum(&r.content)),
                })
            }
            Op::MoveLocal { from, to, journal } => {
                self.local.rename(from, to)?;
                if let Some((f, t)) = journal {
                    self.journal.move_tree(f, t)?;
                }
                Ok(())
            }
            Op::MoveRemote { from, to, journal } => {
                self.remote.rename(from, to)?;
                if let Some((f, t)) = journal {
                    self.journal.move_tree(f, t)?;
                }
                Ok(())
            }
            Op::DeleteLocal {
                path,
                kind,
                guard,
                journal,
            } => {
                let l = self.local.get(path).ok_or(format!("local: no {path}"))?;
                if l.kind != *kind {
                    return Err(format!("local: {path} changed kind"));
                }
                if let Some(g) = guard
                    && (l.content.len() as u64 != g.size || l.mtime_ns != g.mtime_ns)
                {
                    return Err(format!("local: {path} changed since the scan"));
                }
                self.local.trash(path)?;
                self.journal.remove_tree(journal)
            }
            Op::DeleteRemote {
                path,
                kind,
                if_match,
                journal,
            } => {
                let r = self.remote.get(path).ok_or(format!("remote: 404 {path}"))?;
                if r.kind != *kind || if_match.as_ref().is_some_and(|e| *e != r.etag) {
                    return Err(format!("remote: 412 {path}"));
                }
                if if_match.is_none() {
                    // Like the executor: list it again, and refuse if it
                    // holds anything the journal doesn't know.
                    let known: BTreeSet<SyncPath> = self
                        .journal
                        .items()
                        .into_iter()
                        .filter(|i| i.path == *journal || journal.is_ancestor_of(&i.path))
                        .filter_map(|i| i.path.rebase(journal, path))
                        .collect();
                    let unknown = self
                        .remote
                        .nodes()
                        .any(|n| path.is_ancestor_of(&n.path) && !known.contains(&n.path));
                    if unknown {
                        return Err(format!("remote: {path} has new contents"));
                    }
                }
                if !r.permissions.contains('D') {
                    return Err(format!("remote: 403 deleting {path}"));
                }
                self.remote.remove(path)?;
                self.journal.remove_tree(journal)
            }
            Op::Record { item } => {
                // The record must describe what's really there.
                if let Some(l) = &item.local
                    && self.local_state(&item.path)?.inode != l.inode
                {
                    return Err(format!("record: local {} is a different file", item.path));
                }
                if let Some(r) = &item.remote
                    && self.remote_state(&item.path)?.file_id != r.file_id
                {
                    return Err(format!("record: remote {} is a different file", item.path));
                }
                self.journal.put(item.clone())
            }
            Op::JournalMove { from, to } => self.journal.move_tree(from, to),
            Op::Forget { path } => self.journal.remove_tree(path),
        }
    }

    /// Whether sync sees `p`: not ignored (itself or a parent), not
    /// excluded.
    pub fn visible(&self, p: &SyncPath, is_dir: bool) -> bool {
        if self.excluded.iter().any(|e| e == p || e.is_ancestor_of(p)) {
            return false;
        }
        let mut cur = Some(p.clone());
        while let Some(c) = cur {
            if c.is_root() {
                break;
            }
            let parent = c.parent().unwrap_or_default();
            let dir = if c == *p { is_dir } else { true };
            if self.ignore.check(&parent, c.name(), dir) != engine::ignore::Verdict::Keep {
                return false;
            }
            cur = Some(parent);
        }
        true
    }

    /// Both sides hold the same files and directories, apart from `skip`
    /// subtrees and what sync doesn't see: `Ok`, or the differences.
    pub fn compare(&self, skip: &[SyncPath]) -> Result<(), String> {
        let skipped = |p: &SyncPath| skip.iter().any(|s| s == p || s.is_ancestor_of(p));
        let ignored = |p: &SyncPath, is_dir: bool| !self.visible(p, is_dir);
        let key = |p: &SyncPath| {
            if self.local.case_insensitive {
                p.case_key()
            } else {
                p.as_str().to_owned()
            }
        };
        let local: BTreeMap<String, (Kind, &str)> = self
            .local
            .nodes()
            .filter(|n| !skipped(&n.path) && !ignored(&n.path, n.kind == Kind::Dir))
            .map(|n| (key(&n.path), (n.kind, n.content.as_str())))
            .collect();
        let remote: BTreeMap<String, (Kind, &str)> = self
            .remote
            .nodes()
            .filter(|n| !skipped(&n.path) && !ignored(&n.path, n.kind == Kind::Dir))
            .map(|n| (key(&n.path), (n.kind, n.content.as_str())))
            .collect();
        if local == remote {
            return Ok(());
        }
        let mut diff = String::new();
        for (k, v) in &local {
            if remote.get(k) != Some(v) {
                diff.push_str(&format!("local  {k}: {v:?} / remote {:?}\n", remote.get(k)));
            }
        }
        for (k, v) in &remote {
            if !local.contains_key(k) {
                diff.push_str(&format!("remote {k}: {v:?} missing locally\n"));
            }
        }
        Err(diff)
    }

    /// Every file content anywhere: local, server, and both trashes.
    pub fn all_contents(&self) -> HashMap<String, usize> {
        let mut out: HashMap<String, usize> = HashMap::new();
        let local = self
            .local
            .nodes()
            .filter(|n| n.kind == Kind::File)
            .map(|n| n.content.clone());
        let remote = self
            .remote
            .nodes()
            .filter(|n| n.kind == Kind::File)
            .map(|n| n.content.clone());
        let trash = self
            .local
            .trash
            .iter()
            .chain(&self.remote.trash)
            .flat_map(|t| t.contents.iter().cloned());
        for c in local.chain(remote).chain(trash) {
            *out.entry(c).or_default() += 1;
        }
        out
    }
}
