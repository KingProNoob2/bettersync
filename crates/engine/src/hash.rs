//! Content checksums of local files, computed on a small thread pool so the
//! async side never blocks on disk reads.
//!
//! A checksum is only trusted if the file didn't change while it was read:
//! size and modification time are compared before and after, and a file
//! that changed gives [`HashError::Changed`] (the caller tries again later).

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::channel::oneshot;
use sha1::{Digest, Sha1};

use crate::local::mtime_ns;

/// A file's checksum and the state it was computed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hashed {
    /// `SHA1:<lowercase hex>`, the form Nextcloud stores in `oc:checksums`.
    pub checksum: String,
    /// Size in bytes when hashed.
    pub size: u64,
    /// Modification time when hashed, nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
}

/// Hashing failed.
#[derive(Debug, thiserror::Error)]
pub enum HashError {
    /// The file couldn't be opened or read.
    #[error("reading {path}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The OS error.
        source: io::Error,
    },
    /// The file was written to while it was read.
    #[error("{path} changed while it was hashed")]
    Changed {
        /// The file.
        path: PathBuf,
    },
    /// The hasher was shut down before the job ran.
    #[error("the hasher stopped")]
    Stopped,
}

const BUF_SIZE: usize = 256 * 1024;

/// Hash one file on the calling thread.
pub fn hash_file(path: &Path) -> Result<Hashed, HashError> {
    let io_err = |source| HashError::Io {
        path: path.to_owned(),
        source,
    };
    let mut file = File::open(path).map_err(io_err)?;
    let before = file.metadata().map_err(io_err)?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; BUF_SIZE];
    let mut read = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_err(e)),
        };
        hasher.update(&buf[..n]);
        read += n as u64;
    }
    // Compare by path, not the open handle: a save that replaces the file
    // (write temp, rename over) leaves the handle on the old content.
    let after = std::fs::metadata(path).map_err(io_err)?;
    let unchanged = read == before.len()
        && after.len() == before.len()
        && mtime_ns(&after) == mtime_ns(&before)
        && same_file(&before, &after);
    if !unchanged {
        return Err(HashError::Changed {
            path: path.to_owned(),
        });
    }
    Ok(Hashed {
        checksum: format!("SHA1:{}", hex::encode(hasher.finalize())),
        size: read,
        mtime_ns: mtime_ns(&before),
    })
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    // Size and mtime already differ for nearly every replacement; a file
    // index check would need another open on Windows.
    true
}

/// A pool of hashing threads. Cloning shares the pool.
#[derive(Clone)]
pub struct Hasher {
    pool: Arc<rayon::ThreadPool>,
}

impl std::fmt::Debug for Hasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hasher")
            .field("threads", &self.pool.current_num_threads())
            .finish()
    }
}

impl Hasher {
    /// A pool with `threads` threads (at least one). Hashing is mostly
    /// disk-bound, so a few threads are enough.
    pub fn new(threads: usize) -> io::Result<Self> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.max(1))
            .thread_name(|i| format!("hasher-{i}"))
            .build()
            .map_err(io::Error::other)?;
        Ok(Self {
            pool: Arc::new(pool),
        })
    }

    /// Hash `path` on the pool. The future resolves when it's done.
    pub fn hash(
        &self,
        path: PathBuf,
    ) -> impl Future<Output = Result<Hashed, HashError>> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        self.pool.spawn(move || {
            let _ = tx.send(hash_file(&path));
        });
        async move { rx.await.unwrap_or(Err(HashError::Stopped)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::write(&empty, b"").unwrap();
        let h = hash_file(&empty).unwrap();
        assert_eq!(h.checksum, "SHA1:da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(h.size, 0);

        // Larger than the buffer, so it's read in several pieces.
        let big = dir.path().join("big");
        let data: Vec<u8> = (0..BUF_SIZE * 3 + 17).map(|i| (i % 251) as u8).collect();
        std::fs::write(&big, &data).unwrap();
        let h = hash_file(&big).unwrap();
        assert_eq!(
            h.checksum,
            format!("SHA1:{}", hex::encode(Sha1::digest(&data)))
        );
        assert_eq!(h.size, data.len() as u64);
    }

    #[test]
    fn missing_file_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            hash_file(&dir.path().join("nope")),
            Err(HashError::Io { .. })
        ));
    }

    #[test]
    fn pool_hashes_in_parallel() {
        let dir = tempfile::tempdir().unwrap();
        let hasher = Hasher::new(4).unwrap();
        let jobs: Vec<_> = (0..32)
            .map(|i| {
                let p = dir.path().join(format!("f{i}"));
                std::fs::write(&p, format!("file {i}")).unwrap();
                hasher.hash(p)
            })
            .collect();
        let results = futures::executor::block_on(futures::future::join_all(jobs));
        for (i, r) in results.into_iter().enumerate() {
            let expected = hex::encode(Sha1::digest(format!("file {i}").as_bytes()));
            assert_eq!(r.unwrap().checksum, format!("SHA1:{expected}"));
        }
    }
}
