//! Per-folder SQLite sync journal.
//!
//! The journal stores the *base*: the last state both the local folder and the
//! server agreed on. It lives outside the sync root. See `docs/PLAN.md` §2.
//!
//! Implemented in Phase 2.
