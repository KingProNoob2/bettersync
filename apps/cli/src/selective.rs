//! `bsync folders`, `bsync exclude` and `bsync include`: choosing which
//! server folders a sync folder syncs.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use engine::exec::Trash;
use engine::ignore::IgnoreRules;
use engine::remote::DavRemote;
use engine::selective::{self, FolderState, LocalCopy};
use journal::{Journal, Selection};
use sync_path::SyncPath;

use crate::sync::{absolute, journal_path};
use crate::{Ctx, format};

/// The journal of a folder synced before, and the folder (absolute).
pub(crate) fn open_journal(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
) -> anyhow::Result<(Journal, PathBuf)> {
    let cfg = crate::commands::load_config(ctx)?;
    let account = crate::commands::pick_account(ctx, &cfg)?;
    let root = absolute(local)?;
    let file = journal_path(ctx, &account.id, &root, remote);
    if !file.exists() {
        bail!(
            "{} hasn't been synced with {} yet; run `bsync sync` first",
            local.display(),
            nc_api::client::normalize_path(remote)
        );
    }
    let journal =
        Journal::open(&file).with_context(|| format!("opening the journal {}", file.display()))?;
    Ok((journal, root))
}

/// A folder inside the sync folder, as typed (`Photos/2020`, `/Photos/2020`).
fn folder_path(s: &str) -> anyhow::Result<SyncPath> {
    SyncPath::new(s.trim_matches('/')).with_context(|| format!("{s:?} is not a folder path"))
}

pub(crate) async fn folders(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
    path: &str,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let (journal, _) = open_journal(ctx, local, remote)?;
    let dir = folder_path(path)?;
    let cfg = crate::commands::load_config(ctx)?;
    let account = crate::commands::pick_account(ctx, &cfg)?;
    let client = crate::commands::client_for(ctx, &account).await?;
    let dav = DavRemote::new(client, remote, false);
    let list = selective::subfolders(&dav, &journal, &dir).await?;
    if list.is_empty() {
        writeln!(out, "no folders in {dir}")?;
    }
    for f in &list {
        let state = match f.state {
            FolderState::Synced => "synced",
            FolderState::Partly => "partly",
            FolderState::Excluded => "excluded",
            FolderState::Undecided => "undecided",
        };
        writeln!(
            out,
            "{:>10}  {state:<9}  {}/",
            format::size(f.size),
            f.path.name()
        )?;
    }
    let waiting: Vec<_> = journal
        .selective()?
        .into_iter()
        .filter(|e| e.selection == Selection::Undecided)
        .collect();
    if !waiting.is_empty() {
        writeln!(out, "\nNew large folders waiting for you to decide:")?;
        for e in waiting {
            writeln!(
                out,
                "  {} ({})",
                e.path,
                e.size.map_or_else(|| "size unknown".into(), format::size)
            )?;
        }
        writeln!(
            out,
            "`bsync include` syncs one, `bsync exclude` leaves it out."
        )?;
    }
    Ok(())
}

pub(crate) async fn exclude(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
    path: &str,
    keep_local: bool,
    trash_local: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let (journal, root) = open_journal(ctx, local, remote)?;
    let path = folder_path(path)?;
    let rules = IgnoreRules::new("")?;
    let check = selective::check_exclude(&root, &journal, &rules, &path)?;
    let copy = if !check.local_exists || keep_local {
        LocalCopy::Keep
    } else if check.unsynced.is_empty() || trash_local {
        LocalCopy::Trash(Trash::System)
    } else {
        writeln!(
            out,
            "{path} has {} item(s) here that aren't synced:",
            check.unsynced.len()
        )?;
        for p in check.unsynced.iter().take(20) {
            writeln!(out, "  {p}")?;
        }
        if check.unsynced.len() > 20 {
            writeln!(out, "  … and {} more", check.unsynced.len() - 20)?;
        }
        bail!(
            "nothing was changed. Sync first, or rerun with --keep-local (leave the \
             local copy, unsynced) or --trash-local (move it to the trash anyway)"
        );
    };
    let trashing = matches!(copy, LocalCopy::Trash(_));
    selective::exclude(&root, &journal, &path, copy).await?;
    if trashing {
        writeln!(
            out,
            "{path} is no longer synced; its local copy ({} file(s), {}) went to the trash. \
             The server keeps it.",
            check.files,
            format::size(check.bytes)
        )?;
    } else if check.local_exists {
        writeln!(
            out,
            "{path} is no longer synced; its local copy stays where it is."
        )?;
    } else {
        writeln!(out, "{path} is no longer synced.")?;
    }
    Ok(())
}

pub(crate) async fn include(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
    path: &str,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let (journal, _) = open_journal(ctx, local, remote)?;
    let path = folder_path(path)?;
    selective::include(&journal, &path).await?;
    writeln!(
        out,
        "{path} is synced again from the next run (`bsync sync`, or a running `bsync daemon`)."
    )?;
    Ok(())
}
