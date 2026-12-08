//! Checks on a local folder before it is synced, and the lock that keeps
//! two BetterSync processes (the app, `bsync`) from syncing one folder at
//! the same time.
//!
//! Folders are compared by their canonical path: symlinks and `..`
//! resolved, and on a case-insensitive disk `~/nextcloud` is the same
//! folder as `~/Nextcloud`.

use std::fs::File;
use std::path::{Component, Path, PathBuf};

use sha1::{Digest, Sha1};

/// What [`FolderLock`] says when another process holds the lock.
pub const BUSY: &str = "another BetterSync process is syncing this folder (the app, or a `bsync` \
                        command); it is tried again when that is done";

/// `path` made absolute, with symlinks and `.`/`..` resolved as far as the
/// folders exist. The part that doesn't exist yet is added as written.
pub fn canonical(path: &Path) -> PathBuf {
    // Not `Path::canonicalize`: on Windows that gives `\\?\C:\...`.
    if let Ok(c) = dunce::canonicalize(path) {
        return c;
    }
    let path = lexical(&std::path::absolute(path).unwrap_or_else(|_| path.to_owned()));
    let mut base = path.as_path();
    let mut missing = Vec::new();
    loop {
        if let Ok(mut c) = dunce::canonicalize(base) {
            for name in missing.iter().rev() {
                c.push(name);
            }
            return c;
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                base = parent;
            }
            _ => return path,
        }
    }
}

/// `.` and `..` taken out, without looking at the disk.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Why `path` can't be a sync folder, or its canonical path.
///
/// Refused: a path that isn't absolute; the root of a disk; the home folder
/// and the folders around it; a folder inside or around one of `own`
/// (BetterSync's own data, settings and logs: syncing them would sync the
/// journals while they are written, forever); and a folder inside or
/// around one of `synced`.
pub fn check(path: &Path, synced: &[PathBuf], own: &[PathBuf]) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("the local folder must be an absolute path".into());
    }
    let shown = path.display();
    let c = canonical(path);
    if c.parent().is_none() {
        return Err(format!(
            "{shown} is a whole disk; choose a folder on it instead"
        ));
    }
    if let Some(home) = std::env::home_dir().filter(|h| h.is_absolute()) {
        let home = canonical(&home);
        if contains(&c, &home) {
            return Err(format!(
                "{shown} is your home folder or holds it; choose a folder inside it instead, \
                 like {}",
                home.join("Nextcloud").display()
            ));
        }
    }
    for dir in own {
        let dir = canonical(dir);
        if overlapping(&c, &dir) {
            return Err(format!(
                "{shown} is inside or around BetterSync's own files ({}); choose another folder",
                dir.display()
            ));
        }
    }
    for dir in synced {
        if overlapping(&c, &canonical(dir)) {
            return Err(format!(
                "{shown} is synced already, or inside or around a synced folder ({})",
                dir.display()
            ));
        }
    }
    Ok(c)
}

/// `a` is `b` or inside it, or the other way round. Both canonical.
pub fn overlapping(a: &Path, b: &Path) -> bool {
    contains(a, b) || contains(b, a)
}

/// `inner` is `outer` or inside it. Both canonical. Names that differ only
/// in case count as the same where the disk says they are.
fn contains(outer: &Path, inner: &Path) -> bool {
    if inner.starts_with(outer) {
        return true;
    }
    let n = outer.components().count();
    if inner.components().count() < n {
        return false;
    }
    let prefix: PathBuf = inner.components().take(n).collect();
    let folded = |p: &Path| p.to_string_lossy().to_lowercase();
    folded(&prefix) == folded(outer) && same_folder(&prefix, outer)
}

/// Two paths that differ only in case name the same folder: both exist and
/// are one folder (a case-insensitive disk). If neither exists, nobody can
/// tell, so they count as the same. If only one exists, the disk tells
/// case apart.
fn same_folder(a: &Path, b: &Path) -> bool {
    let id = |p: &Path| {
        let meta = std::fs::metadata(p).ok()?;
        platform::file_identity(p, &meta).ok()
    };
    match (id(a), id(b)) {
        (Some(x), Some(y)) => x == y,
        (None, None) => true,
        _ => false,
    }
}

/// An OS file lock on one local folder, held while it is synced. It lives
/// in `<data_dir>/locks/`, named by a hash of the folder's canonical path
/// (folded to lower case, so case variants on case-insensitive disks share
/// one). Released when dropped, or when the process ends.
#[derive(Debug)]
pub struct FolderLock {
    _file: File,
}

impl FolderLock {
    /// Take the lock on `folder`, or `None` if someone holds it: another
    /// process, or another open lock in this one.
    pub fn try_acquire(data_dir: &Path, folder: &Path) -> std::io::Result<Option<Self>> {
        let key = canonical(folder).to_string_lossy().to_lowercase();
        let name = hex::encode(&Sha1::digest(key.as_bytes())[..8]);
        let dir = data_dir.join("locks");
        std::fs::create_dir_all(&dir)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(format!("{name}.lock")))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_paths_resolve_dots_and_missing_parts() {
        let tmp = tempfile::tempdir().unwrap();
        let real = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(real.join("a")).unwrap();
        assert_eq!(canonical(&tmp.path().join("a")), real.join("a"));
        assert_eq!(
            canonical(&tmp.path().join("a/../b/c")),
            real.join("b").join("c")
        );
        assert_eq!(canonical(&tmp.path().join("new/x")), real.join("new/x"));
    }

    #[test]
    fn unsafe_and_overlapping_folders_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        let data = t.join("data");
        std::fs::create_dir_all(t.join("Sync")).unwrap();
        let synced = vec![t.join("Sync")];
        let own = vec![data.clone()];
        let refused = |p: PathBuf| check(&p, &synced, &own).unwrap_err();

        assert!(refused("relative".into()).contains("absolute"));
        // `/`, or `C:\` on Windows.
        let disk = t.ancestors().last().unwrap().to_owned();
        assert!(refused(disk).contains("whole disk"));
        if let Some(home) = std::env::home_dir() {
            assert!(refused(home.clone()).contains("home folder"));
            if let Some(parent) = home.parent().filter(|p| p.parent().is_some()) {
                assert!(refused(parent.to_owned()).contains("home folder"));
            }
        }
        // BetterSync's data, and folders around it.
        assert!(refused(t.to_owned()).contains("own files"));
        assert!(refused(data.join("journals")).contains("own files"));
        // Synced already: inside, around, through `..` or a symlink.
        let other = t.join("other");
        std::fs::create_dir(&other).unwrap();
        assert!(refused(t.join("Sync/inner")).contains("synced already"));
        assert!(refused(t.join("other/../Sync")).contains("synced already"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(t.join("Sync"), t.join("link")).unwrap();
            assert!(refused(t.join("link")).contains("synced already"));
        }
        assert!(check(&other, &synced, &own).is_ok());
        assert!(check(&t.join("not-yet"), &synced, &own).is_ok());

        // Another case: the same folder where the disk ignores case.
        let variant = t.join("sync");
        let insensitive = variant.exists();
        assert_eq!(
            check(&variant, &synced, &own).is_err(),
            insensitive,
            "case-insensitive disk: {insensitive}"
        );
    }

    #[test]
    fn a_folder_is_locked_once() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let folder = tmp.path().join("Folder");
        let first = FolderLock::try_acquire(&data, &folder).unwrap();
        assert!(first.is_some());
        // The same folder by another path, and (folded) another case.
        assert!(
            FolderLock::try_acquire(&data, &tmp.path().join("x/../Folder"))
                .unwrap()
                .is_none()
        );
        assert!(
            FolderLock::try_acquire(&data, &tmp.path().join("folder"))
                .unwrap()
                .is_none()
        );
        assert!(
            FolderLock::try_acquire(&data, &tmp.path().join("other"))
                .unwrap()
                .is_some()
        );
        drop(first);
        // A process another test starts just then holds the lock until it
        // runs its program (the file is closed on exec): allow for that.
        let again = (0..100).any(|_| {
            let got = FolderLock::try_acquire(&data, &folder).unwrap().is_some();
            if !got {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            got
        });
        assert!(again);
    }
}
