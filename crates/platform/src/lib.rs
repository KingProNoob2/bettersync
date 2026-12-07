//! OS-specific helpers behind small, testable APIs.
//!
//! Application directories ([`paths`]), logging ([`logging`]), the secret
//! store for app passwords ([`secrets`]) and filesystem helpers ([`fs`]):
//! file identities, the case-sensitivity probe and the trash. Power and
//! network events follow in later phases.

pub mod fs;
pub mod logging;
pub mod paths;
pub mod secrets;

pub use fs::{
    FileIdentity, TrashError, file_identity, is_case_sensitive, move_to_trash, rename_noreplace,
};
pub use logging::{LogGuard, LogOptions, LoggingError};
pub use paths::{AppDirs, AppDirsError};
pub use secrets::{Secrets, SecretsError};
