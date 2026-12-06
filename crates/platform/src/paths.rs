//! Where BetterSync keeps its config, data, logs and cache.
//!
//! By default these follow each OS's conventions (via the `directories`
//! crate). Setting the `BETTERSYNC_HOME` environment variable puts everything
//! under one directory instead, which keeps development, tests and a second
//! instance away from the real installation.

use std::path::{Path, PathBuf};

/// Environment variable that overrides all application directories.
pub const HOME_ENV: &str = "BETTERSYNC_HOME";

// Reverse-DNS parts. Keep in sync with the bundle identifier used for packaging.
// TODO(Q5): revisit once the project name and domain are settled.
const QUALIFIER: &str = "dev";
const ORGANIZATION: &str = "bettersync";
const APPLICATION: &str = "BetterSync";

/// The application's directories. Nothing is created until [`AppDirs::ensure`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppDirs {
    /// `config.toml` lives here.
    pub config: PathBuf,
    /// Journals, conflict staging and other state.
    pub data: PathBuf,
    /// Rolling log files.
    pub logs: PathBuf,
    /// Disposable cache (safe to delete at any time).
    pub cache: PathBuf,
}

/// Errors from resolving or creating directories.
#[derive(Debug, thiserror::Error)]
pub enum AppDirsError {
    /// The OS did not report a home directory.
    #[error("could not determine the user's home directory")]
    NoHome,
    /// Creating a directory failed.
    #[error("could not create {path}: {source}")]
    Create {
        /// The directory that could not be created.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },
}

impl AppDirs {
    /// Resolve the directories: under `$BETTERSYNC_HOME` if set and non-empty,
    /// otherwise the OS defaults.
    pub fn resolve() -> Result<Self, AppDirsError> {
        match std::env::var_os(HOME_ENV) {
            Some(root) if !root.is_empty() => Ok(Self::under_root(root)),
            _ => Self::os_default(),
        }
    }

    /// The OS-default locations, for example on macOS
    /// `~/Library/Application Support/dev.bettersync.BetterSync`.
    pub fn os_default() -> Result<Self, AppDirsError> {
        let dirs = directories::ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
            .ok_or(AppDirsError::NoHome)?;
        Ok(Self {
            config: dirs.config_dir().to_path_buf(),
            data: dirs.data_local_dir().to_path_buf(),
            logs: dirs.data_local_dir().join("logs"),
            cache: dirs.cache_dir().to_path_buf(),
        })
    }

    /// Everything under a single root directory.
    pub fn under_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self {
            config: root.join("config"),
            data: root.join("data"),
            logs: root.join("logs"),
            cache: root.join("cache"),
        }
    }

    /// Path of the main configuration file.
    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }

    /// Create all directories if they do not exist yet.
    pub fn ensure(&self) -> Result<(), AppDirsError> {
        for path in [&self.config, &self.data, &self.logs, &self.cache] {
            std::fs::create_dir_all(path).map_err(|source| AppDirsError::Create {
                path: path.clone(),
                source,
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_root_puts_everything_below_root() {
        let dirs = AppDirs::under_root("/tmp/bs");
        for p in [&dirs.config, &dirs.data, &dirs.logs, &dirs.cache] {
            assert!(p.starts_with("/tmp/bs"), "{}", p.display());
        }
        assert_eq!(dirs.config_file(), Path::new("/tmp/bs/config/config.toml"));
    }

    #[test]
    fn os_default_dirs_are_distinct_and_absolute() {
        let dirs = AppDirs::os_default().expect("home directory");
        for p in [&dirs.config, &dirs.data, &dirs.logs, &dirs.cache] {
            assert!(p.is_absolute(), "{}", p.display());
        }
        assert_ne!(dirs.data, dirs.logs);
    }

    #[test]
    fn ensure_creates_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::under_root(tmp.path().join("home"));
        dirs.ensure().unwrap();
        for p in [&dirs.config, &dirs.data, &dirs.logs, &dirs.cache] {
            assert!(p.is_dir(), "{}", p.display());
        }
    }
}
