//! Storing app passwords: the OS keychain, or a plain file for development.
//!
//! The keychain is macOS Keychain, Windows Credential Manager or the Secret
//! Service (GNOME Keyring, KWallet) on Linux. Entries use the service name
//! [`SERVICE`] and the account id as user name.
//!
//! Development builds are not signed, so every rebuild looks like a new app
//! to the macOS Keychain and triggers a password prompt; Linux CI has no
//! Secret Service at all. With `BETTERSYNC_HOME` set (a development home),
//! `BETTERSYNC_SECRETS=file` stores secrets in `<config>/dev-secrets.json`
//! instead, readable only by the user. The variable is ignored without
//! `BETTERSYNC_HOME`, so a real installation always uses the keychain.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::paths::{AppDirs, HOME_ENV};

/// Keychain service name.
pub const SERVICE: &str = "BetterSync";

/// Environment variable selecting the development file store.
pub const SECRETS_ENV: &str = "BETTERSYNC_SECRETS";

/// Errors from the secret store.
#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    /// The OS keychain refused or is unavailable.
    #[error("keychain: {0}")]
    Keychain(String),
    /// Reading or writing the development secrets file failed.
    #[error("secrets file {path}: {message}")]
    File {
        /// The file.
        path: PathBuf,
        /// What went wrong.
        message: String,
    },
}

/// Where secrets are kept.
#[derive(Debug, Clone)]
pub struct Secrets {
    backend: Backend,
}

#[derive(Debug, Clone)]
enum Backend {
    Keychain,
    File(PathBuf),
}

impl Secrets {
    /// The OS keychain, unless a development home asks for the file store.
    pub fn for_dirs(dirs: &AppDirs) -> Self {
        let dev_home = std::env::var_os(HOME_ENV).is_some_and(|v| !v.is_empty());
        let wants_file = std::env::var(SECRETS_ENV).is_ok_and(|v| v == "file");
        if dev_home && wants_file {
            Self::file(dirs.config.join("dev-secrets.json"))
        } else {
            Self::keychain()
        }
    }

    /// The OS keychain.
    pub fn keychain() -> Self {
        Self {
            backend: Backend::Keychain,
        }
    }

    /// A JSON file (development and tests only).
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            backend: Backend::File(path.into()),
        }
    }

    /// Short description for logs and `bsync paths`.
    pub fn describe(&self) -> String {
        match &self.backend {
            Backend::Keychain => "OS keychain".into(),
            Backend::File(p) => format!("development file {}", p.display()),
        }
    }

    /// Read a secret. `Ok(None)` if there is none.
    pub fn get(&self, key: &str) -> Result<Option<String>, SecretsError> {
        match &self.backend {
            Backend::Keychain => match entry(key)?.get_password() {
                Ok(v) => Ok(Some(v)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(SecretsError::Keychain(e.to_string())),
            },
            Backend::File(path) => Ok(read_file(path)?.remove(key)),
        }
    }

    /// Store a secret, replacing any previous one.
    pub fn set(&self, key: &str, secret: &str) -> Result<(), SecretsError> {
        match &self.backend {
            Backend::Keychain => entry(key)?
                .set_password(secret)
                .map_err(|e| SecretsError::Keychain(e.to_string())),
            Backend::File(path) => {
                let mut map = read_file(path)?;
                map.insert(key.to_owned(), secret.to_owned());
                write_file(path, &map)
            }
        }
    }

    /// Remove a secret. Removing one that doesn't exist is not an error.
    pub fn delete(&self, key: &str) -> Result<(), SecretsError> {
        match &self.backend {
            Backend::Keychain => match entry(key)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(SecretsError::Keychain(e.to_string())),
            },
            Backend::File(path) => {
                let mut map = read_file(path)?;
                if map.remove(key).is_some() {
                    write_file(path, &map)?;
                }
                Ok(())
            }
        }
    }
}

fn entry(key: &str) -> Result<keyring::Entry, SecretsError> {
    keyring::Entry::new(SERVICE, key).map_err(|e| SecretsError::Keychain(e.to_string()))
}

fn file_err(path: &Path, e: impl std::fmt::Display) -> SecretsError {
    SecretsError::File {
        path: path.to_owned(),
        message: e.to_string(),
    }
}

fn read_file(path: &Path) -> Result<BTreeMap<String, String>, SecretsError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| file_err(path, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(file_err(path, e)),
    }
}

fn write_file(path: &Path, map: &BTreeMap<String, String>) -> Result<(), SecretsError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| file_err(path, e))?;
    }
    let json = serde_json::to_vec_pretty(map).map_err(|e| file_err(path, e))?;
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    {
        use std::io::Write;
        let mut f = opts.open(&tmp).map_err(|e| file_err(path, e))?;
        f.write_all(&json).map_err(|e| file_err(path, e))?;
        f.sync_all().map_err(|e| file_err(path, e))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| file_err(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_store_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let s = Secrets::file(dir.path().join("sub/dev-secrets.json"));
        assert_eq!(s.get("a1").unwrap(), None);
        s.set("a1", "pw1").unwrap();
        s.set("a2", "pw2").unwrap();
        s.set("a1", "pw1b").unwrap();
        assert_eq!(s.get("a1").unwrap().as_deref(), Some("pw1b"));
        s.delete("a1").unwrap();
        s.delete("a1").unwrap();
        assert_eq!(s.get("a1").unwrap(), None);
        assert_eq!(s.get("a2").unwrap().as_deref(), Some("pw2"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("sub/dev-secrets.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
