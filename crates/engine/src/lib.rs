//! The sync engine.
//!
//! - Configuration of accounts and folders ([`config`]), and which local
//!   folders may be synced, one process at a time ([`local_folder`]).
//! - The local layer: the parallel scanner ([`local`]), ignore rules
//!   ([`ignore`]) and the hasher pool ([`hash`]).
//! - The server side: the [`remote::Remote`] trait and [`discovery`].
//! - Deciding and doing: the pure [`reconcile`]r and the executor ([`exec`]).
//! - One sync run ([`sync`]), and continuous sync: the watchers ([`watch`])
//!   and the per-folder scheduler ([`runner`]).
//! - Choosing what to sync ([`selective`]), and taking over a folder from
//!   the official client ([`adopt`], [`official_config`]).
//! - Conflicts the user decides: recorded, staged and resolved
//!   ([`conflicts`]).
//! - Every configured folder at once, for the desktop app: the
//!   [`supervisor`] behind an [`EngineHandle`], reaching servers through a
//!   [`backend`].
//!
//! See `docs/ARCHITECTURE.md` and `docs/RECONCILER.md`.

pub mod adopt;
pub mod backend;
pub mod build_output;
pub mod config;
pub mod conflicts;
pub mod discovery;
pub mod exec;
pub mod hash;
pub mod ignore;
pub mod local;
pub mod local_folder;
pub mod official_config;
pub mod reconcile;
pub mod remote;
pub mod runner;
pub mod selective;
pub mod supervisor;
pub mod sync;
pub mod watch;

pub use config::{Account, Config, ConfigError, FolderConfig};
pub use supervisor::{EngineHandle, EngineOptions};
