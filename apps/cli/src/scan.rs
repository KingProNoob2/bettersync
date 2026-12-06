//! `bsync scan`: run the local scanner on a folder and report what the sync
//! engine would see.

use std::io::Write;
use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use engine::hash::Hasher;
use engine::ignore::IgnoreRules;
use engine::local::{self, Kind, Problem, ScanOptions};
use sync_path::SyncPath;

use crate::format;

pub(crate) struct ScanArgs<'a> {
    pub(crate) dir: &'a Path,
    pub(crate) exclude: Option<&'a Path>,
    pub(crate) list: bool,
    pub(crate) hash: bool,
    pub(crate) threads: Option<usize>,
}

pub(crate) fn run(args: &ScanArgs<'_>, out: &mut impl Write) -> anyhow::Result<()> {
    let user_rules = match args.exclude {
        Some(p) => {
            std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?
        }
        None => String::new(),
    };
    let rules = IgnoreRules::new(&user_rules)?;
    let mut opts = ScanOptions::default();
    if let Some(t) = args.threads {
        opts.threads = t;
    }

    let snap = local::scan(args.dir, &SyncPath::root(), &rules, &opts)?;

    if args.list {
        for e in &snap.entries {
            match e.kind {
                Kind::Dir => writeln!(out, "{:>10}  {}/", "", e.path)?,
                Kind::File => writeln!(out, "{:>10}  {}", format::size(e.size), e.path)?,
            }
        }
    }
    let files = snap.entries.iter().filter(|e| e.kind == Kind::File).count();
    let dirs = snap.entries.len() - files;
    let bytes: u64 = snap.entries.iter().map(|e| e.size).sum();
    let renamed = snap
        .entries
        .iter()
        .filter(|e| e.local_rel.is_some())
        .count();
    writeln!(
        out,
        "{files} files, {dirs} folders, {} in {:.0?} ({} threads)",
        format::size(bytes),
        snap.elapsed,
        opts.threads
    )?;
    let deletable = snap.ignored.iter().filter(|i| i.deletable).count();
    writeln!(
        out,
        "ignored: {} ({deletable} deletable)",
        snap.ignored.len()
    )?;
    if renamed > 0 {
        writeln!(out, "names not in NFC on disk: {renamed}")?;
    }
    match platform::is_case_sensitive(args.dir) {
        Ok(true) => writeln!(out, "file system: case-sensitive")?,
        Ok(false) => writeln!(out, "file system: case-insensitive")?,
        Err(e) => writeln!(out, "file system: case handling unknown ({e})")?,
    }
    if !snap.problems.is_empty() {
        writeln!(out, "problems: {}", snap.problems.len())?;
        for p in &snap.problems {
            writeln!(out, "  {}", describe(p))?;
        }
    }

    if args.hash {
        let hasher = Hasher::new(4)?;
        let started = Instant::now();
        let jobs: Vec<_> = snap
            .entries
            .iter()
            .filter(|e| e.kind == Kind::File)
            .map(|e| hasher.hash(e.local_path(args.dir)))
            .collect();
        let results = futures::executor::block_on(futures::future::join_all(jobs));
        let elapsed = started.elapsed();
        let mut failed = 0;
        for r in results {
            if let Err(e) = r {
                failed += 1;
                writeln!(out, "  hash failed: {e}")?;
            }
        }
        #[allow(clippy::cast_precision_loss)] // display only
        let rate = bytes as f64 / elapsed.as_secs_f64().max(1e-9) / (1024.0 * 1024.0);
        writeln!(
            out,
            "hashed {} files in {elapsed:.2?} ({rate:.0} MiB/s), {failed} failed",
            files - failed.min(files)
        )?;
    }
    Ok(())
}

fn describe(p: &Problem) -> String {
    match p {
        Problem::Unreadable { path, message } => {
            format!("{path}: can't list folder ({message}), contents unknown")
        }
        Problem::Stat { path, message } => format!("{path}: {message}"),
        Problem::InvalidName { parent, error, .. } => format!("in {parent}: {error}"),
        Problem::Symlink { path } => format!("{path}: symbolic link, not synced"),
        Problem::Special { path } => format!("{path}: not a regular file, not synced"),
        Problem::NormalizationClash { path } => {
            format!("{path}: two names that differ only in Unicode normalization, neither synced")
        }
    }
}
