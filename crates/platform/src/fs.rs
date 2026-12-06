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
