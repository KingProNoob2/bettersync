//! `config.toml`: accounts and their sync folders (docs/PLAN.md §2).
//!
//! App passwords are not in here; they live in the OS keychain under the
//! account id (see `platform::secrets`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Errors loading or saving the config.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Reading or writing the file failed.
    #[error("{path}")]
    Io {
        /// The config file.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
    /// The file is not valid config TOML.
    #[error("{path}: {message}")]
    Parse {
        /// The config file.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
}

/// The whole config file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Accounts, in the order they were added. The v1 UI uses one; the
    /// format supports several from the start.
    #[serde(default, rename = "account", skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<Account>,
}

/// One account on one server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Local id (a UUID); also the keychain key of the app password.
    pub id: String,
    /// Server root URL, ending in `/`.
    pub server: String,
    /// Name used to log in.
    pub login_name: String,
    /// User id in DAV paths (may differ from the login name).
    pub user_id: String,
    /// Shown in the UI.
    pub display_name: String,
    /// The server's certificate, trusted by its SHA-256 fingerprint although
    /// the system doesn't trust it (a self-signed certificate, for
    /// example). Only this exact certificate is accepted besides the ones
    /// the system trusts; see [`nc_api::trust_certificate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_certificate: Option<nc_api::Fingerprint>,
    /// Folders synced for this account.
    #[serde(default, rename = "folder", skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<FolderConfig>,
}

impl Account {
    /// Let connections to this account's server accept its trusted
    /// certificate, if it has one. For the whole process.
    pub fn trust_certificate(&self) {
        if let Some(fp) = self.trusted_certificate
            && let Some(host) = nc_api::Url::parse(&self.server)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
        {
            nc_api::trust_certificate(&host, fp);
        }
    }
}

/// One local folder kept in sync with a remote folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderConfig {
    /// Local id; also names the folder's journal.
    pub id: String,
    /// Absolute local path.
    pub local_path: PathBuf,
    /// Remote path relative to the user's root (`/` for everything).
    pub remote_path: String,
    /// Paused by the user.
    #[serde(default)]
    pub paused: bool,
    // Selective sync isn't here: it lives in the folder's journal, so a
    // choice and its effect on the base change together
    // (`engine::selective`).
}

impl Config {
    /// Load `path`; a missing file is an empty config.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        toml::from_str(&text).map_err(|e| ConfigError::Parse {
            path: path.to_owned(),
            message: e.to_string(),
        })
    }

    /// Save atomically: write a temporary file next to it, then rename, so
    /// a crash never leaves a half-written config.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let io = |source| ConfigError::Io {
            path: path.to_owned(),
            source,
        };
        let text = toml::to_string_pretty(self).map_err(|e| ConfigError::Parse {
            path: path.to_owned(),
            message: e.to_string(),
        })?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let tmp = path.with_extension("toml.tmp");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp).map_err(io)?;
            f.write_all(text.as_bytes()).map_err(io)?;
            f.sync_all().map_err(io)?;
        }
        std::fs::rename(&tmp, path).map_err(io)
    }

    /// Read `path` again, change it with `f` and save it, unless `f` fails.
    /// The app and `bsync` both write the file: changing what is on disk,
    /// not a copy read earlier, keeps the other's changes. A lock file next
    /// to it (`config.toml.lock`) makes a second writer wait. Returns the
    /// saved config and what `f` returned.
    pub fn update<T, E: From<ConfigError>>(
        path: &Path,
        f: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<(Self, T), E> {
        let io = |source| ConfigError::Io {
            path: path.to_owned(),
            source,
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let lock = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("toml.lock"))
            .map_err(io)?;
        lock.lock().map_err(io)?;
        let mut config = Self::load(path)?;
        let out = f(&mut config)?;
        config.save(path)?;
        Ok((config, out))
    }

    /// The account with this id.
    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    /// The account for this server and user, if already configured.
    pub fn find_account(&self, server: &str, user_id: &str) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|a| a.server == server && a.user_id == user_id)
    }

    /// Add an account, or replace the one with the same id.
    pub fn upsert_account(&mut self, account: Account) {
        match self.accounts.iter_mut().find(|a| a.id == account.id) {
            Some(existing) => *existing = account,
            None => self.accounts.push(account),
        }
    }

    /// Remove an account; returns it if it existed.
    pub fn remove_account(&mut self, id: &str) -> Option<Account> {
        let i = self.accounts.iter().position(|a| a.id == id)?;
        Some(self.accounts.remove(i))
    }
}

/// A new random account or folder id.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str) -> Account {
        Account {
            id: id.into(),
            server: "https://cloud.example.com/".into(),
            login_name: "erik".into(),
            user_id: "erik".into(),
            display_name: "Erik".into(),
            trusted_certificate: None,
            folders: vec![FolderConfig {
                id: "f1".into(),
                local_path: "/Users/erik/Nextcloud".into(),
                remote_path: "/".into(),
                paused: false,
            }],
        }
    }

    #[test]
    fn round_trip_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg/config.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());

        let mut cfg = Config::default();
        cfg.upsert_account(account("a1"));
        cfg.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[[account]]") && text.contains("[[account.folder]]"),
            "{text}"
        );
        assert_eq!(Config::load(&path).unwrap(), cfg);

        let mut renamed = account("a1");
        renamed.display_name = "E".into();
        cfg.upsert_account(renamed);
        assert_eq!(cfg.accounts.len(), 1);
        assert_eq!(cfg.account("a1").unwrap().display_name, "E");
        assert!(
            cfg.find_account("https://cloud.example.com/", "erik")
                .is_some()
        );
        assert!(cfg.remove_account("a1").is_some());
        assert!(cfg.remove_account("a1").is_none());
    }

    #[test]
    fn updates_keep_what_another_process_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Read by one process, then another saves an account.
        let stale = Config::default();
        let mut other = Config::default();
        other.upsert_account(account("a1"));
        other.save(&path).unwrap();
        let (saved, ()) = Config::update(&path, |c| {
            c.upsert_account(account("a2"));
            Ok::<_, ConfigError>(())
        })
        .unwrap();
        assert!(stale.accounts.is_empty());
        let ids: Vec<&str> = saved.accounts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["a1", "a2"]);
        assert_eq!(Config::load(&path).unwrap(), saved);
        // A change that fails saves nothing.
        let failed = Config::update(&path, |c| {
            c.accounts.clear();
            Err::<(), _>(ConfigError::Parse {
                path: path.clone(),
                message: "no".into(),
            })
        });
        assert!(failed.is_err());
        assert_eq!(Config::load(&path).unwrap(), saved);
    }

    #[test]
    fn parse_errors_name_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[[account]]\nid = 1\n").unwrap();
        let err = Config::load(&path).unwrap_err().to_string();
        assert!(err.contains("config.toml"), "{err}");
    }
}
