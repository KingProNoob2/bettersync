//! OS-specific helpers behind small, testable APIs.
//!
//! Application directories ([`paths`]), logging ([`logging`]) and the
//! secret store for app passwords ([`secrets`]). Trash, filesystem probes
//! and power/network events follow in later phases.

pub mod logging;
pub mod paths;
pub mod secrets;

pub use logging::{LogGuard, LogOptions, LoggingError};
pub use paths::{AppDirs, AppDirsError};
pub use secrets::{Secrets, SecretsError};
