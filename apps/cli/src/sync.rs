//! `bsync sync LOCAL REMOTE`: one sync run, with a progress line.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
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
    /// New server folders larger than this (bytes) wait; `None`: no limit.
    pub(crate) new_folder_limit: Option<u64>,
}

/// `--new-folder-limit` in MB (0: no limit) as bytes.
pub(crate) fn folder_limit(mb: u64) -> Option<u64> {
    (mb > 0).then(|| mb.saturating_mul(1_000_000))
}

/// Journal of a folder synced from the CLI: one per (account, local folder,
/// remote folder).
pub(crate) fn journal_path(ctx: &Ctx, account_id: &str, local: &Path, remote: &str) -> PathBuf {
    let key = format!(
        "{account_id}\n{}\n{}",
        local.display(),
        nc_api::client::normalize_path(remote)
    );
    let id = hex::encode(&Sha1::digest(key.as_bytes())[..8]);
    ctx.dirs.data.join("journals").join(format!("cli-{id}.db"))
}

/// Everything a sync of LOCAL with REMOTE needs.
pub(crate) struct Setup {
    pub(crate) client: nc_api::Client,
    pub(crate) caps: nc_api::Capabilities,
    pub(crate) rules: IgnoreRules,
    pub(crate) journal: Journal,
    /// The local folder, absolute and canonical.
    pub(crate) root: PathBuf,
    pub(crate) remote: DavRemote,
}

impl Setup {
    pub(crate) fn folder(&self) -> Folder<'_> {
        Folder {
            root: self.root.clone(),
            journal: &self.journal,
            ignore: &self.rules,
        }
    }
}

/// Log in, read the ignore rules, open the journal and make sure the local
/// folder is there.
pub(crate) async fn prepare(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
    exclude: Option<&Path>,
) -> anyhow::Result<Setup> {
    let cfg = crate::commands::load_config(ctx)?;
    let account = crate::commands::pick_account(ctx, &cfg)?;
    let client = crate::commands::client_for(ctx, &account).await?;
    let caps = client
        .capabilities()
        .await
        .context("reading server capabilities")?;

    let user_rules = match exclude {
        Some(p) => {
            std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?
        }
        None => String::new(),
    };
    let rules = IgnoreRules::new(&user_rules)?;

    // The same path whether the folder is there yet or not, so the first
    // run and later ones share a journal.
    let root = absolute(local)?;
    let journal_file = journal_path(ctx, &account.id, &root, remote);
    let journal = Journal::open(&journal_file)
        .with_context(|| format!("opening the journal {}", journal_file.display()))?;
    // A missing folder is created for a first sync only. Later, a missing
    // folder is more likely an unmounted drive than a wish to start over.
    if !local.exists() {
        if journal.count()? > 0 {
            bail!(
                "{} is missing, but it was synced before; is the drive mounted?",
                local.display()
            );
        }
        std::fs::create_dir_all(local).with_context(|| format!("creating {}", local.display()))?;
    }
    // The same for the server folder.
    let remote_dir = nc_api::client::normalize_path(remote);
    if !remote_dir.is_empty() {
        match client.stat(&remote_dir).await {
            Ok(_) => {}
            Err(e) if e.status() == Some(404) && journal.count()? == 0 => {
                let mut dir = String::new();
                for part in remote_dir.split('/') {
                    dir = if dir.is_empty() {
                        part.to_owned()
                    } else {
                        format!("{dir}/{part}")
                    };
                    match client.mkcol(&dir).await {
                        Ok(_) => {}
                        Err(e) if e.status() == Some(405) => {} // already there
                        Err(e) => {
                            return Err(e)
                                .with_context(|| format!("creating /{dir} on the server"));
                        }
                    }
                }
            }
            Err(e) if e.status() == Some(404) => bail!(
                "/{remote_dir} is missing on the server, but it was synced before; was it moved or deleted?"
            ),
            Err(e) => return Err(e).context("checking the server folder"),
        }
    }
    let dav =
        DavRemote::new(client.clone(), remote, caps.bulk_upload.is_some()).with_name_rules(&caps);
    Ok(Setup {
        client,
        caps,
        rules,
        journal,
        root,
        remote: dav,
    })
}

pub(crate) async fn run(ctx: &Ctx, args: SyncArgs, out: &mut impl Write) -> anyhow::Result<()> {
    let setup = prepare(ctx, &args.local, &args.remote, args.exclude.as_deref()).await?;
    run_folder(&setup.folder(), &setup.remote, &args, false, out).await
}

/// One run of `folder`, asking before going past a safety check, and the
/// report. `adopt`: see [`SyncOptions::adopt`].
pub(crate) async fn run_folder(
    folder: &Folder<'_>,
    remote: &DavRemote,
    args: &SyncArgs,
    adopt: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let cancel = CancellationToken::new();
    {
        let cancel = cancel.clone();
        let stop = crate::sync::stop_signal();
        tokio::spawn(async move {
            stop.await;
            cancel.cancel();
        });
    }

    let mut opts = SyncOptions {
        exec: ExecOptions::default(),
        confirmed: args.yes,
        dry_run: args.dry_run,
        retry_now: args.retry_now,
        new_folder_limit: args.new_folder_limit,
        adopt,
        conflict_stage: crate::conflicts::stage_dir(folder.journal),
        ..SyncOptions::default()
    };
    let mut report = run_once(folder, remote, &opts, &cancel).await?;
    if report.stopped_by_guard() && !args.dry_run {
        describe_guard(&report.plan, out)?;
        if !confirm("Sync anyway?")? {
            bail!("stopped by the safety check; nothing was changed");
        }
        // Only what was shown: if the drive went away meanwhile and the
        // plan grew, it stops again.
        opts.approved = report.plan.guard.clone();
        report = run_once(folder, remote, &opts, &cancel).await?;
        if report.stopped_by_guard() {
            describe_guard(&report.plan, out)?;
            bail!("more would be deleted than you confirmed; nothing was changed");
        }
    }
    print_report(&report, args.dry_run, out)?;
    print_new_large_folders(&report, &args.local, &args.remote, out)?;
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

/// Resolves on Ctrl-C or, on Unix, SIGTERM (`kill`, a service manager), so
/// either stops a run cleanly. SIGTERM is caught from the call on, which is
/// why this isn't an `async fn` (that would wait for the first poll); on
/// Windows nothing happens before the first poll.
#[cfg_attr(not(unix), allow(clippy::manual_async_fn))]
pub(crate) fn stop_signal() -> impl Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    async move {
        let ctrl_c = async {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        #[cfg(unix)]
        let term = async move {
            let ended = match term {
                Some(mut term) => term.recv().await.is_none(),
                None => true,
            };
            if ended {
                std::future::pending::<()>().await;
            }
        };
        #[cfg(not(unix))]
        let term = std::future::pending::<()>();
        tokio::select! {
            () = ctrl_c => {}
            () = term => {}
        }
    }
}

/// `p` made absolute and canonical (symlinks, `..` and a trailing slash
/// resolved), the same before and after the folder is created: the part
/// that exists is canonicalized and the rest added to it.
pub(crate) fn absolute(p: &Path) -> anyhow::Result<PathBuf> {
    let abs = std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))?;
    let mut missing = Vec::new();
    let mut base = abs.as_path();
    loop {
        if let Ok(mut out) = dunce::canonicalize(base) {
            for part in missing.iter().rev() {
                match part {
                    Component::ParentDir => {
                        out.pop();
                    }
                    Component::Normal(name) => out.push(name),
                    _ => {}
                }
            }
            return Ok(out);
        }
        match (base.parent(), base.components().next_back()) {
            (Some(parent), Some(last)) => {
                missing.push(last);
                base = parent;
            }
            // Nothing of it exists, not even the root.
            _ => return Ok(abs),
        }
    }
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
            Event::Planned(_) => {}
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

/// New large server folders this run left out, and how to decide.
pub(crate) fn print_new_large_folders(
    r: &Report,
    local: &Path,
    remote: &str,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    for (path, size) in &r.new_large_folders {
        writeln!(
            out,
            "not synced: {path} is new on the server and large ({}); \
             `bsync include {} {remote} {path}` syncs it, `bsync exclude …` leaves it out",
            format::size(*size),
            local.display(),
        )?;
    }
    Ok(())
}

pub(crate) fn confirm(question: &str) -> anyhow::Result<bool> {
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

pub(crate) fn describe_guard(plan: &Plan, out: &mut impl Write) -> anyhow::Result<()> {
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

pub(crate) fn kind_name(op: &Op) -> &'static str {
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
            "conflict: {} ({}); left as it is on both sides",
            p(&c.path),
            engine::conflicts::kind_name(&c.kind)
        )?;
    }
    if !r.plan.conflicts.is_empty() && !dry_run {
        writeln!(
            out,
            "`bsync conflicts` shows them, `bsync resolve` settles one."
        )?;
    }
    for pr in &r.plan.problems {
        writeln!(out, "can't sync {}: {}", p(&pr.path), pr.kind)?;
    }
    for pr in &r.local_problems {
        writeln!(
            out,
            "can't sync {} (here): {}",
            pr.shown_path(),
            pr.describe()
        )?;
    }
    for (_, u) in &r.remote_unusable {
        writeln!(
            out,
            "can't sync /{} (on the server): {}",
            u.server_path, u.why
        )?;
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

#[cfg(test)]
mod tests {
    use super::absolute;

    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_stops() {
        let stop = super::stop_signal();
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        tokio::time::timeout(std::time::Duration::from_secs(10), stop)
            .await
            .expect("SIGTERM ends the wait");
    }

    #[test]
    fn a_folder_resolves_the_same_before_and_after_it_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        let canon = dunce::canonicalize(&real).unwrap().join("new");

        let mut spellings = vec![
            real.join("new"),
            tmp.path().join("real/new/"),
            tmp.path().join("real/x/../new"),
            tmp.path().join("real/./new"),
        ];
        if cfg!(unix) {
            spellings.push(tmp.path().join("link/new"));
        }
        for p in &spellings {
            assert_eq!(absolute(p).unwrap(), canon, "{} before", p.display());
        }
        std::fs::create_dir(&canon).unwrap();
        for p in &spellings {
            assert_eq!(absolute(p).unwrap(), canon, "{} after", p.display());
        }
    }
}
