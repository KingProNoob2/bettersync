//! The local scanner: walks a sync folder (or part of it) in parallel and
//! returns a sorted [`Snapshot`] of what's there.
//!
//! - Symlinks are never followed. They, and special files (sockets, FIFOs,
//!   devices), are reported as [`Problem`]s and not synced.
//! - Ignore rules are checked on the raw name before anything else, and an
//!   ignored directory is not entered.
//! - Names are stored NFC-normalized. When the name on disk is not NFC
//!   (typical for files created on Linux by macOS-aware tools, or copied
//!   from old HFS+ volumes) the on-disk path is kept as well.
//! - A directory that can't be read is reported as
//!   [`Problem::Unreadable`]. Its contents are *unknown*, not empty: the
//!   reconciler must never treat them as deleted.

use std::ffi::OsString;
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

pub use journal::Kind;
use sync_path::{PathError, SyncPath};

use crate::ignore::{IgnoreRules, Verdict};

/// One file or directory found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    /// NFC path from the sync root.
    pub path: SyncPath,
    /// File or directory.
    pub kind: Kind,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// Device (Unix) or volume serial number (Windows).
    pub device: u64,
    /// Inode (Unix) or file index (Windows).
    pub inode: u64,
    /// The path relative to the sync root as it is on disk, when it differs
    /// from `path` (some segment isn't NFC on disk).
    pub local_rel: Option<PathBuf>,
}

impl LocalEntry {
    /// Where the entry is on disk.
    pub fn local_path(&self, root: &Path) -> PathBuf {
        match &self.local_rel {
            Some(rel) => root.join(rel),
            None => self.path.to_local(root),
        }
    }
}

/// Where `path` is on disk when a name on the way may not be NFC there
/// (Linux keeps names as they were given; APFS finds either form). A
/// segment not found as written is looked up among its folder's entries by
/// its NFC form; one not found at all is taken as written.
pub fn find_on_disk(root: &Path, path: &SyncPath) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in path.segments() {
        let direct = out.join(&*sync_path::local_name(seg));
        if std::fs::symlink_metadata(&direct).is_ok() {
            out = direct;
            continue;
        }
        let found = std::fs::read_dir(&out).ok().and_then(|list| {
            list.flatten()
                .map(|e| e.file_name())
                .find(|n| SyncPath::root().join_os(n).is_ok_and(|p| p.as_str() == seg))
        });
        out = match found {
            Some(name) => out.join(name),
            None => direct,
        };
    }
    out
}

/// Something the scanner found but can't sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// A directory couldn't be listed. Its contents are unknown.
    Unreadable {
        /// The directory.
        path: SyncPath,
        /// The OS error.
        message: String,
    },
    /// A file couldn't be examined.
    Stat {
        /// The file.
        path: SyncPath,
        /// The OS error.
        message: String,
    },
    /// A name that isn't valid in a sync path (not Unicode, control
    /// characters, …).
    InvalidName {
        /// The directory holding it.
        parent: SyncPath,
        /// The name, lossily converted for display.
        name: String,
        /// What's wrong with it.
        error: PathError,
    },
    /// A symbolic link (or Windows junction). Not followed, not synced.
    Symlink {
        /// The link.
        path: SyncPath,
    },
    /// A socket, FIFO or device file.
    Special {
        /// The file.
        path: SyncPath,
    },
    /// Two names in one directory that are the same after NFC
    /// normalization (only possible on file systems that don't normalize).
    /// Neither is synced.
    NormalizationClash {
        /// The shared NFC path.
        path: SyncPath,
    },
}

impl Problem {
    /// The item, for the user: `/dir/name`.
    pub fn shown_path(&self) -> String {
        match self {
            Problem::InvalidName { parent, name, .. } if parent.is_root() => format!("/{name}"),
            Problem::InvalidName { parent, name, .. } => format!("{parent}/{name}"),
            other => other.path().to_string(),
        }
    }

    /// What's wrong, for the user.
    pub fn describe(&self) -> String {
        match self {
            Problem::Unreadable { message, .. } => {
                format!("this folder couldn't be read: {message}")
            }
            Problem::Stat { message, .. } => format!("this file couldn't be read: {message}"),
            Problem::InvalidName { error, .. } => format!("its name can't be synced: {error}"),
            Problem::Symlink { .. } => "symbolic links aren't synced".to_owned(),
            Problem::Special { .. } => {
                "special files (sockets, pipes, devices) aren't synced".to_owned()
            }
            Problem::NormalizationClash { .. } => {
                "two names here differ only in their Unicode form; neither is synced".to_owned()
            }
        }
    }

    /// The path the problem is about (the parent for invalid names).
    pub fn path(&self) -> &SyncPath {
        match self {
            Problem::Unreadable { path, .. }
            | Problem::Stat { path, .. }
            | Problem::Symlink { path }
            | Problem::Special { path }
            | Problem::NormalizationClash { path } => path,
            Problem::InvalidName { parent, .. } => parent,
        }
    }
}

/// An item skipped by the ignore rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ignored {
    /// The directory holding it.
    pub parent: SyncPath,
    /// Its name, lossily converted if it isn't Unicode.
    pub name: String,
    /// Whether it's a directory.
    pub is_dir: bool,
    /// Whether every pattern that matched was marked deletable.
    pub deletable: bool,
}

/// The result of a scan.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// Everything found below the start directory (not the start directory
    /// itself), sorted by path.
    pub entries: Vec<LocalEntry>,
    /// What couldn't be synced, sorted by path.
    pub problems: Vec<Problem>,
    /// What the ignore rules skipped.
    pub ignored: Vec<Ignored>,
    /// Build output folders skipped ([`crate::build_output`]), also listed
    /// in `ignored` (deletable). Unsorted.
    pub build_output: Vec<SyncPath>,
    /// How long the scan took.
    pub elapsed: Duration,
}

impl Snapshot {
    /// The entry at `path`, by binary search.
    pub fn get(&self, path: &SyncPath) -> Option<&LocalEntry> {
        self.entries
            .binary_search_by(|e| e.path.cmp(path))
            .ok()
            .map(|i| &self.entries[i])
    }

    /// Directories whose contents are unknown because they couldn't be read.
    pub fn unreadable(&self) -> impl Iterator<Item = &SyncPath> {
        self.problems.iter().filter_map(|p| match p {
            Problem::Unreadable { path, .. } => Some(path),
            _ => None,
        })
    }
}

/// The scan couldn't start.
#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    /// The start directory is missing or unreadable. Never treat this as
    /// "everything was deleted".
    #[error("can't read {path}")]
    Root {
        /// The directory.
        path: PathBuf,
        /// The OS error.
        source: io::Error,
    },
    /// The start path exists but isn't a directory.
    #[error("{0} is not a directory")]
    NotADirectory(PathBuf),
    /// The thread pool couldn't be created.
    #[error("starting scanner threads: {0}")]
    Threads(String),
}

/// Scan settings.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Worker threads. Listing directories is latency-bound, so more threads
    /// than cores can help on network and spinning disks.
    pub threads: usize,
    /// How many entries to expect (the journal knows): room for them is
    /// made up front, instead of growing the list by doubling. Only a hint.
    pub expected: usize,
}

impl Default for ScanOptions {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        Self {
            threads: cores.clamp(2, 16),
            expected: 0,
        }
    }
}

/// Modification time of `meta` in nanoseconds since the Unix epoch
/// (negative before 1970, 0 where the file system has none).
pub fn mtime_ns(meta: &Metadata) -> i64 {
    let Ok(t) = meta.modified() else { return 0 };
    let ns = |d: Duration| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => ns(d),
        Err(e) => -ns(e.duration()),
    }
}

/// Scan `start` (a directory below or equal to the sync root) inside the
/// sync folder at `root`.
pub fn scan(
    root: &Path,
    start: &SyncPath,
    rules: &IgnoreRules,
    opts: &ScanOptions,
) -> Result<Snapshot, ScanError> {
    let began = Instant::now();
    // The walker never follows a symbolic link below the start folder; the
    // start folder and the folders on the way to it mustn't be one either,
    // or a targeted scan would list the link's target as the synced
    // folder's contents. Report the link as a full scan would, so the
    // folder is held, and list nothing.
    if let Some(link) = symlink_on_the_way(root, start)
        .map_err(|(path, source)| ScanError::Root { path, source })?
    {
        return Ok(Snapshot {
            problems: vec![Problem::Symlink { path: link }],
            elapsed: began.elapsed(),
            ..Snapshot::default()
        });
    }
    // Inside build output: nothing in it is synced. Report the folder, so
    // it is hidden on every side.
    if let Some(dir) = crate::build_output::containing_on_disk(root, start, true) {
        return Ok(Snapshot {
            build_output: vec![dir],
            elapsed: began.elapsed(),
            ..Snapshot::default()
        });
    }
    let start_local = start.to_local(root);
    let meta = std::fs::metadata(&start_local).map_err(|source| ScanError::Root {
        path: start_local.clone(),
        source,
    })?;
    if !meta.is_dir() {
        return Err(ScanError::NotADirectory(start_local));
    }
    // Make sure the directory can be listed at all before reporting an
    // (empty) result for it.
    std::fs::read_dir(&start_local).map_err(|source| ScanError::Root {
        path: start_local.clone(),
        source,
    })?;

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.threads.max(1))
        .thread_name(|i| format!("scanner-{i}"))
        .build()
        .map_err(|e| ScanError::Threads(e.to_string()))?;
    let out = Collector {
        entries: Mutex::new(Vec::with_capacity(opts.expected)),
        ..Collector::default()
    };
    let walker = Walker {
        root,
        rules,
        out: &out,
    };
    pool.scope(|s| {
        walker.visit(
            s,
            Dir {
                path: start.clone(),
                rel: start_rel(start),
                renamed: false,
            },
        );
    });

    let Collector {
        entries,
        problems,
        ignored,
        build_output,
    } = out;
    let mut entries = entries
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut problems = problems
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ignored = ignored
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let build_output = build_output
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pool.install(|| {
        use rayon::slice::ParallelSliceMut;
        entries.par_sort_unstable_by(|a, b| a.path.cmp(&b.path));
    });
    problems.sort_by(|a, b| a.path().cmp(b.path()));
    Ok(Snapshot {
        entries,
        problems,
        ignored,
        build_output,
        elapsed: began.elapsed(),
    })
}

/// The first folder from the sync root down to `start` (both ends
/// included, the root itself not) that is a symbolic link, by `lstat`. A
/// folder on the way that is missing or can't be examined is an error.
fn symlink_on_the_way(
    root: &Path,
    start: &SyncPath,
) -> Result<Option<SyncPath>, (PathBuf, io::Error)> {
    let mut path = SyncPath::root();
    let mut local = root.to_path_buf();
    for seg in start.segments() {
        // Joining a segment of a valid path can't fail.
        path = path.join(seg).unwrap_or_else(|_| start.clone());
        local.push(seg);
        let meta = std::fs::symlink_metadata(&local).map_err(|e| (local.clone(), e))?;
        if meta.file_type().is_symlink() {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The on-disk relative path of `start`. The engine only starts scans at
/// directories it knows, which it addresses by NFC path; if their on-disk
/// name differs it passes the root instead.
fn start_rel(start: &SyncPath) -> PathBuf {
    start.to_local(Path::new(""))
}

#[derive(Default)]
struct Collector {
    entries: Mutex<Vec<LocalEntry>>,
    problems: Mutex<Vec<Problem>>,
    ignored: Mutex<Vec<Ignored>>,
    build_output: Mutex<Vec<SyncPath>>,
}

fn push_all<T>(target: &Mutex<Vec<T>>, items: Vec<T>) {
    if !items.is_empty() {
        target
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(items);
    }
}

struct Dir {
    path: SyncPath,
    /// On-disk path relative to the root.
    rel: PathBuf,
    /// Whether `rel` differs from `path`.
    renamed: bool,
}

struct Walker<'a> {
    root: &'a Path,
    rules: &'a IgnoreRules,
    out: &'a Collector,
}

/// A directory entry that passed the ignore check.
struct Candidate {
    path: SyncPath,
    os_name: OsString,
    not_nfc: bool,
}

impl<'a> Walker<'a> {
    fn visit<'s>(&'s self, scope: &rayon::Scope<'s>, dir: Dir)
    where
        'a: 's,
    {
        let mut entries = Vec::new();
        let mut problems = Vec::new();
        let mut ignored = Vec::new();
        let mut build_output = Vec::new();
        let mut subdirs = Vec::new();
        // Every name here, ignored or not: build output is told by what's
        // next to it.
        let mut listed: std::collections::HashSet<String> = std::collections::HashSet::new();

        let local = self.root.join(&dir.rel);
        let unreadable = |e: io::Error| Problem::Unreadable {
            path: dir.path.clone(),
            message: e.to_string(),
        };
        let list = match std::fs::read_dir(&local) {
            Ok(list) => list,
            Err(e) => {
                push_all(&self.out.problems, vec![unreadable(e)]);
                return;
            }
        };

        let mut candidates = Vec::new();
        for item in list {
            let item = match item {
                Ok(item) => item,
                Err(e) => {
                    // Listing broke off: what we have is incomplete, so the
                    // directory as a whole counts as unreadable.
                    problems.push(unreadable(e));
                    break;
                }
            };
            let os_name = item.file_name();
            let lossy = os_name.to_string_lossy();
            listed.insert(lossy.clone().into_owned());
            // The file type comes from the directory listing on most
            // systems; fall back to lstat when it doesn't.
            let is_dir = item.file_type().is_ok_and(|t| t.is_dir());
            if let Verdict::Ignore { deletable } = self.rules.check(&dir.path, &lossy, is_dir) {
                ignored.push(Ignored {
                    parent: dir.path.clone(),
                    name: lossy.into_owned(),
                    is_dir,
                    deletable,
                });
                continue;
            }
            match dir.path.join_os(&os_name) {
                Ok(path) => candidates.push(Candidate {
                    path,
                    not_nfc: sync_path::needs_local_name(&os_name),
                    os_name,
                }),
                Err(error) => problems.push(Problem::InvalidName {
                    parent: dir.path.clone(),
                    name: lossy.into_owned(),
                    error,
                }),
            }
        }

        // Two names that normalize to the same path can't both be synced.
        candidates.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut i = 0;
        while i < candidates.len() {
            let mut j = i + 1;
            while j < candidates.len() && candidates[j].path == candidates[i].path {
                j += 1;
            }
            if j - i > 1 {
                problems.push(Problem::NormalizationClash {
                    path: candidates[i].path.clone(),
                });
                i = j;
                continue;
            }
            let c = &candidates[i];
            i = j;

            let child_rel = dir.rel.join(&c.os_name);
            let child_local = self.root.join(&child_rel);
            let meta = match std::fs::symlink_metadata(&child_local) {
                Ok(m) => m,
                // Deleted since it was listed: it's simply not there.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    problems.push(Problem::Stat {
                        path: c.path.clone(),
                        message: e.to_string(),
                    });
                    continue;
                }
            };
            let ft = meta.file_type();
            let kind = if ft.is_symlink() {
                problems.push(Problem::Symlink {
                    path: c.path.clone(),
                });
                continue;
            } else if ft.is_dir() {
                let name = c.path.name();
                if crate::build_output::candidate(name)
                    && (crate::build_output::by_siblings(name, |m| listed.contains(m))
                        || (name == "target" && crate::build_output::has_cache_tag(&child_local)))
                {
                    ignored.push(Ignored {
                        parent: dir.path.clone(),
                        name: name.to_owned(),
                        is_dir: true,
                        deletable: true,
                    });
                    build_output.push(c.path.clone());
                    continue;
                }
                Kind::Dir
            } else if ft.is_file() {
                Kind::File
            } else {
                problems.push(Problem::Special {
                    path: c.path.clone(),
                });
                continue;
            };
            let id = match platform::file_identity(&child_local, &meta) {
                Ok(id) => id,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    problems.push(Problem::Stat {
                        path: c.path.clone(),
                        message: e.to_string(),
                    });
                    continue;
                }
            };
            let renamed = dir.renamed || c.not_nfc;
            entries.push(LocalEntry {
                path: c.path.clone(),
                kind,
                size: if kind == Kind::File { meta.len() } else { 0 },
                mtime_ns: mtime_ns(&meta),
                device: id.device,
                inode: id.inode,
                local_rel: renamed.then(|| child_rel.clone()),
            });
            if kind == Kind::Dir {
                subdirs.push(Dir {
                    path: c.path.clone(),
                    rel: child_rel,
                    renamed,
                });
            }
        }

        push_all(&self.out.entries, entries);
        push_all(&self.out.problems, problems);
        push_all(&self.out.ignored, ignored);
        push_all(&self.out.build_output, build_output);
        for sub in subdirs {
            scope.spawn(move |s| self.visit(s, sub));
        }
    }
}

#[cfg(test)]
mod tests;
