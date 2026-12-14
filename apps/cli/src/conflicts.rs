//! `bsync conflicts` and `bsync resolve`: the conflicts a folder's sync
//! runs left for the user (docs/PLAN.md §7), and settling them.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;
use engine::conflicts::{self, Resolution, ResolveError};
use engine::reconcile::Kind;
use journal::{ConflictSide, Journal};
use sync_path::SyncPath;

use crate::sync::{Missing, SyncArgs, adopting, prepare, run_folder};
use crate::{Ctx, format};

/// Where a folder's sync runs keep the server's versions of its conflicts:
/// `<data>/conflicts/<journal name>`, next to `<data>/journals`.
pub(crate) fn stage_dir(journal: &Journal) -> Option<PathBuf> {
    let file = journal.path();
    let data = file.parent()?.parent()?;
    Some(data.join("conflicts").join(file.file_stem()?))
}

/// The conflict kind (as stored) in words.
fn describe_kind(kind: &str) -> &str {
    match kind {
        "both-modified" => "edited here and on the server",
        "both-created" => "created here and on the server",
        "deleted-here" => "deleted here, changed on the server",
        "deleted-on-server" => "changed here, deleted on the server",
        "type-changed" => "a file on one side, a folder on the other",
        "both-moved" => "renamed or moved differently here and on the server",
        "name-clash" => "another item wants this name",
        "move-cycle" => "moves that go in a circle",
        other => other,
    }
}

fn describe_side(s: &ConflictSide, at: &SyncPath) -> String {
    let what = match s.kind {
        Kind::File => format!("file, {}", format::size(s.size)),
        Kind::Dir => "folder".to_owned(),
    };
    let place = if &s.path == at {
        String::new()
    } else {
        format!(" at {}", s.path)
    };
    format!("{what}, modified {}{place}", format::time(s.mtime))
}

pub(crate) fn list(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let (journal, _) = crate::selective::open_journal(ctx, local, remote)?;
    let list = journal.conflicts()?;
    if list.is_empty() {
        writeln!(out, "no conflicts (as of the last sync run)")?;
        return Ok(());
    }
    for c in &list {
        writeln!(out, "{}  {}", c.path, describe_kind(&c.kind))?;
        match &c.local {
            Some(s) => writeln!(out, "    here:    {}", describe_side(s, &c.path))?,
            None => writeln!(out, "    here:    gone")?,
        }
        match &c.remote {
            Some(s) => writeln!(out, "    server:  {}", describe_side(s, &c.path))?,
            None => writeln!(out, "    server:  gone")?,
        }
        if let Some(staged) = c.staged.as_ref().filter(|p| p.exists()) {
            writeln!(out, "    server's version to look at: {}", staged.display())?;
        }
        writeln!(out, "    found {}", format::time(c.found_at))?;
    }
    writeln!(
        out,
        "\n{} conflict(s). `bsync resolve {} {} PATH --keep local|server|both` settles one.",
        list.len(),
        local.display(),
        remote
    )?;
    Ok(())
}

pub(crate) async fn resolve(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
    path: &str,
    choice: Resolution,
    exclude: Option<&Path>,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let path = SyncPath::new(path.trim_matches('/'))
        .with_context(|| format!("{path:?} is not a path inside the sync folder"))?;
    // A conflict is in a folder that was synced: nothing to create.
    let setup = prepare(ctx, local, remote, exclude, Missing::Refuse).await?;
    let folder = setup.folder();
    let opts = engine::sync::SyncOptions {
        conflict_stage: stage_dir(&setup.journal),
        ..engine::sync::SyncOptions::default()
    };
    let done = match conflicts::resolve(&folder, &setup.remote, &opts, &path, choice).await {
        Ok(done) => done,
        Err(ResolveError::NoConflict(p)) => anyhow::bail!(
            "{p} isn't in conflict now; `bsync conflicts {} {remote}` lists the ones there are",
            local.display()
        ),
        Err(e) => return Err(e.into()),
    };
    match (&done.copy, done.trashed) {
        (Some(copy), _) => writeln!(out, "Your version of {} is now {copy}.", done.path)?,
        (None, true) => writeln!(out, "Your version of {} went to the trash.", done.path)?,
        (None, false) => {}
    }
    writeln!(out, "Syncing to carry it out:")?;
    let args = SyncArgs {
        local: local.to_owned(),
        remote: remote.to_owned(),
        exclude: exclude.map(Path::to_owned),
        yes: false,
        dry_run: false,
        retry_now: false,
        new_folder_limit: Some(engine::sync::DEFAULT_NEW_FOLDER_LIMIT),
    };
    run_folder(
        &folder,
        &setup.remote,
        &args,
        adopting(&setup.journal)?,
        out,
    )
    .await
}
