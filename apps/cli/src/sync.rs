//! `bsync sync LOCAL REMOTE`: one sync run, with a progress line.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use engine::config::Config;
use engine::exec::{Event, ExecOptions, OpStatus};
use engine::ignore::IgnoreRules;
use engine::reconcile::{Guard, Op, Plan, Side};
use engine::remote::{DavRemote, Remote};
use engine::runner::ADOPT_META;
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
    /// The local folder isn't there yet ([`Missing::Note`] only).
    pub(crate) local_missing: bool,
    /// The server folder isn't there yet ([`Missing::Note`] only).
    pub(crate) remote_missing: bool,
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

/// What [`prepare`] does with a local or server folder that isn't there
/// and was never synced. (One that was synced before is always an error:
/// more likely an unmounted drive or a moved folder than a wish to start
/// over.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    /// Create it: a first sync.
    Create,
    /// Leave it and say so in [`Setup`]: a dry run, which changes nothing.
    Note,
    /// Refuse: the command needs the folder to be there (adopting, which
    /// takes over files that are on both sides already).
    Refuse,
}

/// Log in, read the ignore rules, check the local folder, open the journal
/// and make sure the local and server folders are there (see [`Missing`]).
pub(crate) async fn prepare(
    ctx: &Ctx,
    local: &Path,
    remote: &str,
    exclude: Option<&Path>,
    missing: Missing,
) -> anyhow::Result<Setup> {
    let cfg = crate::commands::load_config(ctx)?;
    let account = crate::commands::pick_account(ctx, &cfg)?;

    // The same path whether the folder is there yet or not, so the first
    // run and later ones share a journal.
    let root = absolute(local)?;
    // The checks the app makes before it adds a folder.
    check_folder(&ctx.dirs, &cfg, &root)?;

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

    let journal_file = journal_path(ctx, &account.id, &root, remote);
    let journal = Journal::open(&journal_file)
        .with_context(|| format!("opening the journal {}", journal_file.display()))?;
    let synced_before = journal.count()? > 0;
    let local_missing = local_folder(&root, synced_before, missing)?;
    let remote_missing = server_folder(&client, remote, synced_before, missing).await?;
    let dav =
        DavRemote::new(client.clone(), remote, caps.bulk_upload.is_some()).with_name_rules(&caps);
    Ok(Setup {
        client,
        caps,
        rules,
        journal,
        root,
        remote: dav,
        local_missing,
        remote_missing,
    })
}

/// BetterSync's own folders: no sync folder may be inside or around them.
/// The same as the app's (its data, config, logs and cache).
fn own_dirs(dirs: &platform::AppDirs) -> Vec<PathBuf> {
    vec![
        dirs.data.clone(),
        dirs.config.clone(),
        dirs.logs.clone(),
        dirs.cache.clone(),
    ]
}

/// [`engine::local_folder::check`], as the app makes it: not a whole disk,
/// not the home folder or one around it, not inside or around BetterSync's
/// own files, and not inside or around a folder the app syncs.
fn check_folder(dirs: &platform::AppDirs, cfg: &Config, root: &Path) -> anyhow::Result<()> {
    let synced: Vec<PathBuf> = cfg
        .accounts
        .iter()
        .flat_map(|a| a.folders.iter().map(|f| f.local_path.clone()))
        .collect();
    engine::local_folder::check(root, &synced, &own_dirs(dirs)).map_err(anyhow::Error::msg)?;
    Ok(())
}

/// Whether the local folder `root` is missing (and left so), after
/// creating it if `missing` says to.
fn local_folder(root: &Path, synced_before: bool, missing: Missing) -> anyhow::Result<bool> {
    if root.exists() {
        return Ok(false);
    }
    if synced_before {
        bail!(
            "{} is missing, but it was synced before; is the drive mounted?",
            root.display()
        );
    }
    match missing {
        Missing::Create => {
            std::fs::create_dir_all(root)
                .with_context(|| format!("creating {}", root.display()))?;
            Ok(false)
        }
        Missing::Note => Ok(true),
        Missing::Refuse => bail!("{} isn't there", root.display()),
    }
}

/// Whether the server folder `remote` is missing (and left so), after
/// creating it if `missing` says to.
async fn server_folder(
    client: &nc_api::Client,
    remote: &str,
    synced_before: bool,
    missing: Missing,
) -> anyhow::Result<bool> {
    let remote_dir = nc_api::client::normalize_path(remote);
    if remote_dir.is_empty() {
        return Ok(false);
    }
    match client.stat(&remote_dir).await {
        Ok(_) => return Ok(false),
        Err(e) if e.status() == Some(404) => {}
        Err(e) => return Err(e).context("checking the server folder"),
    }
    if synced_before {
        bail!(
            "/{remote_dir} is missing on the server, but it was synced before; was it moved or deleted?"
        );
    }
    match missing {
        Missing::Create => {}
        Missing::Note => return Ok(true),
        Missing::Refuse => bail!(
            "/{remote_dir} isn't on the server. Check the server folder (`bsync ls` lists \
             what is there); nothing was changed"
        ),
    }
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
                return Err(e).with_context(|| format!("creating /{dir} on the server"));
            }
        }
    }
    Ok(false)
}

/// Whether `journal`'s folder is being adopted by size and modification
/// time, and no run got through the whole folder yet (see
/// [`ADOPT_META`]): `bsync adopt` set the mark, and an interrupted
/// adoption goes on with `sync`, `daemon` or `adopt` again.
pub(crate) fn adopting(journal: &Journal) -> anyhow::Result<bool> {
    Ok(journal.meta(ADOPT_META)?.is_some())
}

pub(crate) async fn run(ctx: &Ctx, args: SyncArgs, out: &mut impl Write) -> anyhow::Result<()> {
    let missing = if args.dry_run {
        Missing::Note
    } else {
        Missing::Create
    };
    let setup = prepare(
        ctx,
        &args.local,
        &args.remote,
        args.exclude.as_deref(),
        missing,
    )
    .await?;
    let remote_dir = nc_api::client::normalize_path(&args.remote);
    if setup.remote_missing {
        // Nothing to list, and nothing to compare with.
        writeln!(
            out,
            "/{remote_dir} isn't on the server{}: a sync creates it and uploads what is in {}.",
            if setup.local_missing {
                format!(", nor {} here", setup.root.display())
            } else {
                String::new()
            },
            setup.root.display()
        )?;
        writeln!(out, "dry run, nothing changed")?;
        return Ok(());
    }
    let adopt = adopting(&setup.journal)?;
    if setup.local_missing {
        writeln!(
            out,
            "{} isn't there: a sync creates it, then does this:",
            setup.root.display()
        )?;
        // The plan for an empty folder, in a scratch folder of our own.
        let empty = ctx.dirs.cache.join("dry-run-empty");
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).with_context(|| format!("creating {}", empty.display()))?;
        let folder = Folder {
            root: empty,
            journal: &setup.journal,
            ignore: &setup.rules,
        };
        return run_folder(&folder, &setup.remote, &args, adopt, out).await;
    }
    run_folder(&setup.folder(), &setup.remote, &args, adopt, out).await
}

/// One run of `folder`, asking before going past a safety check, and the
/// report. `adopt`: see [`SyncOptions::adopt`]; once a run gets through
/// the whole folder, the [`ADOPT_META`] mark is cleared.
pub(crate) async fn run_folder<R: Remote>(
    folder: &Folder<'_>,
    remote: &R,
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
    run_folder_until(folder, remote, args, adopt, &cancel, out).await
}

/// [`run_folder`], stopped by `cancel`.
async fn run_folder_until<R: Remote>(
    folder: &Folder<'_>,
    remote: &R,
    args: &SyncArgs,
    adopt: bool,
    cancel: &CancellationToken,
    out: &mut impl Write,
) -> anyhow::Result<()> {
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
    let mut report = run_once(folder, remote, &opts, cancel).await?;
    if report.stopped_by_guard() && !args.dry_run {
        describe_guard(&report.plan, out)?;
        if !confirm("Sync anyway?")? {
            bail!("stopped by the safety check; nothing was changed");
        }
        // Only what was shown: if the drive went away meanwhile and the
        // plan grew, it stops again.
        opts.approved = report.plan.guard.clone();
        report = run_once(folder, remote, &opts, cancel).await?;
        if report.stopped_by_guard() {
            describe_guard(&report.plan, out)?;
            bail!("more would be deleted than you confirmed; nothing was changed");
        }
    }
    // Adopted: once a run got through the whole folder, every file on both
    // sides is recorded, and later runs needn't trust size and time.
    let whole = !args.dry_run
        && !cancel.is_cancelled()
        && report.outcome.as_ref().is_some_and(|o| o.stopped.is_none());
    if adopt && whole {
        folder
            .journal
            .write(vec![journal::Op::SetMeta {
                key: ADOPT_META.into(),
                value: None,
            }])
            .await
            .context("clearing the adoption mark")?;
    }
    if whole {
        // Placeholders of the official client's virtual files, now that
        // the files are here.
        match engine::adopt::finish_placeholders(&folder.root, folder.journal).await {
            Ok(0) => {}
            Ok(n) => writeln!(out, "Removed {n} virtual-file placeholder(s) (.nextcloud).")?,
            Err(e) => tracing::warn!("removing virtual-file placeholders: {e}"),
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

async fn run_once<R: Remote>(
    folder: &Folder<'_>,
    remote: &R,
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
    use std::path::{Path, PathBuf};

    use engine::config::{Account, Config, FolderConfig};
    use engine::ignore::IgnoreRules;
    use engine::runner::ADOPT_META;
    use engine::sync::Folder;
    use journal::Journal;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        Missing, SyncArgs, absolute, check_folder, local_folder, run_folder_until, server_folder,
    };

    fn config_with(folder: &Path) -> Config {
        Config {
            accounts: vec![Account {
                id: "a".into(),
                server: "https://cloud.example.com/".into(),
                login_name: "alice".into(),
                user_id: "alice".into(),
                display_name: "Alice".into(),
                trusted_certificate: None,
                folders: vec![FolderConfig {
                    id: "f".into(),
                    local_path: folder.to_owned(),
                    remote_path: "/".into(),
                    paused: false,
                }],
            }],
        }
    }

    #[test]
    fn folders_the_app_refuses_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let t = dunce::canonicalize(tmp.path()).unwrap();
        let dirs = platform::AppDirs::under_root(t.join("bettersync"));
        let app_folder = t.join("Nextcloud");
        std::fs::create_dir(&app_folder).unwrap();
        let cfg = config_with(&app_folder);
        let refused = |p: PathBuf| check_folder(&dirs, &cfg, &p).unwrap_err().to_string();

        if let Some(home) = std::env::home_dir() {
            assert!(refused(home).contains("home folder"));
        }
        // BetterSync's own data (journals, logs), and a folder around it.
        assert!(refused(dirs.data.join("journals")).contains("own files"));
        assert!(refused(dirs.logs.clone()).contains("own files"));
        assert!(refused(t.clone()).contains("own files"));
        // A folder the app syncs, and one inside it.
        assert!(refused(app_folder.clone()).contains("synced already"));
        assert!(refused(app_folder.join("Photos")).contains("synced already"));

        check_folder(&dirs, &cfg, &t.join("Other")).unwrap();
        check_folder(&dirs, &Config::default(), &app_folder).unwrap();
    }

    #[test]
    fn a_missing_local_folder_is_created_only_when_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("new");

        assert!(local_folder(&dir, false, Missing::Note).unwrap());
        assert!(!dir.exists(), "a dry run creates nothing");
        assert!(local_folder(&dir, false, Missing::Refuse).is_err());
        assert!(!dir.exists());
        let err = local_folder(&dir, true, Missing::Create).unwrap_err();
        assert!(err.to_string().contains("synced before"), "{err}");
        assert!(!dir.exists());

        assert!(!local_folder(&dir, false, Missing::Create).unwrap());
        assert!(dir.is_dir());
        assert!(!local_folder(&dir, true, Missing::Refuse).unwrap());
    }

    async fn server() -> (MockServer, nc_api::Client) {
        let server = MockServer::start().await;
        let url = nc_api::Url::parse(&server.uri()).unwrap();
        let creds = nc_api::Credentials {
            login_name: "alice".into(),
            app_password: "secret".into(),
        };
        let client = nc_api::Client::new(&url, creds, "alice").unwrap();
        // Anything else (the PROPFIND of the folder) is a 404.
        Mock::given(method("MKCOL"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        (server, client)
    }

    async fn mkcols(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "MKCOL")
            .map(|r| r.url.path().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn a_missing_server_folder_is_created_only_when_asked() {
        let (server, client) = server().await;

        // Adopting: refused, nothing created (a typo in the path must not
        // make an empty folder that the adopted files then look deleted
        // from).
        let err = server_folder(&client, "/Wrok/2026", false, Missing::Refuse)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("isn't on the server"), "{err}");
        // A dry run: noted, nothing created.
        assert!(
            server_folder(&client, "/Wrok/2026", false, Missing::Note)
                .await
                .unwrap()
        );
        // Synced before: an error whatever was asked.
        let err = server_folder(&client, "/Wrok/2026", true, Missing::Create)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("synced before"), "{err}");
        assert!(mkcols(&server).await.is_empty());

        // A first sync creates it.
        assert!(
            !server_folder(&client, "/Work/2026", false, Missing::Create)
                .await
                .unwrap()
        );
        assert_eq!(
            mkcols(&server).await,
            [
                "/remote.php/dav/files/alice/Work",
                "/remote.php/dav/files/alice/Work/2026"
            ]
        );
    }

    struct Adopted {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        journal: Journal,
        rules: IgnoreRules,
        remote: testkit::MemRemote,
    }

    impl Adopted {
        async fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("local");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("a.txt"), "a").unwrap();
            let journal = Journal::open(&tmp.path().join("data/journals/j.db")).unwrap();
            journal
                .write(vec![journal::Op::SetMeta {
                    key: ADOPT_META.into(),
                    value: Some("size and modification time".into()),
                }])
                .await
                .unwrap();
            Self {
                _tmp: tmp,
                root,
                journal,
                rules: IgnoreRules::new("").unwrap(),
                remote: testkit::MemRemote::default(),
            }
        }

        async fn run(&self, dry_run: bool, cancel: &CancellationToken) -> anyhow::Result<()> {
            let folder = Folder {
                root: self.root.clone(),
                journal: &self.journal,
                ignore: &self.rules,
            };
            let args = SyncArgs {
                local: self.root.clone(),
                remote: "/".into(),
                exclude: None,
                yes: false,
                dry_run,
                retry_now: false,
                new_folder_limit: None,
            };
            let mut out = Vec::new();
            run_folder_until(&folder, &self.remote, &args, true, cancel, &mut out).await
        }

        fn adopting(&self) -> bool {
            super::adopting(&self.journal).unwrap()
        }
    }

    #[tokio::test]
    async fn the_adoption_mark_stays_until_a_run_gets_through() {
        let site = Adopted::new().await;
        site.run(true, &CancellationToken::new()).await.unwrap();
        assert!(site.adopting(), "a dry run keeps it");

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(site.run(false, &cancelled).await.is_err());
        assert!(site.adopting(), "an interrupted run keeps it");

        site.run(false, &CancellationToken::new()).await.unwrap();
        assert!(!site.adopting(), "a whole run clears it");
        assert!(site.journal.count().unwrap() > 0);
    }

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
