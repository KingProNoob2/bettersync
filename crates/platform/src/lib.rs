//! OS-specific helpers behind small, testable APIs.
//!
//! Application directories ([`paths`]), logging ([`logging`]), the secret
//! store for app passwords ([`secrets`]) and filesystem helpers ([`fs`]):
//! file identities, the case-sensitivity probe and the trash. Waking from
//! sleep and network changes ([`events`]). The official Nextcloud client:
//! whether it runs, where its config is ([`official`]). The computer's name
//! ([`device`]). One running app per user ([`instance`]), and starting it at
//! login ([`autostart`]). The licenses every copy carries ([`licenses`]).

pub mod autostart;
pub mod device;
pub mod events;
pub mod fs;
pub mod instance;
pub mod licenses;
pub mod logging;
pub mod official;
pub mod paths;
pub mod power;
pub mod secrets;

pub use device::device_name;
pub use events::{SystemEvent, SystemWatch};
pub use fs::{
    FileIdentity, TrashError, file_identity, is_case_sensitive, move_to_trash, rename_noreplace,
};
pub use logging::{LogGuard, LogOptions, LoggingError};
pub use official::{official_client_running, official_config_candidates};
pub use paths::{AppDirs, AppDirsError};
pub use secrets::{Secrets, SecretsError};
