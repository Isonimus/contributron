//! The agent task contract and its lifecycle (ADR-0023, slice 0025).
//!
//! A task is a bounded question put to an agent: a description, the commit it is asked
//! about, the capabilities it is permitted to use, and the limits it runs under. Nothing in
//! this module knows what an agent *is*, which is founding principle 4: the contract and the
//! state machine hold for any adapter.
//!
//! Two properties are enforced by the types rather than by review:
//!
//! - **Identity is derived, never asserted.** [`TaskId`] has no constructor from an arbitrary
//!   string. Two dispatches from the same observed event for the same agent are the same
//!   task, which is what keeps the reactor's retry behaviour from spawning a second agent on
//!   the same pull request (ADR-0023 force 2).
//! - **A `Running` task names the worker that owns it.** The liveness record is a field of
//!   the [`TaskState::Running`] variant, not three optional fields on the task, so a running
//!   task without a pid, start-time and boot id cannot be expressed (standing invariant 12).
//!
//! The transitions are declared once, in [`LEGAL_TRANSITIONS`], and checked against that
//! array. An illegal transition is an error returned to the caller, never a silently ignored
//! no-op (standing invariant 3).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use crate::actor::{AgentId, Attribution, ExecutingAgent};
use crate::digest;
use crate::event::EventId;
use crate::pull_request::PullRequestNumber;

/// A field that must carry a value carried none.
///
/// One shared error for the blank-value case, naming which field was blank, following the
/// shape [`crate::actor::EmptyId`] uses for the three identity newtypes. Three parallel
/// zero-variant structs would say the same thing three times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{field} must not be empty")]
pub struct BlankTaskField {
    /// A short name for the field (`"task description"`, `"repository owner"`).
    pub field: &'static str,
}

/// The identity of a task, derived from the observation and the agent it was dispatched for.
///
/// Opaque, and constructible only by [`TaskId::derive`] or by [`TaskId::from_stored`] against
/// a well-formed digest. There is deliberately no constructor from an arbitrary string: an
/// identity a caller can assert is one a caller can get wrong, and idempotent dispatch is the
/// property this type exists for.
/// `Deserialize` is deliberately **not** derived: a derived one would build this value without
/// its constructor and so without its check, which is the whole guarantee the type exists for.
/// A future caller that genuinely needs to read one from JSON adds `#[serde(try_from = ...)]`
/// routing through the constructor, never the bare derive (found by the 2026-11-25 adversarial
/// review of slice 0025).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct TaskId(String);

/// The number of lowercase hex characters in a SHA-256 digest.
const DIGEST_HEX_LEN: usize = 64;

impl TaskId {
    /// Derives the identity of the task dispatched for `agent` from the observation `event`.
    ///
    /// `sha256("{event_id}:{agent_id}")`, the same derivation the store uses for a reaction
    /// identity, for the same reason: a retry re-finds the existing row instead of starting a
    /// second unit of work (ADR-0023).
    #[must_use]
    pub fn derive(event: &EventId, agent: &AgentId) -> Self {
        Self(digest::of_pair(event.as_str(), agent.as_str()))
    }

    /// Rebuilds an identity read back from storage.
    ///
    /// The shape is checked rather than trusted, so a corrupted or hand-edited row surfaces
    /// at the decode boundary instead of flowing into a comparison that silently matches
    /// nothing.
    ///
    /// # Errors
    ///
    /// Returns [`MalformedTaskId`] unless the value is exactly [`DIGEST_HEX_LEN`] lowercase
    /// hexadecimal characters.
    pub fn from_stored(value: impl Into<String>) -> Result<Self, MalformedTaskId> {
        let value = value.into();
        let well_formed = value.len() == DIGEST_HEX_LEN
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if well_formed {
            Ok(Self(value))
        } else {
            Err(MalformedTaskId { value })
        }
    }

    /// The identity as lowercase hexadecimal.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A stored value was not a well-formed task identity.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("task id must be {DIGEST_HEX_LEN} lowercase hex characters, found {value:?}")]
pub struct MalformedTaskId {
    /// What was found instead.
    pub value: String,
}

/// Which attempt at a task this is, counting from one.
///
/// The identity is stable across retries; the attempt is what distinguishes them. ADR-0024
/// uses it to keep a retry's worktree and branch from colliding with a previous attempt's
/// leftovers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Attempt(NonZeroU32);

impl Attempt {
    /// The first attempt.
    pub const FIRST: Self = Self(NonZeroU32::MIN);

    /// The attempt after this one.
    ///
    /// Checked rather than wrapping: the workspace denies `arithmetic_side_effects`, and a
    /// retry counter that wraps to one would hide an unbounded retry loop behind a number
    /// that looks fresh.
    ///
    /// # Errors
    ///
    /// Returns [`AttemptOverflow`] at [`u32::MAX`].
    pub fn next(self) -> Result<Self, AttemptOverflow> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(AttemptOverflow { at: self.0.get() })
    }

    /// Rebuilds an attempt counter read back from storage.
    ///
    /// # Errors
    ///
    /// Returns [`ZeroAttempt`] for zero: attempts count from one, so a stored zero is a
    /// corrupt row rather than a task that has not been tried.
    pub fn from_stored(value: u32) -> Result<Self, ZeroAttempt> {
        NonZeroU32::new(value).map(Self).ok_or(ZeroAttempt)
    }

    /// The attempt number.
    #[must_use]
    pub fn get(self) -> u32 {
        self.0.get()
    }
}

impl fmt::Display for Attempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The attempt counter reached its maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("attempt counter overflowed at {at}")]
pub struct AttemptOverflow {
    /// The counter's value when the increment was refused.
    pub at: u32,
}

/// A stored attempt counter was zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("attempt must be at least 1")]
pub struct ZeroAttempt;

/// The bounded question the agent is asked.
/// `Deserialize` is deliberately **not** derived: a derived one would build this value without
/// its constructor and so without its check, which is the whole guarantee the type exists for.
/// A future caller that genuinely needs to read one from JSON adds `#[serde(try_from = ...)]`
/// routing through the constructor, never the bare derive (found by the 2026-11-25 adversarial
/// review of slice 0025).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskDescription(String);

impl TaskDescription {
    /// Wraps a description.
    ///
    /// # Errors
    ///
    /// Returns [`BlankTaskField`] for an empty or whitespace-only value. The stored value is
    /// the trimmed input, matching the identity newtypes, so a padded description compares
    /// equal to its unpadded form.
    pub fn new(value: impl Into<String>) -> Result<Self, BlankTaskField> {
        let value = value.into();
        let trimmed = value.trim();
        if trimmed.is_empty() {
            Err(BlankTaskField {
                field: "task description",
            })
        } else {
            Ok(Self(trimmed.to_owned()))
        }
    }

    /// The description as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Which repository state the task is asked about.
///
/// The commit is recorded rather than resolved at execution time: a pull request's head
/// moves, and a report that does not name the commit it describes is not evidence
/// (ADR-0023).
/// `Deserialize` is deliberately **not** derived: a derived one would build this value without
/// its constructor and so without its check, which is the whole guarantee the type exists for.
/// A future caller that genuinely needs to read one from JSON adds `#[serde(try_from = ...)]`
/// routing through the constructor, never the bare derive (found by the 2026-11-25 adversarial
/// review of slice 0025).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepositoryContext {
    owner: String,
    repo: String,
    pull_request_number: PullRequestNumber,
    head_sha: String,
}

impl RepositoryContext {
    /// Builds a repository context.
    ///
    /// `head_sha` is checked for emptiness only, not for a length or an alphabet. Git is
    /// migrating object names from SHA-1 to SHA-256 and an adapter may legitimately hand over
    /// either, so a stricter check here would reject a correct value from a repository this
    /// code has no opinion about.
    ///
    /// # Errors
    ///
    /// Returns [`BlankTaskField`] naming the first blank field.
    pub fn new(
        owner: impl Into<String>,
        repo: impl Into<String>,
        pull_request_number: PullRequestNumber,
        head_sha: impl Into<String>,
    ) -> Result<Self, BlankTaskField> {
        Ok(Self {
            owner: non_blank(owner, "repository owner")?,
            repo: non_blank(repo, "repository name")?,
            pull_request_number,
            head_sha: non_blank(head_sha, "head sha")?,
        })
    }

    /// The repository's owner.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The repository's name.
    #[must_use]
    pub fn repo(&self) -> &str {
        &self.repo
    }

    /// The pull request the task is about.
    #[must_use]
    pub fn pull_request_number(&self) -> PullRequestNumber {
        self.pull_request_number
    }

    /// The commit the task is about.
    #[must_use]
    pub fn head_sha(&self) -> &str {
        &self.head_sha
    }
}

fn non_blank(value: impl Into<String>, field: &'static str) -> Result<String, BlankTaskField> {
    let value = value.into();
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err(BlankTaskField { field })
    } else {
        Ok(trimmed.to_owned())
    }
}

/// What an agent task is permitted to do.
///
/// A closed vocabulary, which is what makes the policy engine a boundary rather than a
/// spell-checker: an unknown capability is a compile error, not a runtime string mismatch
/// that could grant by accident (ADR-0023, founding principle 1).
///
/// M3 is read-only investigation, so every variant here is a read. **No write capability is
/// defined on purpose.** A permission vocabulary naming effects nothing can perform is an
/// attractive nuisance in exactly the component that must not have one; M4 is the ADR that
/// introduces the first one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    /// Read the files of the worktree checked out at the task's recorded commit.
    ReadWorktree,
    /// Read the pull request's own fields: title, body, draft state, mergeability.
    ReadPullRequestMetadata,
    /// Read the pull request's review threads and their resolution state.
    ReadReviewThreads,
}

/// The capabilities one task carries.
///
/// A [`BTreeSet`] rather than a `Vec` or a `HashSet`: a set because a capability is either
/// granted or not and listing one twice means nothing, and ordered because the set is
/// serialized into a stored column, where a non-deterministic order would make two equal
/// tasks produce different bytes.
///
/// An empty set is permitted. A task that may read nothing is useless rather than unsafe, and
/// the fail-safe direction for a permission set is "grants nothing unless stated", so there
/// is no reason for the constructor to refuse it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CapabilitySet(BTreeSet<Capability>);

impl CapabilitySet {
    /// Builds a set from anything iterable; duplicates collapse.
    #[must_use]
    pub fn new(capabilities: impl IntoIterator<Item = Capability>) -> Self {
        Self(capabilities.into_iter().collect())
    }

    /// Whether `capability` is granted.
    #[must_use]
    pub fn contains(&self, capability: Capability) -> bool {
        self.0.contains(&capability)
    }

    /// The granted capabilities, in a deterministic order.
    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.0.iter().copied()
    }

    /// How many capabilities are granted.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether nothing is granted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What bounds an attempt.
///
/// Both limits are enforceable against a child process by the thing that spawns it. A limit
/// that cannot be enforced is not a limit (ADR-0023).
/// `Deserialize` is deliberately **not** derived: a derived one would build this value without
/// its constructor and so without its check, which is the whole guarantee the type exists for.
/// A future caller that genuinely needs to read one from JSON adds `#[serde(try_from = ...)]`
/// routing through the constructor, never the bare derive (found by the 2026-11-25 adversarial
/// review of slice 0025).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TaskLimits {
    wall_clock_secs: NonZeroU32,
    max_output_bytes: NonZeroU64,
}

impl TaskLimits {
    /// Builds a limit pair.
    ///
    /// The wall clock is whole seconds rather than a [`Duration`] because that is what the
    /// stored column holds: a sub-second limit would round-trip to zero, and a limit that
    /// survives persistence as "no limit" is the failure direction that lets a runaway agent
    /// run forever.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidTaskLimits`] for either value at zero. A zero wall clock is a task
    /// that cannot run, and zero output bytes is a task that cannot report.
    pub fn new(wall_clock_secs: u32, max_output_bytes: u64) -> Result<Self, InvalidTaskLimits> {
        Ok(Self {
            wall_clock_secs: NonZeroU32::new(wall_clock_secs)
                .ok_or(InvalidTaskLimits::ZeroWallClock)?,
            max_output_bytes: NonZeroU64::new(max_output_bytes)
                .ok_or(InvalidTaskLimits::ZeroMaxOutputBytes)?,
        })
    }

    /// The wall-clock limit, as whole seconds.
    #[must_use]
    pub fn wall_clock_secs(self) -> u32 {
        self.wall_clock_secs.get()
    }

    /// The wall-clock limit, for a caller that needs a [`Duration`].
    #[must_use]
    pub fn wall_clock(self) -> Duration {
        Duration::from_secs(u64::from(self.wall_clock_secs.get()))
    }

    /// The output-size limit, in bytes.
    ///
    /// A `u64` rather than a `usize`: it is a byte count compared against a child process's
    /// output and persisted as an integer, neither of which has anything to do with this
    /// machine's pointer width.
    #[must_use]
    pub fn max_output_bytes(self) -> u64 {
        self.max_output_bytes.get()
    }
}

/// A limit outside the domain of enforceable limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidTaskLimits {
    /// The wall-clock limit was zero.
    #[error("wall clock limit must be at least one second")]
    ZeroWallClock,
    /// The output-size limit was zero.
    #[error("max output bytes must not be zero")]
    ZeroMaxOutputBytes,
}

/// Which worker instance owns a running attempt (ADR-0024).
///
/// Three facts, not one: a pid is reused, so a start-time disambiguates it, and a start-time
/// is measured since boot, so a boot id disambiguates *that*. Without the third, the pair
/// collides across exactly the event most likely to have killed the worker in the first
/// place.
///
/// Reading these values is Linux-specific and is deliberately **not** done here:
/// `/proc/<pid>/stat` field 22 and `/proc/sys/kernel/random/boot_id` are read by the crate
/// that spawns workers, which is where ADR-0024's loud non-Linux build failure belongs. This
/// type is the recorded data, which is portable, and that is what lets the lifecycle be
/// tested anywhere.
/// `Deserialize` is deliberately **not** derived: a derived one would build this value without
/// its constructor and so without its check, which is the whole guarantee the type exists for.
/// A future caller that genuinely needs to read one from JSON adds `#[serde(try_from = ...)]`
/// routing through the constructor, never the bare derive (found by the 2026-11-25 adversarial
/// review of slice 0025).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkerLiveness {
    pid: NonZeroU32,
    start_time_ticks: u64,
    boot_id: String,
}

impl WorkerLiveness {
    /// Records the owning worker.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidWorkerLiveness`] for a zero pid (no worker process has one) or a
    /// blank boot id.
    pub fn new(
        pid: u32,
        start_time_ticks: u64,
        boot_id: impl Into<String>,
    ) -> Result<Self, InvalidWorkerLiveness> {
        let pid = NonZeroU32::new(pid).ok_or(InvalidWorkerLiveness::ZeroPid)?;
        let boot_id = boot_id.into();
        let trimmed = boot_id.trim();
        if trimmed.is_empty() {
            return Err(InvalidWorkerLiveness::BlankBootId);
        }
        Ok(Self {
            pid,
            start_time_ticks,
            boot_id: trimmed.to_owned(),
        })
    }

    /// The owning process's identifier.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid.get()
    }

    /// The owning process's start time, in clock ticks since boot.
    #[must_use]
    pub fn start_time_ticks(&self) -> u64 {
        self.start_time_ticks
    }

    /// The boot the start time is measured against.
    #[must_use]
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }
}

/// A liveness record that could not identify a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidWorkerLiveness {
    /// The pid was zero.
    #[error("worker pid must not be zero")]
    ZeroPid,
    /// The boot id was empty or whitespace-only.
    #[error("worker boot id must not be empty")]
    BlankBootId,
}

/// Why a living worker observed an attempt not succeed.
///
/// A bounded enum rather than a string. ADR-0023 lists exactly what a living parent can
/// observe, and this is the field that decides whether an operator retries; an open
/// vocabulary here would be the same mistake the same ADR rejected for capabilities, in a
/// place where the reader is a person deciding what to do next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FailureReason {
    /// The child exited non-zero.
    ExitCode {
        /// The exit status.
        code: i32,
    },
    /// The child was terminated by a signal.
    Signal {
        /// The signal number.
        signal: i32,
    },
    /// The attempt breached one of its declared limits and was stopped.
    LimitBreached {
        /// Which limit.
        limit: BreachedLimit,
    },
    /// The child could not be spawned, or stdout could not be read. The attempt never
    /// observed the child's own outcome, so it is `Failed` rather than retried: a
    /// spawn failure for an absolute program path is deterministic and reruns would
    /// loop forever. Found by the 2026-11-26 adversarial review of slice 0029, which
    /// reproduced a leaked `Running` row with a live-worker record no reconciliation
    /// pass would ever reclaim.
    SpawnFailed {
        /// A human-readable description of the underlying io failure. Opaque to the
        /// engine; the operator reads it.
        message: String,
    },
    /// The child exited zero but its stdout did not parse as the adapter's expected
    /// envelope shape. The dispatch cannot record a report because there is no report
    /// to record, so the outcome is `Failed` rather than `Reported` (slice 0031).
    /// The raw stdout still travels back to the caller inside `Dispatched::stdout`.
    ReportParseFailed {
        /// What the parser said: the missing field, the position that failed to parse,
        /// or the first bytes that were not JSON. Opaque to the engine; the operator
        /// reads it to decide whether the CLI changed its output or the dispatch hit a
        /// different binary.
        message: String,
        /// The first few bytes of the raw stdout, so a debugger does not have to open
        /// the raw-envelope column to see what arrived. Capped at a small constant
        /// because a row is not the place to carry a megabyte of chatter.
        raw_preview: String,
    },
}

/// Which declared limit an attempt breached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BreachedLimit {
    /// It ran past its wall-clock limit.
    WallClock,
    /// It produced more output than its limit allowed.
    OutputBytes,
}

/// Which state a task is in, without the data that state carries.
///
/// The transition table is over kinds, because legality does not depend on a pid or an exit
/// code. This is also the value persisted in the `state` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskStateKind {
    /// Persisted, with no worktree and no process.
    Queued,
    /// A worktree exists and a child process was spawned.
    Running,
    /// The agent exited successfully and a report was persisted. Terminal.
    Reported,
    /// A living worker observed the attempt not succeed. Terminal.
    Failed,
    /// The worker that owned this attempt is gone and nobody observed the outcome.
    /// Terminal for the attempt, not for the task.
    Lost,
}

/// Every transition this system permits (ADR-0023).
///
/// Declared once, as data, and checked against. A `match` with its arms written out would be
/// the same information in a form a test cannot enumerate, and the property worth testing is
/// that *nothing else* is legal.
pub const LEGAL_TRANSITIONS: [(TaskStateKind, TaskStateKind); 5] = [
    (TaskStateKind::Queued, TaskStateKind::Running),
    (TaskStateKind::Running, TaskStateKind::Reported),
    (TaskStateKind::Running, TaskStateKind::Failed),
    (TaskStateKind::Running, TaskStateKind::Lost),
    (TaskStateKind::Lost, TaskStateKind::Queued),
];

impl TaskStateKind {
    /// The text written to the `state` column.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Reported => "reported",
            Self::Failed => "failed",
            Self::Lost => "lost",
        }
    }

    /// Reads a state back from a stored column.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownTaskState`] for a value this build does not know, rather than
    /// mapping it to a default: a row whose state cannot be read is a row whose task must
    /// not be acted on.
    pub fn parse(value: &str) -> Result<Self, UnknownTaskState> {
        match value {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "reported" => Ok(Self::Reported),
            "failed" => Ok(Self::Failed),
            "lost" => Ok(Self::Lost),
            other => Err(UnknownTaskState {
                value: other.to_owned(),
            }),
        }
    }

    /// Whether a transition from this state to `to` is one of the declared legal ones.
    ///
    /// # Errors
    ///
    /// Returns [`IllegalTransition`] naming both states. A self-transition is illegal too: a
    /// caller that re-applies a transition it already applied is acting on a stale read, and
    /// treating that as success is how a stale caller overwrites a newer state.
    pub fn may_transition_to(self, to: Self) -> Result<(), IllegalTransition> {
        if LEGAL_TRANSITIONS.contains(&(self, to)) {
            Ok(())
        } else {
            Err(IllegalTransition { from: self, to })
        }
    }
}

impl fmt::Display for TaskStateKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A stored `state` column held a value this build does not know.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown task state {value:?}")]
pub struct UnknownTaskState {
    /// The unrecognised column value.
    pub value: String,
}

/// A transition that is not one of the declared legal ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("illegal task transition {from} -> {to}")]
pub struct IllegalTransition {
    /// The state the task was in.
    pub from: TaskStateKind,
    /// The state the caller tried to move it to.
    pub to: TaskStateKind,
}

/// A transition could not be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransitionError {
    /// The pair is not a declared legal transition.
    #[error(transparent)]
    Illegal(#[from] IllegalTransition),
    /// The transition was legal but the attempt counter could not be incremented.
    #[error(transparent)]
    Attempt(#[from] AttemptOverflow),
}

/// Where a task is in its lifecycle, with the data that state carries.
///
/// The liveness record lives inside [`TaskState::Running`] rather than beside the state,
/// which is what makes "a running task names its owning worker" a property of the type
/// instead of a rule in a document (standing invariant 12). It also means every transition
/// out of `Running` drops the record, so a terminal task cannot carry a pid that outlived its
/// meaning (ADR-0024 consequence 2).
/// `Deserialize` is deliberately **not** derived: a derived one would build this value without
/// its constructor and so without its check, which is the whole guarantee the type exists for.
/// A future caller that genuinely needs to read one from JSON adds `#[serde(try_from = ...)]`
/// routing through the constructor, never the bare derive (found by the 2026-11-25 adversarial
/// review of slice 0025).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum TaskState {
    /// Persisted, with no worktree and no process.
    Queued,
    /// A worktree exists and a child process was spawned, owned by `worker`.
    Running {
        /// Which worker instance owns this attempt.
        worker: WorkerLiveness,
    },
    /// The agent exited successfully and a report was persisted. Terminal.
    Reported,
    /// A living worker observed the attempt not succeed. Terminal.
    Failed {
        /// What it observed.
        reason: FailureReason,
    },
    /// The worker that owned this attempt is gone and nobody observed the outcome.
    Lost,
}

impl TaskState {
    /// Which state this is, without its data.
    #[must_use]
    pub fn kind(&self) -> TaskStateKind {
        match self {
            Self::Queued => TaskStateKind::Queued,
            Self::Running { .. } => TaskStateKind::Running,
            Self::Reported => TaskStateKind::Reported,
            Self::Failed { .. } => TaskStateKind::Failed,
            Self::Lost => TaskStateKind::Lost,
        }
    }

    /// The owning worker, where there is one. `None` for every state but `Running`.
    #[must_use]
    pub fn worker(&self) -> Option<&WorkerLiveness> {
        match self {
            Self::Running { worker } => Some(worker),
            _ => None,
        }
    }

    /// Why the attempt failed, where it did. `None` for every state but `Failed`.
    #[must_use]
    pub fn failure_reason(&self) -> Option<&FailureReason> {
        match self {
            Self::Failed { reason } => Some(reason),
            _ => None,
        }
    }
}

/// A task: the contract, who is accountable for it, and where it is in its lifecycle.
///
/// The fields are private because two of them carry rules: the state moves only through
/// [`Task::transition`], and the attempt counter moves only with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    id: TaskId,
    attempt: Attempt,
    description: TaskDescription,
    repository_context: RepositoryContext,
    capabilities: CapabilitySet,
    limits: TaskLimits,
    attribution: Attribution,
    state: TaskState,
}

/// A task whose attribution named no agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a task's attribution must name an agent (invariant 6, ADR-0023)")]
pub struct TaskWithoutAgent;

impl Task {
    /// Builds a task at [`TaskState::Queued`] on its first attempt.
    ///
    /// The identity is derived from `event` and the attribution's agent id, so calling this
    /// twice for the same observation and agent yields two equal identities and therefore one
    /// task.
    ///
    /// # Errors
    ///
    /// Returns [`TaskWithoutAgent`] if `attribution` carries [`ExecutingAgent::NoAgent`]. A
    /// task is the first operation in this codebase where the agent identity names an actual
    /// agent, and one with no agent is not a task (ADR-0023).
    pub fn queued(
        event: &EventId,
        attribution: Attribution,
        description: TaskDescription,
        repository_context: RepositoryContext,
        capabilities: CapabilitySet,
        limits: TaskLimits,
    ) -> Result<Self, TaskWithoutAgent> {
        let ExecutingAgent::Agent { id: agent } = &attribution.agent else {
            return Err(TaskWithoutAgent);
        };
        let id = TaskId::derive(event, agent);
        Ok(Self {
            id,
            attempt: Attempt::FIRST,
            description,
            repository_context,
            capabilities,
            limits,
            attribution,
            state: TaskState::Queued,
        })
    }

    /// Rebuilds a task from stored columns.
    ///
    /// Every field of [`TaskSnapshot`] is already a validated value, so the only rule left to
    /// check here is the one that spans fields.
    ///
    /// # Errors
    ///
    /// Returns [`TaskWithoutAgent`] if the snapshot's attribution names no agent.
    pub fn rehydrate(snapshot: TaskSnapshot) -> Result<Self, TaskWithoutAgent> {
        if matches!(snapshot.attribution.agent, ExecutingAgent::NoAgent) {
            return Err(TaskWithoutAgent);
        }
        Ok(Self {
            id: snapshot.id,
            attempt: snapshot.attempt,
            description: snapshot.description,
            repository_context: snapshot.repository_context,
            capabilities: snapshot.capabilities,
            limits: snapshot.limits,
            attribution: snapshot.attribution,
            state: snapshot.state,
        })
    }

    /// Moves the task to `to`.
    ///
    /// On the `Lost -> Queued` edge the attempt counter increments; that edge is the only loop
    /// in the machine, so the counter is exactly the number of times a worker died holding
    /// this task (ADR-0023 consequence 3).
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError::Illegal`] for a pair outside [`LEGAL_TRANSITIONS`], leaving
    /// the task untouched, or [`TransitionError::Attempt`] if a retry would overflow the
    /// counter.
    pub fn transition(&mut self, to: TaskState) -> Result<(), TransitionError> {
        let from = self.state.kind();
        let to_kind = to.kind();
        from.may_transition_to(to_kind)?;
        let next_attempt = if from == TaskStateKind::Lost && to_kind == TaskStateKind::Queued {
            self.attempt.next()?
        } else {
            self.attempt
        };
        self.attempt = next_attempt;
        self.state = to;
        Ok(())
    }

    /// The task's identity.
    #[must_use]
    pub fn id(&self) -> &TaskId {
        &self.id
    }

    /// Which attempt this is.
    #[must_use]
    pub fn attempt(&self) -> Attempt {
        self.attempt
    }

    /// The question the agent is asked.
    #[must_use]
    pub fn description(&self) -> &TaskDescription {
        &self.description
    }

    /// Which repository state the task is about.
    #[must_use]
    pub fn repository_context(&self) -> &RepositoryContext {
        &self.repository_context
    }

    /// What the task is permitted to do.
    #[must_use]
    pub fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    /// What bounds the attempt.
    #[must_use]
    pub fn limits(&self) -> TaskLimits {
        self.limits
    }

    /// Who is accountable for the task.
    #[must_use]
    pub fn attribution(&self) -> &Attribution {
        &self.attribution
    }

    /// Where the task is in its lifecycle.
    #[must_use]
    pub fn state(&self) -> &TaskState {
        &self.state
    }

    /// A snapshot of every field, for a caller that persists one.
    #[must_use]
    pub fn snapshot(&self) -> TaskSnapshot {
        TaskSnapshot {
            id: self.id.clone(),
            attempt: self.attempt,
            description: self.description.clone(),
            repository_context: self.repository_context.clone(),
            capabilities: self.capabilities.clone(),
            limits: self.limits,
            attribution: self.attribution.clone(),
            state: self.state.clone(),
        }
    }
}

/// Every field of a [`Task`], flat and public, for crossing a persistence boundary.
///
/// This exists so the store can take a task apart and put one back together without `Task`
/// exposing setters for the two fields that carry rules. Each field is a validated type, so a
/// snapshot cannot hold a value a task could not hold; what it can hold is a *combination* a
/// task could not, which is what [`Task::rehydrate`] checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSnapshot {
    /// The task's identity.
    pub id: TaskId,
    /// Which attempt this is.
    pub attempt: Attempt,
    /// The question the agent is asked.
    pub description: TaskDescription,
    /// Which repository state the task is about.
    pub repository_context: RepositoryContext,
    /// What the task is permitted to do.
    pub capabilities: CapabilitySet,
    /// What bounds the attempt.
    pub limits: TaskLimits,
    /// Who is accountable for the task.
    pub attribution: Attribution,
    /// Where the task is in its lifecycle.
    pub state: TaskState,
}
