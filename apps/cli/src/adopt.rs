//! `bsync adopt`: take over a folder that already has the files, and
//! `bsync official`: what the official Nextcloud client has set up.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use engine::adopt::{self, Imported};
use engine::official_config;
use engine::runner::ADOPT_META;
use engine::sync::Folder;
use journal::Journal;

use crate::Ctx;
use crate::sync::{Missing, SyncArgs, adopting, prepare, run_folder};

pub(crate) struct AdoptArgs {
    pub(crate) local: PathBuf,
    pub(crate) remote: String,
    pub(crate) journal: Option<PathBuf>,
    pub(crate) no_journal: bool,
    pub(crate) exclude: Option<PathBuf>,
    pub(crate) yes: bool,
    pub(crate) dry_run: bool,
}

pub(crate) async fn adopt(ctx: &Ctx, args: AdoptArgs, out: &mut impl Write) -> anyhow::Result<()> {
    if platform::official_client_running() == Some(true) {
        bail!(
            "the official Nextcloud client is running. Quit it first, and remove this folder \
             from it afterwards: two clients syncing one folder undo each other's work"
        );
    }
    if !args.local.is_dir() {
        bail!("{} isn't a folder", args.local.display());
    }
    // Both folders must be there: adopting takes over files that are on
    // both sides already. A server folder created now would be empty, and
    // the journal imported against it would trash every file here.
    let setup = prepare(
        ctx,
        &args.local,
        &args.remote,
        args.exclude.as_deref(),
        Missing::Refuse,
    )
    .await?;
    // An adoption by size and modification time that was interrupted goes
    // on where it stopped.
    let resuming = setup.journal.count()? > 0;
    if resuming && !adopting(&setup.journal)? {
        bail!(
            "{} is synced by BetterSync already; use `bsync sync`",
            args.local.display()
        );
    }
    let official = if args.no_journal || resuming {
        None
    } else {
        args.journal
            .clone()
            .or_else(|| adopt::find_official_journal(&setup.root))
    };

    // A dry run imports into a scratch journal, so nothing is kept.
    let scratch;
    let journal: &Journal = if args.dry_run && !resuming {
        let dir = ctx.dirs.cache.join("adopt-dry-run");
        let _ = std::fs::remove_dir_all(&dir);
        scratch = Journal::open(&dir.join("journal.db")).context("opening a scratch journal")?;
        &scratch
    } else {
        &setup.journal
    };

    if let Some(db) = &official {
        // It stats every file: keep it off the other async tasks.
        let imported: Imported =
            tokio::task::block_in_place(|| adopt::import_official(db, &setup.root, journal))?;
        writeln!(
            out,
            "Read the official client's journal {}: {} file(s) and {} folder(s); {} file(s) \
             are as it left them.",
            db.display(),
            imported.files,
            imported.dirs,
            imported.unchanged
        )?;
        if imported.selective > 0 {
            writeln!(
                out,
                "Took over {} selective-sync choice(s) (`bsync folders` shows them).",
                imported.selective
            )?;
        }
        if imported.virtual_files > 0 {
            writeln!(
                out,
                "{} virtual file(s) aren't on this computer; the sync downloads them.",
                imported.virtual_files
            )?;
        }
        let m = adopt::match_server(&setup.remote, journal).await?;
        if let Some(why) = m.mismatch() {
            let mut undo: Vec<journal::Op> =
                vec![journal::Op::RemoveTree(sync_path::SyncPath::root())];
            undo.extend(
                journal
                    .selective()?
                    .into_iter()
                    .map(|e| journal::Op::RemoveSelective(e.path)),
            );
            undo.extend(
                [adopt::PLACEHOLDERS_META, engine::sync::IGNORE_META].map(|key| {
                    journal::Op::SetMeta {
                        key: key.into(),
                        value: None,
                    }
                }),
            );
            journal.write(undo).await?;
            bail!(
                "that journal doesn't belong to {} on this server: {why}. Nothing was changed",
                nc_api::client::normalize_path(&args.remote),
            );
        }
    } else if resuming {
        writeln!(
            out,
            "Going on with the adoption that was interrupted: files on both sides count as \
             the same when their checksums agree or, without a checksum on the server, their \
             size and modification time."
        )?;
    } else {
        if !args.dry_run {
            // Until a run gets through the whole folder, however many
            // starts (`adopt`, `sync`, `daemon`) that takes.
            setup
                .journal
                .write(vec![journal::Op::SetMeta {
                    key: ADOPT_META.into(),
                    value: Some("size and modification time".into()),
                }])
                .await?;
        }
        writeln!(
            out,
            "No official client journal: files on both sides count as the same when their \
             checksums agree or, without a checksum on the server, their size and \
             modification time."
        )?;
    }

    let folder = Folder {
        root: setup.root.clone(),
        journal,
        ignore: &setup.rules,
    };
    let sync_args = SyncArgs {
        local: args.local.clone(),
        remote: args.remote.clone(),
        exclude: args.exclude.clone(),
        yes: args.yes,
        dry_run: args.dry_run,
        retry_now: false,
        // Taking over means taking everything the folder has.
        new_folder_limit: None,
    };
    run_folder(&folder, &setup.remote, &sync_args, official.is_none(), out).await?;
    if !args.dry_run && official.is_some() {
        writeln!(
            out,
            "Now remove this folder from the official client (or uninstall it), so only \
             BetterSync syncs it."
        )?;
    }
    Ok(())
}

pub(crate) fn official(config: Option<&Path>, out: &mut impl Write) -> anyhow::Result<()> {
    let candidates = match config {
        Some(p) => vec![p.to_owned()],
        None => platform::official_config_candidates(),
    };
    let mut found = None;
    for path in &candidates {
        match official_config::load(path) {
            Ok(cfg) => {
                found = Some((path, cfg));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                writeln!(
                    out,
                    "{} can't be read: macOS protects the official client's files. Copy it \
                     somewhere else in Finder and pass it with --config, or give this terminal \
                     Full Disk Access.",
                    path.display()
                )?;
            }
            Err(e) => writeln!(out, "{}: {e}", path.display())?,
        }
    }
    let Some((path, cfg)) = found else {
        bail!("no official Nextcloud client config found");
    };
    writeln!(out, "{}:", path.display())?;
    if cfg.accounts.is_empty() {
        writeln!(out, "  no accounts")?;
    }
    for a in &cfg.accounts {
        writeln!(
            out,
            "\n{} on {}",
            a.display_name
                .as_deref()
                .or(a.user.as_deref())
                .unwrap_or("?"),
            a.url
        )?;
        writeln!(out, "  bsync login {}", a.url)?;
        for f in &a.folders {
            let mut notes = Vec::new();
            if f.paused {
                notes.push("paused");
            }
            if f.virtual_files {
                notes.push("virtual files: the files that aren't local get downloaded");
            }
            writeln!(
                out,
                "  {} ↔ {}{}",
                f.local_path.display(),
                f.remote_path,
                if notes.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", notes.join("; "))
                }
            )?;
            writeln!(
                out,
                "    bsync adopt {} {}",
                shell_quote(&f.local_path.display().to_string()),
                shell_quote(&f.remote_path)
            )?;
        }
    }
    Ok(())
}

pub(crate) fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-~".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use engine::adopt::ServerMatch;

    #[test]
    fn an_empty_server_folder_doesnt_match_a_journal_with_files() {
        let m = |known, same, server, base| ServerMatch {
            known,
            same,
            server,
            base,
        };
        // An empty server folder (a mistyped path, say): every file here
        // would look deleted on the server.
        let why = m(0, 0, 0, 12).mismatch().unwrap();
        assert!(why.contains("empty"), "{why}");
        // Another folder, or another server.
        assert!(m(3, 0, 5, 5).mismatch().is_some());
        assert!(m(0, 0, 5, 5).mismatch().is_some());
        // The right one, and an empty folder with an empty journal.
        assert!(m(5, 5, 5, 5).mismatch().is_none());
        assert!(m(0, 0, 0, 0).mismatch().is_none());
    }
}
