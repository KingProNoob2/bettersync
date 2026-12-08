//! Filesystem helpers the sync engine needs from the OS: stable file
//! identities (for move detection), a case-sensitivity probe per volume,
//! and moving files to the trash.

use std::fs::Metadata;
use std::io;
use std::path::Path;

/// Identifies a file on its volume, independent of its path, so a file
/// moved between scans can be recognised. On Unix this is the device and
/// inode number. On Windows it is the volume serial number and the NTFS/ReFS
/// file index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    /// Device (Unix) or volume serial number (Windows).
    pub device: u64,
    /// Inode (Unix) or file index (Windows).
    pub inode: u64,
}

/// The identity of the file at `path`, whose metadata (from
/// `symlink_metadata`) the caller already has. On Unix the metadata holds
/// everything and no further system call is made. On Windows the file is
/// opened briefly to ask for its index.
#[cfg(unix)]
pub fn file_identity(_path: &Path, meta: &Metadata) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Ok(FileIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    })
}

/// The identity of the file at `path`, whose metadata (from
/// `symlink_metadata`) the caller already has. On Unix the metadata holds
/// everything and no further system call is made. On Windows the file is
/// opened briefly to ask for its index.
#[cfg(windows)]
pub fn file_identity(path: &Path, _meta: &Metadata) -> io::Result<FileIdentity> {
    Ok(match file_id::get_file_id(path)? {
        file_id::FileId::Inode {
            device_id,
            inode_number,
        } => FileIdentity {
            device: device_id,
            inode: inode_number,
        },
        file_id::FileId::LowRes {
            volume_serial_number,
            file_index,
        } => FileIdentity {
            device: u64::from(volume_serial_number),
            inode: file_index,
        },
        // NTFS ids fit in 64 bits; ReFS ids may not, so fold the halves.
        file_id::FileId::HighRes {
            volume_serial_number,
            file_id,
        } => FileIdentity {
            device: volume_serial_number,
            #[allow(clippy::cast_possible_truncation)]
            inode: (file_id as u64) ^ ((file_id >> 64) as u64),
        },
    })
}

/// Name prefix of the probe file. It starts with `.~bsync-`, which the
/// built-in ignore rules skip, so a probe left behind by a crash is never
/// synced.
pub const CASE_PROBE_PREFIX: &str = ".~bsync-case-probe-";

/// Whether the file system holding `dir` tells names apart that differ only
/// in case. Creates a short-lived probe file in `dir` (which must be
/// writable) and looks it up under a different case.
///
/// The answer is per volume, not per OS: macOS volumes can be formatted
/// case-sensitive, Linux can mount case-insensitive file systems, and
/// Windows can make single directories case-sensitive.
pub fn is_case_sensitive(dir: &Path) -> io::Result<bool> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let name = format!("{CASE_PROBE_PREFIX}{}-{nanos:x}-Ab", std::process::id());
    let probe = dir.join(&name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    let other = dir.join(name.to_lowercase());
    let result = match std::fs::symlink_metadata(&other) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    };
    let removed = std::fs::remove_file(&probe);
    let sensitive = result?;
    removed?;
    Ok(sensitive)
}

/// Rename `from` to `to`, failing with [`io::ErrorKind::AlreadyExists`] if
/// something is at `to`. Unlike [`std::fs::rename`], a file that appeared at
/// the target since it was checked is never replaced.
///
/// Atomic on macOS (`renamex_np` with `RENAME_EXCL`) and Linux (`renameat2`
/// with `RENAME_NOREPLACE`, where the file system supports it). Elsewhere,
/// and on file systems without support, the target is checked first, which
/// leaves a short window.
///
/// A rename that only changes the case of a name on a case-insensitive
/// volume is allowed: the "existing" target is the source itself.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    match rename_excl(from, to) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && same_file(from, to)? => {
            std::fs::rename(from, to)
        }
        other => other,
    }
}

fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    let ma = std::fs::symlink_metadata(a)?;
    let mb = std::fs::symlink_metadata(b)?;
    Ok(file_identity(a, &ma)? == file_identity(b, &mb)?)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn rename_excl(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let f = CString::new(from.as_os_str().as_bytes())?;
    let t = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both pointers are valid NUL-terminated strings that outlive
    // the call.
    let r = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // Volumes without exclusive rename (exFAT, FAT, some network volumes)
    // say ENOTSUP: check, then rename.
    if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL)) {
        return rename_checked(from, to);
    }
    Err(e)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn rename_excl(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let f = CString::new(from.as_os_str().as_bytes())?;
    let t = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both pointers are valid NUL-terminated strings that outlive
    // the call; AT_FDCWD makes them relative to the working directory.
    let r = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // Not supported by this file system (or kernel): check, then rename.
    if matches!(
        e.raw_os_error(),
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
    ) {
        return rename_checked(from, to);
    }
    Err(e)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn rename_excl(from: &Path, to: &Path) -> io::Result<()> {
    rename_checked(from, to)
}

fn rename_checked(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists", to.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::rename(from, to),
        Err(e) => Err(e),
    }
}

/// Moving a file to the trash failed.
#[derive(Debug, thiserror::Error)]
#[error("could not move {path} to the trash: {message}")]
pub struct TrashError {
    /// The file or folder.
    pub path: std::path::PathBuf,
    /// What the OS said.
    pub message: String,
}

/// Move a file or folder to the user's trash (macOS Trash, Windows Recycle
/// Bin, freedesktop trash on Linux), so a deletion that arrives from the
/// server can be undone locally.
///
/// On macOS this uses `NSFileManager` rather than asking Finder: no
/// automation permission prompt and no sound, at the cost of Finder's "Put
/// Back" not always being offered.
///
/// Callers should fall back to deleting when this fails: some volumes
/// (network shares, removable drives on Linux) have no trash.
pub fn move_to_trash(path: &Path) -> Result<(), TrashError> {
    #[allow(unused_mut)]
    let mut ctx = trash::TrashContext::default();
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        ctx.set_delete_method(DeleteMethod::NsFileManager);
    }
    ctx.delete(path).map_err(|e| TrashError {
        path: path.to_owned(),
        message: e.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_follows_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, b"x").unwrap();
        let before = file_identity(&a, &std::fs::symlink_metadata(&a).unwrap()).unwrap();
        let b = dir.path().join("b.txt");
        std::fs::rename(&a, &b).unwrap();
        let after = file_identity(&b, &std::fs::symlink_metadata(&b).unwrap()).unwrap();
        assert_eq!(before, after);
        std::fs::write(&a, b"y").unwrap();
        let other = file_identity(&a, &std::fs::symlink_metadata(&a).unwrap()).unwrap();
        assert_ne!(before, other);
    }

    #[test]
    fn rename_noreplace_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let err = rename_noreplace(&a, &b).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&b).unwrap(), b"b");
        let c = dir.path().join("c");
        rename_noreplace(&a, &c).unwrap();
        assert_eq!(std::fs::read(&c).unwrap(), b"a");
        // A directory too.
        let d = dir.path().join("d");
        std::fs::create_dir(&d).unwrap();
        assert!(rename_noreplace(&d, &b).is_err());
        rename_noreplace(&d, &dir.path().join("e")).unwrap();
    }

    #[test]
    fn rename_noreplace_allows_a_case_change() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("readme");
        std::fs::write(&a, b"x").unwrap();
        rename_noreplace(&a, &dir.path().join("README")).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["README"]);
    }

    #[test]
    fn case_probe_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let sensitive = is_case_sensitive(dir.path()).unwrap();
        // Default volumes: APFS and NTFS ignore case, Linux file systems don't.
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            assert!(!sensitive);
        } else if cfg!(target_os = "linux") {
            assert!(sensitive);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn case_probe_needs_a_writable_dir() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_case_sensitive(&dir.path().join("missing")).is_err());
    }
}
