//! The sync engine.
//!
//! Discovery, the pure reconciler, the executor, local and remote watchers,
//! and the scheduler arrive in Phases 3–5 (see `docs/PLAN.md` §3 and
//! `docs/ARCHITECTURE.md`). For now the crate holds the account and folder
//! configuration ([`config`]).

pub mod config;

pub use config::{Account, Config, ConfigError, FolderConfig};
