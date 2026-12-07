//! The sync engine.
//!
//! So far: the account and folder configuration ([`config`]) and the local
//! layer: the parallel scanner ([`local`]), ignore rules ([`ignore`]) and the
//! hasher pool ([`hash`]). The reconciler, the executor, local and remote
//! watchers and the scheduler arrive in Phases 3–5 (see `docs/PLAN.md` §3
//! and `docs/ARCHITECTURE.md`).

pub mod config;
pub mod discovery;
pub mod exec;
pub mod hash;
pub mod ignore;
pub mod local;
pub mod reconcile;
pub mod remote;
pub mod sync;

pub use config::{Account, Config, ConfigError, FolderConfig};
