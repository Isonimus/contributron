//! The Contributron worker: the one crate that shells out to `git` and reads `/proc`.
//!
//! Linux-only. ADR-0024 records why and how; `src/liveness.rs` guards the build.

pub mod execute;
pub mod liveness;
pub mod reconcile;
pub mod worktree;
