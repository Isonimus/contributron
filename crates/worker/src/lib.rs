//! Execution-side ownership of an agent task attempt: the worktree it runs in, the record of
//! which worker instance owns it, and the startup pass that reclaims the attempts whose
//! worker is gone.
//!
//! This crate exists as a crate because it is the only code in the workspace that shells out
//! to `git` and reads `/proc`, so the Linux constraint ADR-0024 records stops at this
//! boundary instead of spreading to every consumer of the reactor.
//!
//! Nothing here spawns an agent or talks to a provider. Slice 0027 ships the ownership half
//! of M3 execution; the child process and the Claude Code adapter follow it.

pub mod liveness;
pub mod reconcile;
pub mod worktree;
