//! Conflicts in "ask" mode (docs/PLAN.md §7): recording them, staging the
//! server's version so the user can look at it, and resolving them.
//!
//! A conflicted item is paused: the reconciler leaves it alone on both
//! sides and the rest of the folder keeps syncing. Every run records the
//! conflicts of its plan in the journal (`conflicts` table), and forgets
//! the ones that went away (resolved, or fixed by hand).
//!
//! **Resolving** changes no file on the server. It edits the base (and at
//! most moves the local item to the trash or renames it), so that the next
//! ordinary sync run sees a one-sided change and does what the user chose,
//! with all the executor's guards. A base row may lack one side's state:
//! that side doesn't have the item yet, so the run creates it there.
//!
//! | Conflict | Keep mine | Keep the server's | Keep both |
//! |---|---|---|---|
//! | both edited, both created | upload mine over theirs (`If-Match`) | mine to the trash, download | mine renamed to a conflict copy and uploaded, theirs downloaded |
//! | edited here, deleted on the server | upload mine again (and its folders) | mine to the trash | mine renamed and uploaded |
//! | deleted here, changed on the server | delete it on the server (trash bin) | download it again (and its folders) | — |
//! | file and folder | mine replaces a server file | mine to the trash, download | as above |
//! | renamed differently | the server gets my name | I get the server's name | — |
//! | two items want one name | — | — | mine renamed |

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use journal::{ConflictRecord, ConflictSide, Item, Journal, LocalState, Op as JOp};
use sync_path::SyncPath;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::reconcile::{Conflict, ConflictKind, Kind, LocalItem, Plan, RemoteItem, Side};
use crate::remote::Remote;
use crate::sync::{Folder, SyncError, SyncOptions, sync_once};

/// Server versions larger than this aren't staged (1 GiB).
pub const STAGE_MAX: u64 = 1 << 30;

/// A short name for a conflict kind, as stored and shown.
pub fn kind_name(kind: &ConflictKind) -> &'static str {
    match kind {
        ConflictKind::BothModified => "both-modified",
        ConflictKind::BothCreated => "both-created",
        ConflictKind::DeletedChanged {
            deleted_on: Side::Local,
        } => "deleted-here",
        ConflictKind::DeletedChanged {
            deleted_on: Side::Remote,
        } => "deleted-on-server",
        ConflictKind::TypeChanged => "type-changed",
        ConflictKind::BothMoved { .. } => "both-moved",
        ConflictKind::NameClash => "name-clash",
        ConflictKind::MoveCycle => "move-cycle",
    }
}

/// What the user can say about a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// This computer's version wins.
    KeepLocal,
    /// The server's version wins.
    KeepServer,
    /// Keep both: this computer's version is renamed to a conflict copy.
    KeepBoth,
}

impl Resolution {
    fn describe(self) -> &'static str {
        match self {
            Self::KeepLocal => "keeping yours",
            Self::KeepServer => "keeping the server's",
            Self::KeepBoth => "keeping both",
        }
    }
}

/// Errors from resolving.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// There's no conflict there (any more).
    #[error("no conflict at {0} (maybe it's resolved already: sync to see)")]
    NoConflict(SyncPath),
    /// That choice doesn't apply to this conflict.
    #[error("{choice} isn't possible for {path} ({kind}): {why}")]
    NotPossible {
        /// The conflict.
        path: SyncPath,
        /// Its kind.
        kind: &'static str,
        /// The choice.
        choice: &'static str,
        /// Why not.
        why: &'static str,
    },
    /// The local item changed since the conflict was found.
    #[error("{0} changed in the meantime; nothing was changed. Try again")]
    Changed(SyncPath),
    /// Looking at the current state failed.
    #[error(transparent)]
    Sync(Box<SyncError>),
    /// The journal failed.
    #[error("the journal")]
    Journal(#[from] journal::Error),
    /// The server failed.
    #[error(transparent)]
    Remote(#[from] nc_api::Error),
    /// A local file operation failed.
    #[error("{0}")]
    Local(String),
}

impl From<SyncError> for ResolveError {
    fn from(e: SyncError) -> Self {
        Self::Sync(Box::new(e))
    }
}

/// What a resolution did; the next sync run does the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The conflict.
    pub path: SyncPath,
    /// Where this computer's version went, if it was renamed.
    pub copy: Option<SyncPath>,
    /// Whether this computer's version went to the trash.
    pub trashed: bool,
}

fn side_of_local(l: &LocalItem) -> ConflictSide {
    ConflictSide {
        path: l.path.clone(),
        kind: l.kind,
        size: l.size,
        mtime: l.mtime_ns.div_euclid(1_000_000_000),
        etag: None,
    }
}

fn side_of_remote(r: &RemoteItem) -> ConflictSide {
    ConflictSide {
        path: r.path.clone(),
        kind: r.kind,
        size: r.size,
        mtime: r.mtime,
        etag: Some(r.etag.clone()),
    }
}

/// Bring the journal's conflicts in line with `plan`: new ones recorded,
/// changed ones updated (keeping when they were first found and what is
/// staged), gone ones forgotten with their staged copies. Returns the
/// conflicts whose server version should be staged.
pub(crate) async fn record(
    journal: &Journal,
    plan: &Plan,
    now: i64,
) -> Result<Vec<ConflictRecord>, journal::Error> {
    let old: HashMap<SyncPath, ConflictRecord> = journal
        .conflicts()?
        .into_iter()
        .map(|c| (c.path.clone(), c))
        .collect();
    let mut ops = Vec::new();
    let mut current = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for c in &plan.conflicts {
        if !seen.insert(c.path.clone()) {
            continue;
        }
        let prev = old.get(&c.path);
        let remote = c.remote.as_ref().map(side_of_remote);
        // (The size too: Nextcloud can keep an ETag across a quick rewrite.)
        let keep_stage = prev.is_some_and(|p| {
            p.staged_etag.is_some()
                && p.staged_etag == remote.as_ref().and_then(|r| r.etag.clone())
                && p.remote.as_ref().map(|r| r.size) == remote.as_ref().map(|r| r.size)
        });
        let rec = ConflictRecord {
            path: c.path.clone(),
            kind: kind_name(&c.kind).to_owned(),
            local: c.local.as_ref().map(side_of_local),
            remote,
            found_at: prev.map_or(now, |p| p.found_at),
            staged: prev.and_then(|p| p.staged.clone()).filter(|_| keep_stage),
            staged_etag: prev
                .and_then(|p| p.staged_etag.clone())
                .filter(|_| keep_stage),
        };
        if let Some(p) = prev
            && !keep_stage
            && let Some(staged) = &p.staged
        {
            remove_staged(staged);
        }
        if prev != Some(&rec) {
            ops.push(JOp::PutConflict(rec.clone()));
        }
        current.push(rec);
    }
    for (path, rec) in &old {
        if !seen.contains(path) {
            if let Some(staged) = &rec.staged {
                remove_staged(staged);
            }
            ops.push(JOp::RemoveConflict(path.clone()));
        }
    }
    if !ops.is_empty() {
        journal.write(ops).await?;
    }
    Ok(current)
}

/// A staged copy lives alone in its own folder; remove both. Only a path
/// shaped as [`stage`] makes them is touched: a file directly inside a
/// folder named by [`stage_id`].
fn remove_staged(staged: &Path) {
    let ours = staged.file_name().is_some()
        && staged
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(is_stage_id)
        && !staged
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
    if !ours {
        tracing::warn!(path = %staged.display(), "not removing a staged copy outside the staging area");
        return;
    }
    let _ = std::fs::remove_file(staged);
    if let Some(dir) = staged.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Whether `name` is one [`stage_id`] makes.
fn is_stage_id(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Where the server's version of a file named `name` is staged in
/// `folder`: directly inside it, under its [local name](sync_path::local_name).
/// `None` if that would be anywhere else. A server name holds what this
/// OS may not take as one name (on Windows `..\..\x` or `C:\x`), and the
/// staged copy is written, and later deleted, at this path.
fn staged_target(folder: &Path, name: &str) -> Option<PathBuf> {
    let name = sync_path::local_name(name);
    let mut parts = Path::new(&*name).components();
    match (parts.next(), parts.next()) {
        (Some(std::path::Component::Normal(n)), None) if n == std::ffi::OsStr::new(&*name) => {}
        _ => return None,
    }
    let target = folder.join(&*name);
    (target.parent() == Some(folder)).then_some(target)
}

/// The folder in the staging area for the conflict at `path`.
fn stage_id(path: &SyncPath) -> String {
    use sha1::{Digest, Sha1};
    hex::encode(&Sha1::digest(path.as_str().as_bytes())[..8])
}

/// Download the server version of each conflict that has a server file
/// not staged yet into `dir/<id>/<name>`, and record it. Failures are
/// logged and tried again next run.
///
/// `conflicts` are all the current ones: the folders of others are left
/// from a run that stopped before recording or forgetting what it staged
/// (the app was quit or killed), and are deleted.
pub(crate) async fn stage<R: Remote>(
    journal: &Journal,
    remote: &R,
    dir: &Path,
    conflicts: Vec<ConflictRecord>,
    cancel: &CancellationToken,
) {
    let current: std::collections::HashSet<String> =
        conflicts.iter().map(|c| stage_id(&c.path)).collect();
    remove_stale_stages(dir, &current);
    for mut c in conflicts {
        if cancel.is_cancelled() {
            return;
        }
        let Some(r) = c.remote.clone() else { continue };
        if r.kind != Kind::File || r.size > STAGE_MAX || c.staged.is_some() {
            continue;
        }
        let folder = dir.join(stage_id(&c.path));
        let Some(target) = staged_target(&folder, r.path.name()) else {
            tracing::warn!(path = %r.path, "server version not staged: its name can't be a file name here");
            continue;
        };
        // Whatever an earlier, interrupted attempt left (it wasn't recorded).
        let _ = std::fs::remove_dir_all(&folder);
        match download(remote, &r.path, &folder, &target, cancel).await {
            Ok(()) => {
                c.staged = Some(target);
                c.staged_etag = r.etag.clone();
                if let Err(e) = journal.write(vec![JOp::PutConflict(c)]).await {
                    tracing::warn!("recording a staged conflict copy: {e}");
                }
            }
            Err(e) => tracing::info!(path = %r.path, "server version not staged: {e}"),
        }
    }
}

/// Delete the folders in the staging area `dir` that belong to none of
/// the `current` conflicts.
fn remove_stale_stages(dir: &Path, current: &std::collections::HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Only folders named as `stage_id` names them.
        let ours = is_stage_id(&name);
        if ours && !current.contains(&name) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

async fn download<R: Remote>(
    remote: &R,
    path: &SyncPath,
    folder: &Path,
    target: &Path,
    cancel: &CancellationToken,
) -> Result<(), String> {
    tokio::fs::create_dir_all(folder)
        .await
        .map_err(|e| format!("{}: {e}", folder.display()))?;
    let temp = folder.join(".~bsync-staging.part");
    let mut file = tokio::fs::File::create(&temp)
        .await
        .map_err(|e| format!("{}: {e}", temp.display()))?;
    let got = tokio::select! {
        r = remote.get(path, &mut file, &|_| {}) => r.map_err(|e| e.to_string()),
        () = cancel.cancelled() => Err("cancelled".to_owned()),
    };
    let done = async {
        got?;
        file.flush().await.map_err(|e| e.to_string())?;
        drop(file);
        tokio::fs::rename(&temp, target)
            .await
            .map_err(|e| format!("{}: {e}", target.display()))
    }
    .await;
    if done.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    done
}

/// Resolve the conflict at `path` (the path it is listed by, or where it
/// is on either side) with `choice`. Looks at the current state first (a
/// dry run), so the choice applies to what is there now. The next sync run
/// carries it out.
pub async fn resolve<R: Remote>(
    folder: &Folder<'_>,
    remote: &R,
    opts: &SyncOptions,
    path: &SyncPath,
    choice: Resolution,
) -> Result<Resolved, ResolveError> {
    let look = SyncOptions {
        dry_run: true,
        ..opts.clone()
    };
    let report = sync_once(folder, remote, &look, &CancellationToken::new(), None).await?;
    let at = |c: &&Conflict| {
        &c.path == path
            || c.local.as_ref().is_some_and(|l| &l.path == path)
            || c.remote.as_ref().is_some_and(|r| &r.path == path)
    };
    // Two items that want one name are two conflicts at that path; the one
    // with a local item is the one a choice can act on.
    let conflict = report
        .plan
        .conflicts
        .iter()
        .filter(at)
        .min_by_key(|c| {
            (
                c.kind == ConflictKind::NameClash && c.local.is_none(),
                &c.path != path,
            )
        })
        .ok_or_else(|| ResolveError::NoConflict(path.clone()))?
        .clone();
    Resolver {
        folder,
        remote,
        opts,
        c: &conflict,
        choice,
    }
    .run()
    .await
}

struct Resolver<'a, R> {
    folder: &'a Folder<'a>,
    remote: &'a R,
    opts: &'a SyncOptions,
    c: &'a Conflict,
    choice: Resolution,
}

/// A local state that matches nothing on disk: the item was synced here
/// once and is gone now.
const GONE: LocalState = LocalState {
    device: 0,
    inode: 0,
    mtime_ns: 0,
    size: 0,
};

impl<R: Remote> Resolver<'_, R> {
    fn journal(&self) -> &Journal {
        self.folder.journal
    }

    fn refuse(&self, why: &'static str) -> ResolveError {
        ResolveError::NotPossible {
            path: self.c.path.clone(),
            kind: kind_name(&self.c.kind),
            choice: self.choice.describe(),
            why,
        }
    }

    /// The base path (for journal edits).
    fn base_path(&self) -> &SyncPath {
        self.c.base.as_ref().map_or(&self.c.path, |b| &b.path)
    }

    async fn run(self) -> Result<Resolved, ResolveError> {
        use Resolution::{KeepBoth, KeepLocal, KeepServer};
        let c = self.c;
        let mut done = Resolved {
            path: c.path.clone(),
            copy: None,
            trashed: false,
        };
        match (&c.kind, self.choice) {
            (ConflictKind::BothMoved { local, remote }, KeepLocal) => {
                // The base goes where the server has it, so the local name
                // reads as the only move.
                self.move_base(remote).await?;
                let _ = local;
            }
            (ConflictKind::BothMoved { local, .. }, KeepServer) => {
                self.move_base(local).await?;
            }
            (ConflictKind::BothMoved { .. }, KeepBoth) => {
                return Err(self.refuse("it's one item; choose which name it keeps"));
            }
            (ConflictKind::NameClash, KeepBoth) => {
                let Some(l) = &c.local else {
                    return Err(
                        self.refuse("this one is only on the server; resolve the other item")
                    );
                };
                done.copy = Some(self.rename_local(l).await?);
            }
            (ConflictKind::NameClash | ConflictKind::MoveCycle, _) => {
                return Err(self.refuse("rename or move one of the items by hand"));
            }
            (_, choice) => match (&c.local, &c.remote) {
                (Some(l), Some(r)) => self.both_present(l, r, choice, &mut done).await?,
                (Some(l), None) => self.only_local(l, choice, &mut done).await?,
                (None, Some(r)) => self.only_remote(r, choice).await?,
                (None, None) => return Err(ResolveError::NoConflict(c.path.clone())),
            },
        }
        Ok(done)
    }

    /// Edited, created or retyped on both sides.
    async fn both_present(
        &self,
        l: &LocalItem,
        r: &RemoteItem,
        choice: Resolution,
        done: &mut Resolved,
    ) -> Result<(), ResolveError> {
        let base = self.base_path().clone();
        match choice {
            Resolution::KeepLocal => {
                let item = match (l.kind, r.kind) {
                    // The server's version becomes the base, so mine reads
                    // as the only edit: uploaded with If-Match.
                    (Kind::File, Kind::File) => Item {
                        path: r.path.clone(),
                        kind: Kind::File,
                        local: None,
                        remote: Some(r.state()),
                        checksum: None,
                    },
                    // A server file that my folder replaces: the base says
                    // the file was here and is gone, so it is deleted on the
                    // server (If-Match) and my folder uploaded.
                    (Kind::Dir, Kind::File) => Item {
                        path: r.path.clone(),
                        kind: Kind::File,
                        local: Some(GONE),
                        remote: Some(r.state()),
                        checksum: r.checksum.clone(),
                    },
                    _ => {
                        return Err(self.refuse(
                            "the server has a folder here with things this computer hasn't seen; \
                             keep both or keep the server's",
                        ));
                    }
                };
                self.journal()
                    .write(vec![JOp::RemoveTree(base), JOp::Put(item)])
                    .await?;
            }
            Resolution::KeepServer => {
                self.trash_local(l).await?;
                done.trashed = true;
                self.journal().write(vec![JOp::RemoveTree(base)]).await?;
            }
            Resolution::KeepBoth => {
                self.check_local(l)?;
                self.journal().write(vec![JOp::RemoveTree(base)]).await?;
                done.copy = Some(self.rename_local(l).await?);
            }
        }
        Ok(())
    }

    /// Changed here, deleted on the server.
    async fn only_local(
        &self,
        l: &LocalItem,
        choice: Resolution,
        done: &mut Resolved,
    ) -> Result<(), ResolveError> {
        let base = self.base_path().clone();
        match choice {
            Resolution::KeepLocal => {
                // Not on the server yet: rows under it (and the folders
                // above it that the server deleted) lose their server
                // state, so the next run uploads them.
                let mut ops = self.forget_side(&base, Side::Remote)?;
                ops.extend(self.revive_remote_ancestors(&l.path).await?);
                self.journal().write(ops).await?;
            }
            Resolution::KeepServer => {
                self.trash_local(l).await?;
                done.trashed = true;
                self.journal().write(vec![JOp::RemoveTree(base)]).await?;
            }
            Resolution::KeepBoth => {
                self.check_local(l)?;
                let mut ops = vec![JOp::RemoveTree(base)];
                ops.extend(self.revive_remote_ancestors(&l.path).await?);
                self.journal().write(ops).await?;
                done.copy = Some(self.rename_local(l).await?);
            }
        }
        Ok(())
    }

    /// Deleted here, changed on the server.
    async fn only_remote(&self, r: &RemoteItem, choice: Resolution) -> Result<(), ResolveError> {
        let base = self.base_path().clone();
        match choice {
            Resolution::KeepServer => {
                // Not here yet: rows under it (and the folders above it
                // deleted here) lose their local state, so the next run
                // downloads them.
                let mut ops = self.forget_side(&base, Side::Local)?;
                ops.extend(self.revive_local_ancestors(&r.path)?);
                self.journal().write(ops).await?;
            }
            Resolution::KeepLocal => {
                // Delete it on the server too: the base says it was here
                // (and is gone) and the server has what it has now, so the
                // deletion is the only change. Inside a folder, everything
                // the server has now is deleted with it.
                let mut ops = vec![JOp::RemoveTree(base)];
                for item in self.remote_tree(r).await? {
                    ops.push(JOp::Put(Item {
                        path: item.path.clone(),
                        kind: item.kind,
                        local: Some(GONE),
                        remote: Some(item.state()),
                        checksum: item.checksum.clone(),
                    }));
                }
                self.journal().write(ops).await?;
            }
            Resolution::KeepBoth => {
                return Err(self.refuse("there's nothing here to keep; keep the server's"));
            }
        }
        Ok(())
    }

    /// `r` and, for a folder, everything in it on the server now.
    async fn remote_tree(&self, r: &RemoteItem) -> Result<Vec<RemoteItem>, ResolveError> {
        let mut out = vec![r.clone()];
        if r.kind == Kind::Dir {
            let mut pending = vec![r.path.clone()];
            while let Some(dir) = pending.pop() {
                for child in self.remote.list(&dir).await?.children {
                    if child.kind == Kind::Dir {
                        pending.push(child.path.clone());
                    }
                    out.push(child);
                }
            }
        }
        Ok(out)
    }

    async fn move_base(&self, to: &SyncPath) -> Result<(), ResolveError> {
        let from = self.base_path().clone();
        if &from != to {
            self.journal()
                .write(vec![JOp::MoveTree {
                    from,
                    to: to.clone(),
                }])
                .await?;
        }
        Ok(())
    }

    /// Ops that drop `side`'s state from the rows at and under `path`
    /// (rows left with neither state go).
    fn forget_side(&self, path: &SyncPath, side: Side) -> Result<Vec<JOp>, ResolveError> {
        let mut rows: Vec<Item> = self.journal().descendants(path)?;
        rows.extend(self.journal().get(path)?);
        Ok(rows
            .into_iter()
            .map(|mut item| {
                match side {
                    Side::Local => item.local = None,
                    Side::Remote => item.remote = None,
                }
                if item.local.is_none() && item.remote.is_none() {
                    JOp::Remove(item.path)
                } else {
                    JOp::Put(item)
                }
            })
            .collect())
    }

    /// The folders above `path` that the base has on the server but the
    /// server doesn't any more lose their server state (they are created
    /// again).
    async fn revive_remote_ancestors(&self, path: &SyncPath) -> Result<Vec<JOp>, ResolveError> {
        let mut ops = Vec::new();
        let mut cur = path.parent();
        while let Some(dir) = cur.filter(|d| !d.is_root()) {
            let Some(mut item) = self.journal().get(&dir)? else {
                cur = dir.parent();
                continue;
            };
            if item.remote.is_none() {
                cur = dir.parent();
                continue;
            }
            match self.remote.stat(&dir).await {
                Ok(_) => break,
                Err(e) if e.status() == Some(404) => {
                    item.remote = None;
                    ops.push(JOp::Put(item));
                }
                Err(e) => return Err(e.into()),
            }
            cur = dir.parent();
        }
        Ok(ops)
    }

    /// The folders above `path` that the base has here but this computer
    /// doesn't any more lose their local state (they are created again).
    fn revive_local_ancestors(&self, path: &SyncPath) -> Result<Vec<JOp>, ResolveError> {
        let mut ops = Vec::new();
        let mut cur = path.parent();
        while let Some(dir) = cur.filter(|d| !d.is_root()) {
            if crate::local::find_on_disk(&self.folder.root, &dir).is_dir() {
                break;
            }
            if let Some(mut item) = self.journal().get(&dir)?
                && item.local.is_some()
            {
                item.local = None;
                ops.push(JOp::Put(item));
            }
            cur = dir.parent();
        }
        Ok(ops)
    }

    /// The local item is still what the conflict saw.
    fn check_local(&self, l: &LocalItem) -> Result<PathBuf, ResolveError> {
        let path = crate::local::find_on_disk(&self.folder.root, &l.path);
        let same = std::fs::symlink_metadata(&path).is_ok_and(|m| match l.kind {
            Kind::Dir => m.is_dir(),
            Kind::File => {
                m.is_file() && m.len() == l.size && crate::local::mtime_ns(&m) == l.mtime_ns
            }
        });
        if same {
            Ok(path)
        } else {
            Err(ResolveError::Changed(l.path.clone()))
        }
    }

    async fn trash_local(&self, l: &LocalItem) -> Result<(), ResolveError> {
        let path = self.check_local(l)?;
        let trash = self.opts.exec.trash.clone();
        tokio::task::spawn_blocking(move || crate::selective::move_to_trash(&path, &trash))
            .await
            .map_err(|e| ResolveError::Local(e.to_string()))?
            .map_err(ResolveError::Local)
    }

    /// Rename the local item to a free conflict-copy name next to it.
    async fn rename_local(&self, l: &LocalItem) -> Result<SyncPath, ResolveError> {
        let from = self.check_local(l)?;
        let parent = l.path.parent().unwrap_or_default();
        let device = platform::device_name();
        let stamp = stamp(unix_now());
        for n in 1..100 {
            let name = copy_name(l.path.name(), &device, &stamp, n, l.kind == Kind::Dir);
            let Ok(to_path) = parent.join(&name) else {
                return Err(ResolveError::Local(format!(
                    "can't name a copy of {}",
                    l.path
                )));
            };
            // Next to it, in its folder as named on disk.
            let to = from.with_file_name(&name);
            match platform::rename_noreplace(&from, &to) {
                Ok(()) => return Ok(to_path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(ResolveError::Local(format!("{}: {e}", from.display()))),
            }
        }
        Err(ResolveError::Local(format!(
            "no free name for a copy of {}",
            l.path
        )))
    }
}

/// `report.txt` → `report (conflict MacBook 2026-12-07 101530).txt`; the
/// `n`th try adds ` n`. Folders and names without an extension get the
/// suffix at the end.
fn copy_name(name: &str, device: &str, stamp: &str, n: u32, dir: bool) -> String {
    let tag = if n == 1 {
        format!("(conflict {device} {stamp})")
    } else {
        format!("(conflict {device} {stamp} {n})")
    };
    match name.rfind('.').filter(|&i| i > 0 && !dir) {
        Some(i) => format!("{} {tag}{}", &name[..i], &name[i..]),
        None => format!("{name} {tag}"),
    }
}

/// `YYYY-MM-DD HHMMSS`, UTC.
fn stamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_names() {
        let s = "2026-12-07 101530";
        assert_eq!(
            copy_name("report.txt", "Mac", s, 1, false),
            "report (conflict Mac 2026-12-07 101530).txt"
        );
        assert_eq!(
            copy_name("a.tar.gz", "Mac", s, 2, false),
            "a.tar (conflict Mac 2026-12-07 101530 2).gz"
        );
        assert_eq!(
            copy_name(".bashrc", "Mac", s, 1, false),
            ".bashrc (conflict Mac 2026-12-07 101530)"
        );
        assert_eq!(
            copy_name("v1.0", "Mac", s, 1, true),
            "v1.0 (conflict Mac 2026-12-07 101530)"
        );
    }

    #[test]
    fn staged_copies_stay_in_their_folder() {
        let folder = Path::new("stage").join("0123456789abcdef");
        assert_eq!(
            staged_target(&folder, "report.docx"),
            Some(folder.join("report.docx"))
        );
        // Never outside the folder, however the name got here.
        for bad in ["", ".", "..", "../x", "a/b", "/etc/passwd"] {
            assert_eq!(staged_target(&folder, bad), None, "{bad:?}");
        }
        let evil = r"..\..\..\..\Documents\thesis.docx";
        let target = staged_target(&folder, evil).expect("staged");
        assert_eq!(target.parent(), Some(folder.as_path()));
        if cfg!(windows) {
            // Bug: joined as it was, this climbed out of the staging area.
            assert_eq!(target.components().count(), folder.components().count() + 1);
            assert_eq!(
                staged_target(&folder, r"C:\x"),
                Some(folder.join("C\u{F03A}\u{F05C}x"))
            );
        } else {
            // An ordinary name on macOS and Linux.
            assert_eq!(target, folder.join(evil));
        }
    }

    #[test]
    fn only_staged_copies_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("precious.txt");
        std::fs::write(&outside, "keep").unwrap();
        remove_staged(&outside);
        assert!(outside.exists());
        let folder = tmp.path().join("0123456789abcdef");
        std::fs::create_dir(&folder).unwrap();
        let staged = folder.join("copy.txt");
        std::fs::write(&staged, "staged").unwrap();
        remove_staged(&staged);
        assert!(!staged.exists() && !folder.exists());
    }

    #[test]
    fn stamps() {
        assert_eq!(stamp(0), "1970-01-01 000000");
        assert_eq!(stamp(1_796_644_530), "2026-12-07 115530");
        assert_eq!(stamp(951_782_400), "2000-02-29 000000");
    }
}
