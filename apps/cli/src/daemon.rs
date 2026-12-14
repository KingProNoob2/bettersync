//! `bsync daemon LOCAL REMOTE`: keep a folder in sync until Ctrl-C (or
//! SIGTERM), with a line per run that changed something.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use engine::exec::{ExecOptions, FailClass, OpStatus};
use engine::runner::{FolderRunner, RunEnd, RunnerEvent, RunnerOptions};
use engine::sync::{Report, SyncOptions};
use engine::watch::{LocalWatcher, PushWatcher};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::adopt::shell_quote;
use crate::sync::{Missing, adopting, describe_guard, kind_name, prepare};
use crate::{Ctx, format};

pub(crate) struct DaemonArgs {
    pub(crate) local: PathBuf,
    pub(crate) remote: String,
    pub(crate) exclude: Option<PathBuf>,
    pub(crate) yes: bool,
    pub(crate) new_folder_limit: Option<u64>,
}

pub(crate) async fn run(ctx: &Ctx, args: DaemonArgs, out: &mut impl Write) -> anyhow::Result<()> {
    let setup = prepare(
        ctx,
        &args.local,
        &args.remote,
        args.exclude.as_deref(),
        Missing::Create,
    )
    .await?;
    let (tx, rx) = mpsc::unbounded_channel();
    let _watcher = LocalWatcher::start(&setup.root, setup.rules.clone(), tx.clone())?;
    let push = setup.caps.notify_push.as_ref().map(|np| {
        PushWatcher::start(
            np.websocket.clone(),
            setup.client.credentials().clone(),
            tx.clone(),
        )
    });
    writeln!(
        out,
        "Syncing {} with {} ({}). Ctrl-C to stop.",
        setup.root.display(),
        nc_api::client::normalize_path(&args.remote),
        if push.is_some() {
            "server changes via notify_push"
        } else {
            "no notify_push on the server: checking for changes every 30 s"
        }
    )?;
    out.flush()?;

    let cancel = CancellationToken::new();
    {
        let cancel = cancel.clone();
        let stop = crate::sync::stop_signal();
        tokio::spawn(async move {
            stop.await;
            cancel.cancel();
        });
    }
    let opts = RunnerOptions {
        sync: SyncOptions {
            exec: ExecOptions::default(),
            confirmed: args.yes,
            new_folder_limit: args.new_folder_limit,
            // An adoption `bsync adopt` started goes on until a run gets
            // through the whole folder; the runner clears the mark then.
            adopt: adopting(&setup.journal)?,
            conflict_stage: crate::conflicts::stage_dir(&setup.journal),
            ..SyncOptions::default()
        },
        ..RunnerOptions::default()
    };
    let runner = FolderRunner::new(setup.folder(), &setup.remote, opts);
    let advice = guard_advice(&setup.root, &args.remote);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let show = async {
        while let Some(event) = ev_rx.recv().await {
            if let Some(line) = describe(&event) {
                let _ = writeln!(out, "{} UTC  {line}", format::clock(unix_now()));
            }
            if let RunnerEvent::Finished(report) = &event {
                let _ =
                    crate::sync::print_new_large_folders(report, &args.local, &args.remote, out);
            }
            if let RunnerEvent::Guard(g) = &event {
                let plan = engine::reconcile::Plan {
                    guard: Some(g.clone()),
                    ..Default::default()
                };
                let _ = describe_guard(&plan, out);
                let _ = writeln!(out, "{advice}");
            }
            let _ = out.flush();
        }
    };
    let (end, ()) = tokio::join!(runner.run(rx, Some(ev_tx), &cancel), show);
    if let RunEnd::NeedsLogin(m) = end {
        writeln!(out, "The server refused the login: {m}")?;
        writeln!(
            out,
            "Log in again with `bsync login`, then restart the daemon."
        )?;
        return Err(anyhow::anyhow!("the server refused the login"));
    }
    writeln!(out, "Stopped.")?;
    Ok(())
}

/// What to do when a safety check stops the daemon. The daemon holds the
/// folder's lock, so `bsync sync` works only once it is stopped; and
/// `--yes` would turn the checks off for as long as it runs.
fn guard_advice(root: &std::path::Path, remote: &str) -> String {
    format!(
        "Nothing was changed, and the daemon changes nothing while this lasts. If it isn't \
         what you expect (an unmounted drive, say), fix the cause and leave the daemon running. If it \
         is, stop the daemon (Ctrl-C), run `bsync sync {} {}` to see the plan and confirm it \
         once, then start the daemon again.",
        shell_quote(&root.display().to_string()),
        shell_quote(remote)
    )
}

/// A line for the log, or `None` for runs that changed nothing.
fn describe(event: &RunnerEvent) -> Option<String> {
    match event {
        RunnerEvent::Started { .. } | RunnerEvent::Exec(_) => None,
        RunnerEvent::Finished(report) => summary(report),
        RunnerEvent::Failed { error, retry_in } => Some(format!(
            "sync failed: {error}; retrying in {}",
            format::duration(*retry_in)
        )),
        RunnerEvent::Guard(_) => Some("stopped by a safety check:".to_owned()),
        RunnerEvent::Held { why } => Some(format!("waiting to sync: {why}")),
        RunnerEvent::Resumed => Some("syncing again".to_owned()),
    }
}

fn summary(r: &Report) -> Option<String> {
    let o = r.outcome.as_ref()?;
    let mut done: BTreeMap<&str, usize> = BTreeMap::new();
    let mut failed = Vec::new();
    for (planned, status) in r.plan.ops.iter().zip(&o.status) {
        match status {
            OpStatus::Done => *done.entry(kind_name(&planned.op)).or_default() += 1,
            OpStatus::Failed(e) if e.class != FailClass::Changed => failed.push(e.to_string()),
            _ => {}
        }
    }
    let mut parts: Vec<String> = done
        .iter()
        .filter(|(k, _)| **k != "recorded")
        .map(|(k, n)| format!("{n} {k}"))
        .collect();
    if !r.plan.conflicts.is_empty() {
        parts.push(format!(
            "{} conflict(s) left as they are",
            r.plan.conflicts.len()
        ));
    }
    if !failed.is_empty() {
        parts.push(format!("{} failed ({})", failed.len(), failed.join("; ")));
    }
    if let Some(e) = &o.stopped {
        parts.push(format!("stopped: {e}"));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "{} (↑ {}, ↓ {}, {:.1?})",
        parts.join(", "),
        format::size(o.uploaded),
        format::size(o.downloaded),
        r.elapsed
    ))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}
