//! `bsync sync LOCAL REMOTE`: one sync run, with a progress line.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use engine::exec::{Event, ExecOptions, OpStatus};
use engine::ignore::IgnoreRules;
use engine::reconcile::{Guard, Op, Plan, Side};
use engine::remote::DavRemote;
use engine::sync::{Folder, Report, SyncOptions, sync_once};
use journal::Journal;
use sha1::{Digest, Sha1};
use sync_path::SyncPath;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{Ctx, format};

pub(crate) struct SyncArgs {
    pub(crate) local: PathBuf,
    pub(crate) remote: String,
    pub(crate) exclude: Option<PathBuf>,
    pub(crate) yes: bool,
    pub(crate) dry_run: bool,
    pub(crate) retry_now: bool,
}

/// Journal of a folder synced from the CLI: one per (account, local folder,
/// remote folder).
fn journal_path(ctx: &Ctx, account_id: &str, local: &Path, remote: &str) -> PathBuf {
    let key = format!(
        "{account_id}\n{}\n{}",
        local.display(),
        nc_api::client::normalize_path(remote)
    );
    let id = hex::encode(&Sha1::digest(key.as_bytes())[..8]);
    ctx.dirs.data.join("journals").join(format!("cli-{id}.db"))
}

pub(crate) async fn run(ctx: &Ctx, args: SyncArgs, out: &mut impl Write) -> anyhow::Result<()> {
    let cfg = crate::commands::load_config(ctx)?;
    let account = crate::commands::pick_account(ctx, &cfg)?;
    let client = crate::commands::client_for(ctx, &account).await?;
    let caps = client
        .capabilities()
        .await
        .context("reading server capabilities")?;

    let user_rules = match &args.exclude {
        Some(p) => {
            std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?
        }
        None => String::new(),
    };
    let rules = IgnoreRules::new(&user_rules)?;

    let journal_file = journal_path(ctx, &account.id, &absolute(&args.local)?, &args.remote);
    let journal = Journal::open(&journal_file)
        .with_context(|| format!("opening the journal {}", journal_file.display()))?;
    // A missing folder is created for a first sync only. Later, a missing
    // folder is more likely an unmounted drive than a wish to start over.
    if !args.local.exists() {
        if journal.count()? > 0 {
            bail!(
                "{} is missing, but it was synced before; is the drive mounted?",
                args.local.display()
            );
        }
        std::fs::create_dir_all(&args.local)
            .with_context(|| format!("creating {}", args.local.display()))?;
    }
    let root = absolute(&args.local)?;
    let remote = DavRemote::new(client, &args.remote, caps.bulk_upload.is_some());
    let folder = Folder {
        root,
        journal: &journal,
        ignore: &rules,
        excluded: vec![],
    };

    let cancel = CancellationToken::new();
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.cancel();
            }
        });
    }

    let mut opts = SyncOptions {
        exec: ExecOptions::default(),
        confirmed: args.yes,
        dry_run: args.dry_run,
        retry_now: args.retry_now,
    };
    let mut report = run_once(&folder, &remote, &opts, &cancel).await?;
    if report.stopped_by_guard() && !args.dry_run {
        describe_guard(&report.plan, out)?;
        if !confirm("Sync anyway?")? {
            bail!("stopped by the safety check; nothing was changed");
        }
        opts.confirmed = true;
        report = run_once(&folder, &remote, &opts, &cancel).await?;
    }
    print_report(&report, args.dry_run, out)?;
    if cancel.is_cancelled() {
        bail!("interrupted; run it again to finish");
    }
    let failed = report.outcome.as_ref().map_or(0, |o| o.failures().count());
    if let Some(e) = report.outcome.as_ref().and_then(|o| o.stopped.as_ref()) {
        bail!("the run stopped: {e}");
    }
    if failed > 0 {
        bail!("{failed} item(s) failed; see above");
    }
    Ok(())
}

fn absolute(p: &Path) -> anyhow::Result<PathBuf> {
    let abs = std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))?;
    Ok(abs.canonicalize().unwrap_or(abs))
}

async fn run_once(
    folder: &Folder<'_>,
    remote: &DavRemote,
    opts: &SyncOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<Report> {
    let (tx, rx) = mpsc::unbounded_channel();
    let progress = tokio::spawn(show_progress(rx));
    let report = sync_once(folder, remote, opts, cancel, Some(tx)).await;
    let _ = progress.await;
    Ok(report?)
}

/// A one-line progress display on stderr, when it's a terminal.
async fn show_progress(mut rx: mpsc::UnboundedReceiver<Event>) {
    let tty = std::io::stderr().is_terminal();
    let mut started = 0usize;
    let mut finished = 0usize;
    let mut failed = 0usize;
    let mut bytes: BTreeMap<usize, u64> = BTreeMap::new();
    let mut last = std::time::Instant::now() - Duration::from_secs(1);
    let mut shown = false;
    while let Some(ev) = rx.recv().await {
        match ev {
            Event::Started { .. } => started += 1,
            Event::Progress { op, done, .. } => {
                bytes.insert(op, done);
            }
            Event::Finished { error, .. } => {
                finished += 1;
                if error.is_some() {
                    failed += 1;
                }
            }
        }
        if tty && last.elapsed() >= Duration::from_millis(100) {
            last = std::time::Instant::now();
            let moved: u64 = bytes.values().sum();
            let mut err = std::io::stderr().lock();
            let _ = write!(
                err,
                "\r\x1b[2K{finished}/{started} done, {} transferred{}",
                format::size(moved),
                if failed > 0 {
                    format!(", {failed} failed")
                } else {
                    String::new()
                }
            );
            let _ = err.flush();
            shown = true;
        }
    }
    if shown {
        let _ = write!(std::io::stderr(), "\r\x1b[2K");
    }
}

fn confirm(question: &str) -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("{question} Rerun with --yes to confirm.");
    }
    let mut err = std::io::stderr().lock();
    write!(err, "{question} [y/N] ")?;
    err.flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

fn side(s: Side) -> &'static str {
    match s {
        Side::Local => "this computer",
        Side::Remote => "the server",
    }
}

fn describe_guard(plan: &Plan, out: &mut impl Write) -> anyhow::Result<()> {
    match &plan.guard {
        Some(Guard::LostRoot { side: s }) => writeln!(
            out,
            "The folder is empty on {}, but it wasn't before. If that's not what you expect \
             (an unmounted drive, the wrong server folder), stop now.",
            side(*s)
        )?,
        Some(Guard::MassDelete {
            side: s,
            count,
            total,
        }) => writeln!(
            out,
            "This would delete {count} of {total} items on {}.",
            side(*s)
        )?,
        None => {}
    }
    Ok(())
}

fn op_line(op: &Op) -> String {
    match op {
        Op::MkdirLocal { path, .. } => format!("mkdir here   {path}/"),
        Op::MkdirRemote { path } => format!("mkdir server {path}/"),
        Op::Upload { path, local, .. } => {
            format!("upload       {path} ({})", format::size(local.size))
        }
        Op::Download { path, remote, .. } => {
            format!("download     {path} ({})", format::size(remote.size))
        }
        Op::MoveLocal { from, to, .. } => format!("move here    {from} -> {to}"),
        Op::MoveRemote { from, to, .. } => format!("move server  {from} -> {to}"),
        Op::DeleteLocal { path, .. } => format!("trash here   {path}"),
        Op::DeleteRemote { path, .. } => format!("delete server {path}"),
        Op::Record { item } => format!("record       {}", item.path),
        Op::JournalMove { from, to } => format!("record move  {from} -> {to}"),
        Op::Forget { path } => format!("forget       {path}"),
    }
}

fn kind_name(op: &Op) -> &'static str {
    match op {
        Op::MkdirLocal { .. } | Op::MkdirRemote { .. } => "folders created",
        Op::Upload { .. } => "uploaded",
        Op::Download { .. } => "downloaded",
        Op::MoveLocal { .. } | Op::MoveRemote { .. } => "moved",
        Op::DeleteLocal { .. } | Op::DeleteRemote { .. } => "deleted",
        Op::Record { .. } | Op::JournalMove { .. } | Op::Forget { .. } => "recorded",
    }
}

fn print_report(r: &Report, dry_run: bool, out: &mut impl Write) -> anyhow::Result<()> {
    let p = |path: &SyncPath| path.to_string();
    if dry_run {
        for planned in &r.plan.ops {
            if !matches!(
                planned.op,
                Op::Record { .. } | Op::JournalMove { .. } | Op::Forget { .. }
            ) {
                writeln!(out, "{}", op_line(&planned.op))?;
            }
        }
    } else if let Some(o) = &r.outcome {
        let mut done: BTreeMap<&str, usize> = BTreeMap::new();
        for (planned, status) in r.plan.ops.iter().zip(&o.status) {
            match status {
                OpStatus::Done => *done.entry(kind_name(&planned.op)).or_default() += 1,
                OpStatus::Failed(e) if e.class != engine::exec::FailClass::Changed => {
                    writeln!(out, "failed: {}: {e}", op_line(&planned.op))?;
                }
                _ => {}
            }
        }
        let parts: Vec<String> = done
            .iter()
            .filter(|(k, _)| **k != "recorded")
            .map(|(k, n)| format!("{n} {k}"))
            .collect();
        if !parts.is_empty() {
            writeln!(
                out,
                "{} (↑ {}, ↓ {})",
                parts.join(", "),
                format::size(o.uploaded),
                format::size(o.downloaded)
            )?;
        }
        let changed = o
            .failures()
            .filter(|(_, e)| e.class == engine::exec::FailClass::Changed)
            .count();
        if changed > 0 {
            writeln!(
                out,
                "{changed} item(s) changed during the run; run again to sync them"
            )?;
        }
    }
    for c in &r.plan.conflicts {
        writeln!(
            out,
            "conflict: {} ({:?}); left as it is on both sides",
            p(&c.path),
            c.kind
        )?;
    }
    for pr in &r.plan.problems {
        writeln!(out, "can't sync {}: {:?}", p(&pr.path), pr.kind)?;
    }
    if !r.plan.held.is_empty() {
        writeln!(
            out,
            "{} item(s) wait for a conflict or problem to be resolved",
            r.plan.held.len()
        )?;
    }
    if r.waiting > 0 {
        writeln!(
            out,
            "{} item(s) failed recently and wait before retrying (--retry-now)",
            r.waiting
        )?;
    }
    if r.compared > 0 {
        writeln!(
            out,
            "compared {} file(s) found on both sides with the server copy",
            r.compared
        )?;
    }
    if r.recovered > 0 {
        writeln!(
            out,
            "finished {} download(s) from an interrupted run",
            r.recovered
        )?;
    }
    let up_to_date =
        r.plan.ops.is_empty() && r.plan.conflicts.is_empty() && r.plan.problems.is_empty();
    writeln!(
        out,
        "{} ({} local items, {} folder(s) listed, {:.1?})",
        if dry_run {
            "dry run, nothing changed"
        } else if up_to_date {
            "up to date"
        } else {
            "done"
        },
        r.scanned,
        r.listed,
        r.elapsed
    )?;
    Ok(())
}
