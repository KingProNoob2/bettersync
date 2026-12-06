//! OS-specific helpers behind small, testable APIs.
//!
//! Phase 0 provides application directories ([`paths`]) and logging
//! ([`logging`]). Keychain, trash, filesystem probes and power/network events
//! follow in later phases.

pub mod logging;
pub mod paths;

pub use logging::{LogGuard, LogOptions, LoggingError};
pub use paths::{AppDirs, AppDirsError};
