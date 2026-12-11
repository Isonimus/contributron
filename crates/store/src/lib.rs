//! Durable event store with deduplication (slice 0009, ADR-0010).
//!
//! The store takes [`PullRequestObservation`]s, derives their identity from the observed
//! content the way [ADR-0008] decided, and persists them in a local SQLite file keyed by
//! that identity. Re-observing the same state is a no-op the database enforces, rather than
//! a check the caller remembered to perform.
//!
//! Owner scoping (standing invariant 7) is checked on the row the caller submits, not on a
//! wrapper. A store opened for one user id refuses to insert a row whose attribution names a
//! different one, and names the mismatch in the returned error.
//!
//! [ADR-0008]: ../../../adr/0008-event-identity-is-a-digest-of-observed-content.md

use contributron_domain::actor::{Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::approval::{
    ApprovalRehydrationError, ApprovalRequest, ApprovalRequestId, ApprovalSnapshot, ApprovalState,
    ApprovalStateKind, BlankApprovalField, MalformedApprovalRequestId, MalformedProposalDigest,
    Proposal, ProposalDigest, UnknownApprovalState,
};
use contributron_domain::digest;
use contributron_domain::event::{CanonicalEncodingError, EventId, PullRequestObservation};
use contributron_domain::pull_request::{
    InvalidPullRequestNumber, ObservedPullRequest, PullRequestNumber,
};
use contributron_domain::report::{AgentReport, AuthMode, TokenUsage, UnknownAuthMode};
use contributron_domain::task::{
    Attempt, BlankTaskField, CapabilitySet, FailureReason, InvalidTaskLimits,
    InvalidWorkerLiveness, MalformedTaskId, RepositoryContext, Task, TaskDescription, TaskId,
    TaskLimits, TaskSnapshot, TaskState, TaskStateKind, TaskWithoutAgent, TransitionError,
    UnknownTaskState, WorkerLiveness, ZeroAttempt,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::Path;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// A store of pull request observations, scoped to one owner.
#[derive(Debug)]
pub struct EventStore {
    connection: Connection,
    owner: UserId,
}

/// What a write did.
///
/// `Fresh` means a new row was persisted; `Duplicate` means a row with the same identity was
/// already there and nothing changed. A duplicate is not an error (ADR-0008: re-observing is
/// not a new fact), which is why this type and not `Result<(), AlreadyExists>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    /// A new row was inserted.
    Fresh,
    /// A row with this identity was already present; nothing was changed.
    Duplicate,
}

/// What a [`write_task`] call did.
///
/// Dedicated to tasks because they carry a *contract* (description, capabilities, limits) that
/// an observation and a reaction do not. First-write-wins is the deliberate semantics, so the
/// stored row is kept on any duplicate; the new variant lets a caller tell "re-dispatching the
/// same contract" (benign idempotency) from "a second caller asking for a different contract
/// under the same identity" (the contract they submitted was dropped, which is a decision only
/// they can act on). Found by the 2026-11-25 adversarial review of slice 0025.
///
/// [`write_task`]: EventStore::write_task
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskWriteOutcome {
    /// A new row was inserted.
    Fresh,
    /// A row with this task id was already present and its stored contract matches the one
    /// submitted. The stored row stands; nothing was changed.
    Duplicate,
    /// A row with this task id was already present and its stored contract differs from the
    /// one submitted. The stored row stands; the submitted contract was not written. The
    /// caller decides whether to treat this as an error (an operator edited a rule's limits
    /// between a park and its retry) or to proceed with the stored contract.
    ContractMismatch,
}

/// Something the store could not do.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A row's owner does not match the store's owner (invariant 7).
    #[error(
        "owner mismatch: store is scoped to {expected:?} but the submitted row names {actual:?}"
    )]
    OwnerMismatch {
        /// Who the store belongs to.
        expected: String,
        /// Who the row said it belonged to.
        actual: String,
    },
    /// A SQLite call failed.
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// An observation could not be canonicalized for the identity.
    #[error("canonical encoding: {0}")]
    Canonical(#[from] CanonicalEncodingError),
    /// A row's stored payload could not be decoded.
    #[error("decoding a stored row: {0}")]
    Decode(#[from] serde_json::Error),
    /// Formatting the write-time timestamp failed.
    ///
    /// Not reachable in practice: `OffsetDateTime::now_utc().format(&Rfc3339)` cannot fail
    /// for a valid UTC time between years 0 and 9999, which covers every clock the operator
    /// will run under. The variant exists because the upstream API returns a `Result`, and
    /// the quality bar forbids `expect` outside tests and startup; a `?` through a named
    /// variant is the honest alternative.
    #[error("formatting observed_at: {0}")]
    Clock(#[from] time::error::Format),
    /// The store file's schema version does not match the build's.
    ///
    /// Opening a file written by a build with a different schema or identity encoding is
    /// refused rather than best-effort-read: ADR-0008 already notes that an encoding change
    /// invalidates every stored identity, so the correct response is to let the operator
    /// decide (migrate, delete, or use a different file) rather than to risk mixing rows
    /// that cannot be compared.
    #[error("schema version mismatch: file has {found}, this build expects {expected}")]
    SchemaVersionMismatch {
        /// The version this build writes and reads.
        expected: i32,
        /// What the file's `user_version` reported.
        found: i32,
    },
    /// A [`ReactionRecord`] carried a `NoAgent` attribution. Invariant 6 requires every
    /// recorded operation to name all three identities; a reaction with no agent cannot
    /// be stored.
    #[error("reaction record has no agent id (invariant 6 requires one)")]
    MissingAgentId,
    /// A stored reaction row's `outcome` column held a value this build does not know.
    /// The store refuses the decode rather than silently mapping it to `AlreadySettled`.
    #[error("unknown reaction outcome in stored row: {value:?}")]
    UnknownReactionOutcome {
        /// The unrecognised column value.
        value: String,
    },
    /// A stored reaction row's `pr_number` column held a negative value.
    #[error("stored reaction has negative pr_number: {value}")]
    NegativePrNumber {
        /// The unrecognised column value.
        value: i64,
    },
    /// A stored task row could not be decoded into a domain value.
    #[error("decoding a stored task: {0}")]
    TaskDecode(#[from] StoredTaskError),
    /// A transition was refused by the state machine (invariant 11).
    #[error(transparent)]
    Transition(#[from] TransitionError),
    /// A task carried no agent id, which ADR-0023 requires of every task.
    #[error(transparent)]
    TaskWithoutAgent(#[from] TaskWithoutAgent),
    /// A transition was computed against a state the store no longer holds.
    ///
    /// The update is a compare-and-swap on the stored state **and attempt**, so a caller
    /// acting on a stale read is refused rather than allowed to overwrite a newer one. The M3
    /// execution slice creates exactly this race: startup reconciliation classifies `Running`
    /// rows while a live worker may be transitioning one of them to `Reported`.
    ///
    /// The attempt is part of the comparison because the state kind alone is ABA-vulnerable:
    /// `Lost -> Queued -> Running` returns a task to a state a stale handle was holding, so
    /// matching on the kind would let that handle overwrite the attempt that replaced it,
    /// rewinding the counter and taking a live worker's row away from it. Found by the
    /// 2026-11-25 adversarial review of slice 0025.
    #[error(
        "task {task_id} is no longer at attempt {expected_attempt} in state {expected}: the transition was computed against a stale read"
    )]
    StaleTaskState {
        /// Which task.
        task_id: String,
        /// The state the caller believed it was in.
        expected: &'static str,
        /// The attempt the caller believed it was on.
        expected_attempt: u32,
    },
    /// A task's identity is not present in the store.
    #[error("no task {task_id} in this owner's scope")]
    NoSuchTask {
        /// Which task.
        task_id: String,
    },
    /// A value could not be represented as a SQLite integer.
    ///
    /// Unreachable for any real clock or output limit: `i64::MAX` clock ticks at 100 Hz is
    /// billions of years. The variant exists because the conversion returns a `Result` and
    /// the quality bar forbids papering over one with a saturating default that would store
    /// a different number than the caller passed.
    #[error("{what} value {value} does not fit a SQLite integer")]
    OutOfRange {
        /// Which field.
        what: &'static str,
        /// The value that did not fit.
        value: u64,
    },
    /// A row read back from the store held an empty identity column where invariant 6
    /// requires a non-empty value. Surfaces the specific column so a corrupted file does
    /// not propagate silently through the newtype constructor.
    #[error("stored row has empty identity column {column:?}")]
    IdentityEmpty {
        /// The column name whose value was empty.
        column: &'static str,
    },
    /// A stored `reports` row carried an `auth_mode` value this build does not know.
    #[error(transparent)]
    UnknownAuthMode(#[from] UnknownAuthMode),
    /// A caller asked to persist a report whose identity did not match the task's. The
    /// mismatch is a programming error (the two values were about to be written into the
    /// same row); the store refuses rather than silently binding a report to the wrong
    /// task.
    #[error(
        "report identity ({report_task_id}/{report_attempt}) does not match task identity ({task_id}/{task_attempt})"
    )]
    ReportTaskMismatch {
        /// The `task_id` the report carried.
        report_task_id: String,
        /// The `attempt` the report carried.
        report_attempt: u32,
        /// The `task_id` of the task the caller passed.
        task_id: String,
        /// The `attempt` of the task the caller passed.
        task_attempt: u32,
    },
    /// No report row exists for a task the caller expected to have one. Surfaces
    /// through [`write_report_and_transition_to_reported`] when a write race or a
    /// corrupted file leaves the row absent after insertion.
    ///
    /// [`write_report_and_transition_to_reported`]: EventStore::write_report_and_transition_to_reported
    #[error("no report row for task {task_id} attempt {attempt}")]
    NoSuchReport {
        /// Which task.
        task_id: String,
        /// Which attempt.
        attempt: u32,
    },
    /// A stored approval row could not be decoded into a domain value.
    #[error("decoding a stored approval: {0}")]
    ApprovalDecode(#[from] StoredApprovalError),
    /// A caller asked to persist an approval whose attribution named no agent.
    /// Invariant 6 requires every recorded operation to name all three identities;
    /// an approval produced by no agent cannot exist.
    #[error("approval request has no agent id (invariant 6 requires one)")]
    ApprovalMissingAgentId,
    /// A caller passed an approval already in a terminal state to the Pending-only
    /// write path. ADR-0033 Consequence 7 says a terminal state is reached only through
    /// a guarded compare-and-swap (standing invariant 15, pending); writing a terminal
    /// row directly would land one without a matching `approval_transitions` entry and
    /// bypass the lifecycle. Found by the 2026-12-09 adversarial review of slice 0034,
    /// finding 2.
    #[error("approval request is already {state}; record_approval_request writes Pending only")]
    ApprovalNotPending {
        /// The non-Pending state the caller passed.
        state: &'static str,
    },
    /// Idempotent read-back after an INSERT conflict returned no row. Unreachable in a
    /// single-process deployment because nothing in this slice deletes an `approvals`
    /// row, but surfaced as a specific variant rather than a generic SQLite error so a
    /// future delete path (operator-cancelled approvals are a candidate) does not report
    /// this as an opaque `QueryReturnedNoRows`.
    #[error(
        "concurrent delete: insert conflicted on approval {approval_id} but read-back returned no row"
    )]
    ApprovalConcurrentDelete {
        /// Which approval.
        approval_id: String,
    },
}

impl From<contributron_domain::actor::EmptyId> for StoreError {
    fn from(err: contributron_domain::actor::EmptyId) -> Self {
        Self::IdentityEmpty { column: err.kind }
    }
}

impl From<contributron_domain::pull_request::EmptyAuthorLogin> for StoreError {
    fn from(_: contributron_domain::pull_request::EmptyAuthorLogin) -> Self {
        Self::IdentityEmpty {
            column: "author login",
        }
    }
}

/// SQLite's extended result code for a primary key conflict. Matched by number rather than
/// by string so a future rusqlite release that reorders an error display cannot silently
/// break the dedup path.
///
/// Only the specific extended code is matched. The generic constraint code (19, bare
/// `SQLITE_CONSTRAINT`) is deliberately not matched: a future schema addition (a UNIQUE,
/// CHECK or NOT NULL constraint) must not be swallowed as "already recorded" by this
/// codepath. If a new deduplication constraint is ever introduced, its specific extended
/// code is added here with a comment naming the constraint.
const SQLITE_CONSTRAINT_PRIMARYKEY: i32 = 1555;

const EVENTS_DDL: &str = "CREATE TABLE IF NOT EXISTS events (
    event_id    TEXT NOT NULL,
    owner_user  TEXT NOT NULL,
    worker      TEXT NOT NULL,
    agent       TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    payload     TEXT NOT NULL,
    PRIMARY KEY (owner_user, event_id)
);";

/// Reaction records persisted per rule fire (slice 0019). One row per receipt: a tick where
/// two rules both reported `Posted` writes two rows, one per `agent_id`. The reaction
/// identity derives from `(event_id, agent_id)` so a retry (which the react layer makes
/// idempotent) finds its earlier row as `WriteOutcome::Duplicate` and invariant 6 holds
/// without a second record.
const REACTIONS_DDL: &str = "CREATE TABLE IF NOT EXISTS reactions (
    reaction_id TEXT NOT NULL,
    owner_user  TEXT NOT NULL,
    worker      TEXT NOT NULL,
    agent_id    TEXT NOT NULL,
    pr_owner    TEXT NOT NULL,
    pr_repo     TEXT NOT NULL,
    pr_number   INTEGER NOT NULL,
    outcome     TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    PRIMARY KEY (owner_user, reaction_id)
);";

/// Agent tasks (slice 0025, ADR-0023). One row per task, keyed `(owner_user, task_id)` as
/// ADR-0023 fixed it, with the attempt counter as a column rather than part of the key: the
/// identity is stable across retries and the attempt is what distinguishes them.
///
/// The three liveness columns are nullable because they are worker-instance facts meaningful
/// only while the state is `Running` (ADR-0024 consequence 2). The decode refuses any other
/// combination, so "a `Running` row names its worker and a terminal row does not" is total
/// rather than conventional.
const TASKS_DDL: &str = "CREATE TABLE IF NOT EXISTS tasks (
    task_id           TEXT NOT NULL,
    owner_user        TEXT NOT NULL,
    worker            TEXT NOT NULL,
    agent_id          TEXT NOT NULL,
    attempt           INTEGER NOT NULL,
    description       TEXT NOT NULL,
    pr_owner          TEXT NOT NULL,
    pr_repo           TEXT NOT NULL,
    pr_number         INTEGER NOT NULL,
    head_sha          TEXT NOT NULL,
    capabilities      TEXT NOT NULL,
    wall_clock_secs   INTEGER NOT NULL,
    max_output_bytes  INTEGER NOT NULL,
    state             TEXT NOT NULL,
    failure_reason    TEXT,
    worker_pid        INTEGER,
    worker_start_time INTEGER,
    worker_boot_id    TEXT,
    created_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL,
    PRIMARY KEY (owner_user, task_id)
);";

/// The append-only record of how a task reached its current state (slice 0025).
///
/// The `tasks` row carries the current state; this carries the transitions. Without it the
/// `Lost -> Queued` retry overwrites the only evidence that the previous attempt was lost,
/// which is the audit record the M3 roadmap bullet asks for by name. The key includes the
/// attempt and the destination, which within one attempt are unique, so a double insert is a
/// loud conflict rather than a duplicated line.
const TASK_TRANSITIONS_DDL: &str = "CREATE TABLE IF NOT EXISTS task_transitions (
    owner_user  TEXT NOT NULL,
    task_id     TEXT NOT NULL,
    attempt     INTEGER NOT NULL,
    from_state  TEXT NOT NULL,
    to_state    TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    PRIMARY KEY (owner_user, task_id, attempt, to_state)
);";

/// Normalized agent reports persisted per successful attempt (slice 0031). The primary key
/// includes `attempt` because a `Lost` attempt followed by a retry is two dispatches, and
/// the earlier run may have produced a report before the worker went away; keeping both
/// rows means a later look at "what did the first attempt say" is answerable from the
/// store rather than from a log that may not exist.
///
/// `permission_denials` is stored as a JSON array of strings in TEXT. `usage_*` and
/// `cost_micros_usd` are INTEGER columns because they are counts and micros USD rather
/// than currency: the sum of two rows must equal the two sums added (slice 0031 Design).
const REPORTS_DDL: &str = "CREATE TABLE IF NOT EXISTS reports (
    owner_user         TEXT    NOT NULL,
    task_id            TEXT    NOT NULL,
    attempt            INTEGER NOT NULL,
    result_text        TEXT    NOT NULL,
    session_id         TEXT    NOT NULL,
    num_turns          INTEGER NOT NULL,
    duration_ms        INTEGER NOT NULL,
    cost_micros_usd    INTEGER NOT NULL,
    usage_input        INTEGER NOT NULL,
    usage_output       INTEGER NOT NULL,
    usage_cache_read   INTEGER NOT NULL,
    usage_cache_create INTEGER NOT NULL,
    permission_denials TEXT    NOT NULL,
    stop_reason        TEXT    NOT NULL,
    auth_mode          TEXT    NOT NULL,
    raw_envelope       TEXT    NOT NULL,
    created_at         TEXT    NOT NULL,
    PRIMARY KEY (owner_user, task_id, attempt)
);";

/// Approval requests (slice 0034, ADR-0033). One row per task-attempt proposal, primary
/// key `(owner_user, approval_id)`. The approval identity derives from
/// `(task_id, attempt, proposal_digest)`, so a retry under the same attempt converges on
/// this row and a new attempt gets a new identity even for byte-identical content.
///
/// Decision metadata (`decided_by`, `decided_at`, `decision_reason`, `cancellation_cause`)
/// is nullable because `Pending` carries none; the decode refuses any combination that is
/// not shape-correct for the stored `state`, so "a terminal row names its decision" is
/// structural rather than conventional. `proposal_bytes` is the opaque payload the agent
/// prepared; `proposal_digest` is its content hash, redundant on disk but kept so a
/// future slice can look an approval up by digest without rehashing every row.
const APPROVALS_DDL: &str = "CREATE TABLE IF NOT EXISTS approvals (
    owner_user          TEXT    NOT NULL,
    approval_id         TEXT    NOT NULL,
    task_id             TEXT    NOT NULL,
    attempt             INTEGER NOT NULL,
    proposal_bytes      BLOB    NOT NULL,
    proposal_digest     TEXT    NOT NULL,
    state               TEXT    NOT NULL,
    created_at          TEXT    NOT NULL,
    decided_at          TEXT,
    decided_by          TEXT,
    decision_reason     TEXT,
    cancellation_cause  TEXT,
    worker              TEXT    NOT NULL,
    agent_id            TEXT    NOT NULL,
    PRIMARY KEY (owner_user, approval_id)
);";

/// The append-only record of how an approval reached its current state (slice 0034).
/// Mirrors `task_transitions`: current state in the `approvals` row, the transitions here.
/// The key includes the destination state, which within one approval is unique (every
/// terminal state is reachable at most once), so a double insert is a loud conflict.
///
/// No row is written when a `Pending` approval is inserted, because `Pending` is the
/// initial state and there is no "from". The table lands at `user_version = 6` so the
/// slice that applies a decision does not have to bump the schema again.
const APPROVAL_TRANSITIONS_DDL: &str = "CREATE TABLE IF NOT EXISTS approval_transitions (
    owner_user   TEXT NOT NULL,
    approval_id  TEXT NOT NULL,
    from_state   TEXT NOT NULL,
    to_state     TEXT NOT NULL,
    occurred_at  TEXT NOT NULL,
    PRIMARY KEY (owner_user, approval_id, to_state)
);";

/// The schema version recorded in `PRAGMA user_version`. Bumped only when the on-disk shape
/// of a row or the identity encoding changes in a way that an older build would read as
/// corrupt. Opening a file whose version does not match is an error, not a silent attempt
/// at best-effort reading: ADR-0008 already notes that an encoding change invalidates every
/// stored identity, so the correct response is to refuse and let the operator decide.
const SCHEMA_USER_VERSION: i32 = 6;

impl EventStore {
    /// Opens a store at `path`, creating the schema if it does not exist, scoped to `owner`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the file cannot be opened or the schema cannot be
    /// created.
    pub fn open(path: &Path, owner: UserId) -> Result<Self, StoreError> {
        let connection = Connection::open(path)?;
        Self::ensure_schema(&connection)?;
        Ok(Self { connection, owner })
    }

    fn ensure_schema(connection: &Connection) -> Result<(), StoreError> {
        // The primary key is `(owner_user, event_id)` rather than `event_id` alone:
        // ADR-0008 derives the identity from observed content only, so two owners observing
        // the same pull request state agree on the identity. A single-column PK would make
        // the second owner's write collide with the first owner's row and, since every read
        // path is scoped by `owner_user`, the second owner would see nothing while being
        // told "already recorded". That is silent data loss across the owner boundary; the
        // composite key makes dedup per-owner, which is what invariant 7 means in practice.
        let on_disk_version: i32 =
            connection.query_row("SELECT user_version FROM pragma_user_version", [], |row| {
                row.get(0)
            })?;

        match on_disk_version {
            0 => {
                // Fresh file: create at the current version. The PRAGMA is kept inside the
                // same execute_batch as the DDL, which is not a transaction: SQLite autocommits
                // each statement, so a crash between them can leave the tables created with
                // the version still behind (noted by the 2026-11-25 adversarial review of slice
                // 0025, which found the earlier comment here claiming atomicity it does not
                // have). That is harmless because every arm is `CREATE TABLE IF NOT EXISTS`
                // and re-entering the same arm is a no-op, so the next open finishes the job.
                // What makes this safe is the idempotent DDL, not the batching.
                connection.execute_batch(&format!(
                    "{EVENTS_DDL}
                     {REACTIONS_DDL}
                     {TASKS_DDL}
                     {TASK_TRANSITIONS_DDL}
                     {REPORTS_DDL}
                     {APPROVALS_DDL}
                     {APPROVAL_TRANSITIONS_DDL}
                     PRAGMA user_version = {SCHEMA_USER_VERSION};",
                ))?;
            }
            2 => {
                // Slice 0019 added `reactions`, slice 0025 the two task tables, slice 0031
                // `reports`, slice 0034 the two approval tables. A v2 file predates all of
                // them, so it gains all six in one step; every arm here is additive and
                // leaves existing rows untouched.
                connection.execute_batch(&format!(
                    "{REACTIONS_DDL}
                     {TASKS_DDL}
                     {TASK_TRANSITIONS_DDL}
                     {REPORTS_DDL}
                     {APPROVALS_DDL}
                     {APPROVAL_TRANSITIONS_DDL}
                     PRAGMA user_version = {SCHEMA_USER_VERSION};",
                ))?;
            }
            3 => {
                // Slice 0025 added the task tables; slice 0031 added `reports`; slice 0034
                // added the approval tables. Migration from v3 is additive and leaves
                // `events` and `reactions` rows untouched.
                connection.execute_batch(&format!(
                    "{TASKS_DDL}
                     {TASK_TRANSITIONS_DDL}
                     {REPORTS_DDL}
                     {APPROVALS_DDL}
                     {APPROVAL_TRANSITIONS_DDL}
                     PRAGMA user_version = {SCHEMA_USER_VERSION};",
                ))?;
            }
            4 => {
                // Slice 0031 added `reports`; slice 0034 added the approval tables.
                // Migration from v4 is additive and leaves earlier rows untouched.
                connection.execute_batch(&format!(
                    "{REPORTS_DDL}
                     {APPROVALS_DDL}
                     {APPROVAL_TRANSITIONS_DDL}
                     PRAGMA user_version = {SCHEMA_USER_VERSION};",
                ))?;
            }
            5 => {
                // Slice 0034 added the approval tables; migration from v5 is additive and
                // leaves every earlier table untouched.
                connection.execute_batch(&format!(
                    "{APPROVALS_DDL}
                     {APPROVAL_TRANSITIONS_DDL}
                     PRAGMA user_version = {SCHEMA_USER_VERSION};",
                ))?;
            }
            v if v == SCHEMA_USER_VERSION => {}
            v => {
                return Err(StoreError::SchemaVersionMismatch {
                    expected: SCHEMA_USER_VERSION,
                    found: v,
                });
            }
        }
        Ok(())
    }

    /// Who this store is scoped to.
    #[must_use]
    pub fn owner(&self) -> &UserId {
        &self.owner
    }

    /// Writes `observation` to the store.
    ///
    /// Owner scoping runs before the write: if the observation's attribution names a user
    /// other than this store's owner, nothing is persisted and [`StoreError::OwnerMismatch`]
    /// is returned. The check is on the submitted row (invariant 7), so a caller that tries
    /// to sidestep a wrapper still hits it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on an owner mismatch, a canonical encoding failure, or a
    /// SQLite error other than a primary key conflict (which is mapped to
    /// [`WriteOutcome::Duplicate`]).
    pub fn write(&self, observation: &PullRequestObservation) -> Result<WriteOutcome, StoreError> {
        if observation.attribution.user.as_str() != self.owner.as_str() {
            return Err(StoreError::OwnerMismatch {
                expected: self.owner.as_str().to_owned(),
                actual: observation.attribution.user.as_str().to_owned(),
            });
        }

        let event_id = observation.event_id()?;
        let payload = serde_json::to_string(&observation.pull_request)?;
        let agent = serde_json::to_string(&observation.attribution.agent)?;
        let observed_at = OffsetDateTime::now_utc().format(&Rfc3339)?;

        let result = self.connection.execute(
            "INSERT INTO events (event_id, owner_user, worker, agent, observed_at, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                event_id.as_str(),
                observation.attribution.user.as_str(),
                observation.attribution.worker.as_str(),
                agent,
                observed_at,
                payload,
            ],
        );

        match result {
            Ok(_) => Ok(WriteOutcome::Fresh),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.extended_code == SQLITE_CONSTRAINT_PRIMARYKEY =>
            {
                // The row for this identity and owner is already there. The first writer's
                // attribution and observed_at remain; this is "first-write-wins", the
                // contract the dedup scenario asserts.
                Ok(WriteOutcome::Duplicate)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Reads the observation with `event_id`, if there is one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a stored row the current code cannot
    /// decode.
    pub fn read(&self, event_id: &EventId) -> Result<Option<PullRequestObservation>, StoreError> {
        let maybe = self
            .connection
            .query_row(
                "SELECT owner_user, worker, agent, payload
                 FROM events
                 WHERE event_id = ?1 AND owner_user = ?2",
                params![event_id.as_str(), self.owner.as_str()],
                extract_strings,
            )
            .optional()?;
        maybe.map(decode_from_strings).transpose()
    }

    /// The most recent observation for the given pull-request number, by wall-clock write
    /// time, or `None` if no row exists for that number in this owner's scope.
    ///
    /// The polling loop uses this at task startup to seed its in-memory `prior` from the
    /// store, so a reactor can detect a transition whose two halves were observed in
    /// different process lifetimes (slice 0014 scenario 1, review finding from
    /// 2026-11-24). Filtering is on `json_extract(payload, '$.number')` because
    /// [`ObservedPullRequest`] carries the number in its JSON payload (serde's default for a
    /// newtype tuple struct is the bare inner value). There is no index on the extracted
    /// field: a watch tracks a handful of pull requests per operator and this runs once per
    /// target at startup, so a scan is fine. The multi-repository-same-number corner
    /// (`foo/bar#7` and `baz/qux#7` in the same store) returns whichever row was written
    /// last regardless of repository; ledgered, since `ObservedPullRequest` does not yet
    /// carry owner/repo.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a stored row the current code cannot
    /// decode.
    pub fn latest_for_number(
        &self,
        number: u64,
    ) -> Result<Option<ObservedPullRequest>, StoreError> {
        // SQLite integers are i64; a `PullRequestNumber` is non-zero but has no upper bound,
        // so a value past `i64::MAX` saturates to `i64::MAX` and matches nothing, which
        // yields `None` without crashing the query path.
        let number_i64 = i64::try_from(number).unwrap_or(i64::MAX);
        let row: Option<String> = self
            .connection
            .query_row(
                "SELECT payload
                 FROM events
                 WHERE owner_user = ?1
                   AND json_extract(payload, '$.number') = ?2
                 ORDER BY observed_at DESC
                 LIMIT 1",
                params![self.owner.as_str(), number_i64],
                |r| r.get(0),
            )
            .optional()?;
        match row {
            Some(payload) => Ok(Some(serde_json::from_str(&payload)?)),
            None => Ok(None),
        }
    }

    /// The most recent observation of a pull request number whose mergeable field is one
    /// of the settled values (`MERGEABLE` or `CONFLICTING`), skipping `UNKNOWN` rows.
    ///
    /// Slice 0015's merge-conflicts-cleared rule uses this to look past the immediate
    /// in-memory prior: GitHub returns `mergeable: null` (→ Unknown) for seconds-to-
    /// minutes after a push, and a single Unknown tick erases the preceding Conflicting
    /// evidence from the loop's `prior` cache (finding 1 of the 2026-11-25 review). The
    /// store still carries the earlier settled row, and this query returns it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a row the current code cannot decode.
    pub fn latest_settled_mergeable_for_number(
        &self,
        number: u64,
    ) -> Result<Option<ObservedPullRequest>, StoreError> {
        let number_i64 = i64::try_from(number).unwrap_or(i64::MAX);
        let row: Option<String> = self
            .connection
            .query_row(
                "SELECT payload
                 FROM events
                 WHERE owner_user = ?1
                   AND json_extract(payload, '$.number') = ?2
                   AND json_extract(payload, '$.mergeable') IN ('MERGEABLE', 'CONFLICTING')
                 ORDER BY observed_at DESC
                 LIMIT 1",
                params![self.owner.as_str(), number_i64],
                |r| r.get(0),
            )
            .optional()?;
        match row {
            Some(payload) => Ok(Some(serde_json::from_str(&payload)?)),
            None => Ok(None),
        }
    }

    /// All observations in this store, ordered by event identity.
    ///
    /// The order is deterministic, so a render over the result is the same bytes on every
    /// call. Owner-scoped in the query clause rather than filtered in Rust: a store opened
    /// for one owner cannot read rows another process wrote under a different owner, which
    /// matters once the team model lands.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a stored row the current code cannot
    /// decode.
    pub fn list(&self) -> Result<Vec<PullRequestObservation>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT owner_user, worker, agent, payload
             FROM events
             WHERE owner_user = ?1
             ORDER BY event_id ASC",
        )?;
        let rows: Vec<StoredColumns> = statement
            .query_map(params![self.owner.as_str()], extract_strings)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(decode_from_strings).collect()
    }

    /// Writes one reaction row (slice 0019).
    ///
    /// Owner scoping runs the same way as [`write`]: a row whose attribution names an owner
    /// other than this store's owner is refused with [`StoreError::OwnerMismatch`]. Reaction
    /// identity is derived from `(event_id, agent_id)`, so a retry of the same rule fire on
    /// the same observation returns [`WriteOutcome::Duplicate`] without a second row. One
    /// row per rule fire is invariant 6's atom: each rule is an operation accountable to its
    /// three identities.
    ///
    /// [`write`]: Self::write
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on an owner mismatch, a timestamp-format error, or a SQLite
    /// error other than a primary key conflict.
    pub fn write_reaction(&self, row: &ReactionRecord) -> Result<WriteOutcome, StoreError> {
        if row.attribution.user.as_str() != self.owner.as_str() {
            return Err(StoreError::OwnerMismatch {
                expected: self.owner.as_str().to_owned(),
                actual: row.attribution.user.as_str().to_owned(),
            });
        }
        let agent_id = match &row.attribution.agent {
            ExecutingAgent::Agent { id } => id.as_str().to_owned(),
            ExecutingAgent::NoAgent => {
                return Err(StoreError::MissingAgentId);
            }
        };
        let reaction_id = reaction_id(&row.event_id, &agent_id);
        let observed_at = OffsetDateTime::now_utc().format(&Rfc3339)?;
        let pr_number = i64::try_from(row.pr_number).unwrap_or(i64::MAX);
        let result = self.connection.execute(
            "INSERT INTO reactions (
                reaction_id, owner_user, worker, agent_id,
                pr_owner, pr_repo, pr_number, outcome, observed_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                reaction_id,
                row.attribution.user.as_str(),
                row.attribution.worker.as_str(),
                agent_id,
                row.pr_owner,
                row.pr_repo,
                pr_number,
                row.outcome.as_str(),
                observed_at,
            ],
        );
        match result {
            Ok(_) => Ok(WriteOutcome::Fresh),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.extended_code == SQLITE_CONSTRAINT_PRIMARYKEY =>
            {
                Ok(WriteOutcome::Duplicate)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// All reaction rows in this store, in reaction-id order.
    ///
    /// Deterministic order so a test can assert against the full set without sorting.
    /// Owner-scoped in the query clause the same way [`list`] is.
    ///
    /// [`list`]: Self::list
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a row the current code cannot decode.
    pub fn list_reactions(&self) -> Result<Vec<StoredReaction>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT reaction_id, owner_user, worker, agent_id,
                    pr_owner, pr_repo, pr_number, outcome, observed_at
             FROM reactions
             WHERE owner_user = ?1
             ORDER BY reaction_id ASC",
        )?;
        let rows = statement
            .query_map(params![self.owner.as_str()], |row| {
                Ok(StoredReactionColumns {
                    reaction_id: row.get(0)?,
                    owner: row.get(1)?,
                    worker: row.get(2)?,
                    agent_id: row.get(3)?,
                    pr_owner: row.get(4)?,
                    pr_repo: row.get(5)?,
                    pr_number: row.get(6)?,
                    outcome: row.get(7)?,
                    observed_at: row.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(decode_reaction).collect()
    }

    /// Writes one task row at the state the task currently holds (slice 0025).
    ///
    /// Owner scoping runs first, the same way [`write`] and [`write_reaction`] do it
    /// (invariant 7). The task identity is derived from the observation and the agent, so a
    /// retried dispatch of the same observation returns [`TaskWriteOutcome::Duplicate`] and
    /// the first row stands, which is what keeps a parked-and-retried tick from starting a
    /// second agent on the same pull request (ADR-0023).
    ///
    /// First-write-wins extends to the contract: description, capabilities and limits are
    /// the fields a caller chooses at dispatch, and a second caller asking for a different
    /// contract under the same identity gets [`TaskWriteOutcome::ContractMismatch`] without
    /// a row rewrite. Overwriting would make an operator edit of a rule's limits take effect
    /// retroactively on an already-queued attempt, which is not what first-write-wins means.
    /// Found by the 2026-11-25 adversarial review of slice 0025.
    ///
    /// [`write`]: Self::write
    /// [`write_reaction`]: Self::write_reaction
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on an owner mismatch, a task whose attribution names no agent,
    /// a value that does not fit a SQLite integer, a timestamp-format error, or a SQLite
    /// error other than a primary key conflict.
    pub fn write_task(&self, task: &Task) -> Result<TaskWriteOutcome, StoreError> {
        let attribution = task.attribution();
        if attribution.user.as_str() != self.owner.as_str() {
            return Err(StoreError::OwnerMismatch {
                expected: self.owner.as_str().to_owned(),
                actual: attribution.user.as_str().to_owned(),
            });
        }
        // `Task::queued` and `Task::rehydrate` both refuse a `NoAgent` attribution, so this
        // arm is unreachable through either constructor. It is checked anyway because this is
        // the boundary that writes the column, and invariant 6 is not a claim this crate
        // delegates.
        let ExecutingAgent::Agent { id: agent } = &attribution.agent else {
            return Err(StoreError::MissingAgentId);
        };
        let columns = state_columns(task.state())?;
        let context = task.repository_context();
        let limits = task.limits();
        let capabilities = serde_json::to_string(task.capabilities())?;
        let pr_number = fits_sqlite("pr_number", context.pull_request_number().get())?;
        let max_output_bytes = fits_sqlite("max_output_bytes", limits.max_output_bytes())?;
        let now = OffsetDateTime::now_utc().format(&Rfc3339)?;

        let result = self.connection.execute(
            "INSERT INTO tasks (
                task_id, owner_user, worker, agent_id, attempt, description,
                pr_owner, pr_repo, pr_number, head_sha, capabilities,
                wall_clock_secs, max_output_bytes, state, failure_reason,
                worker_pid, worker_start_time, worker_boot_id, created_at, updated_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20
            )",
            params![
                task.id().as_str(),
                attribution.user.as_str(),
                attribution.worker.as_str(),
                agent.as_str(),
                i64::from(task.attempt().get()),
                task.description().as_str(),
                context.owner(),
                context.repo(),
                pr_number,
                context.head_sha(),
                capabilities,
                i64::from(limits.wall_clock_secs()),
                max_output_bytes,
                columns.state,
                columns.failure_reason,
                columns.worker_pid,
                columns.worker_start_time,
                columns.worker_boot_id,
                now,
                now,
            ],
        );
        match result {
            Ok(_) => Ok(TaskWriteOutcome::Fresh),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.extended_code == SQLITE_CONSTRAINT_PRIMARYKEY =>
            {
                // A row at this identity already exists. First-write-wins keeps it, but the
                // caller is told whether their contract was the one stored or whether a
                // different contract was silently dropped. `read_task` is owner-scoped, so a
                // row belonging to another user would read as absent here and the duplicate
                // then means an identity collision across owners, which would be a corruption
                // rather than a benign re-dispatch; it is reported as `Duplicate` because the
                // store is scoped to one owner and the row belongs to that owner by
                // construction (the insert above checks `attribution.user == self.owner`).
                let stored = self.read_task(task.id())?;
                let matches_contract = stored.is_some_and(|row| {
                    row.description() == task.description()
                        && row.capabilities() == task.capabilities()
                        && row.limits() == task.limits()
                });
                if matches_contract {
                    Ok(TaskWriteOutcome::Duplicate)
                } else {
                    Ok(TaskWriteOutcome::ContractMismatch)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Reads the task with `id`, if this owner has one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a stored row the current build cannot
    /// decode into a domain value.
    pub fn read_task(&self, id: &TaskId) -> Result<Option<Task>, StoreError> {
        let maybe = self
            .connection
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE owner_user = ?1 AND task_id = ?2"),
                params![self.owner.as_str(), id.as_str()],
                extract_task_columns,
            )
            .optional()?;
        maybe.map(decode_task).transpose()
    }

    /// Every task in this owner's scope, in identity order.
    ///
    /// Deterministic order, so a render over the result is the same bytes on every call and a
    /// test can assert the full set without sorting.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a row the current build cannot decode.
    pub fn list_tasks(&self) -> Result<Vec<Task>, StoreError> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks WHERE owner_user = ?1 ORDER BY task_id ASC"
        ))?;
        let rows = statement
            .query_map(params![self.owner.as_str()], extract_task_columns)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(decode_task).collect()
    }

    /// Moves `task` to `to`, in the store and in memory, as one compare-and-swap.
    ///
    /// The legality of the pair is checked by the state machine first (invariant 11), then the
    /// update names the state **and the attempt** it expects to find. `rows_affected == 0` is a
    /// refusal, not a success: a transition computed against a stale read must not overwrite a
    /// newer one, and the M3 execution slice creates exactly that race between startup
    /// reconciliation and a live worker finishing its child. Matching the attempt as well as
    /// the state is what closes the retry loop's ABA window, since `Lost -> Queued -> Running`
    /// returns the task to a state an older handle may still be holding (ADR-0023 gives that
    /// loop its only cycle, which is why the window exists at all). The `task_transitions` row is written in the same
    /// SQLite transaction, so a crash cannot persist a state change whose evidence is missing.
    ///
    /// `task` is left untouched unless the store accepted the change, so an in-memory task
    /// never claims a state the file does not hold.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Transition`] for an illegal pair, [`StoreError::StaleTaskState`]
    /// if the stored state is not the one the task held, [`StoreError::NoSuchTask`] if no row
    /// exists for this owner, or a SQLite error.
    pub fn transition_task(&self, task: &mut Task, to: TaskState) -> Result<(), StoreError> {
        let from = task.state().kind();
        let from_attempt = task.attempt();
        let mut moved = task.clone();
        moved.transition(to)?;
        let now = OffsetDateTime::now_utc().format(&Rfc3339)?;

        let transaction = self.connection.unchecked_transaction()?;
        self.cas_and_log_transition(&transaction, &moved, from, from_attempt, &now)?;
        transaction.commit()?;
        *task = moved;
        Ok(())
    }

    /// The one guarded CAS-on-state-and-attempt that mutates `tasks.state`, plus the
    /// `task_transitions` insert that logs it. Both writers (the public
    /// [`Self::transition_task`] and the compound [`Self::write_report_and_transition_to_reported`])
    /// route through this so the single-writer half of invariant 13 (ADR-0026) is enforced
    /// by having literally one site holding the UPDATE statement. The script
    /// `scripts/lint-task-state-writer.mjs` reads the source and counts call-sites, not
    /// callers.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::StaleTaskState`] if the stored row moved under the caller,
    /// [`StoreError::NoSuchTask`] if no row exists under this owner, or a SQLite error.
    fn cas_and_log_transition(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        moved: &Task,
        from: TaskStateKind,
        from_attempt: Attempt,
        now: &str,
    ) -> Result<(), StoreError> {
        let columns = state_columns(moved.state())?;
        let updated = transaction.execute(
            "UPDATE tasks
                SET attempt = ?1, state = ?2, failure_reason = ?3,
                    worker_pid = ?4, worker_start_time = ?5, worker_boot_id = ?6,
                    updated_at = ?7
              WHERE owner_user = ?8 AND task_id = ?9 AND state = ?10 AND attempt = ?11",
            params![
                i64::from(moved.attempt().get()),
                columns.state,
                columns.failure_reason,
                columns.worker_pid,
                columns.worker_start_time,
                columns.worker_boot_id,
                now,
                self.owner.as_str(),
                moved.id().as_str(),
                from.as_str(),
                i64::from(from_attempt.get()),
            ],
        )?;
        if updated == 0 {
            // Dropping the transaction rolls it back. Which of the two reasons applies is
            // worth distinguishing: "someone moved it" and "it was never here" call for
            // different operator responses.
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE owner_user = ?1 AND task_id = ?2)",
                params![self.owner.as_str(), moved.id().as_str()],
                |row| row.get(0),
            )?;
            return Err(if exists {
                StoreError::StaleTaskState {
                    task_id: moved.id().as_str().to_owned(),
                    expected: from.as_str(),
                    expected_attempt: from_attempt.get(),
                }
            } else {
                StoreError::NoSuchTask {
                    task_id: moved.id().as_str().to_owned(),
                }
            });
        }
        // A primary key conflict here is unreachable while the compare-and-swap above
        // succeeds, since within one attempt each destination state is reached at most once.
        // It is left to surface as a SQLite error rather than mapped to a duplicate: if it
        // ever fires, the state machine and the log disagree, which is not a no-op.
        transaction.execute(
            "INSERT INTO task_transitions (
                owner_user, task_id, attempt, from_state, to_state, occurred_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                self.owner.as_str(),
                moved.id().as_str(),
                i64::from(moved.attempt().get()),
                from.as_str(),
                columns.state,
                now,
            ],
        )?;
        Ok(())
    }

    /// Inserts `report` and transitions `task` to [`TaskState::Reported`] in one SQLite
    /// transaction (slice 0031).
    ///
    /// The two writes share a transaction because the alternative is a window in which a
    /// crash leaves one but not the other: a `Running` task with a report row is not a
    /// legal state for reconciliation to recover from, and a `Reported` task with no
    /// report would be silent data loss of what the agent said. The `tasks` update is the
    /// same CAS-on-state-and-attempt the single writer uses (invariant 13), so this is
    /// still exactly one writer of `tasks.state` and `scripts/lint-task-state-writer.mjs`
    /// has nothing new to flag: it is the same `UPDATE tasks ... SET state` call inlined
    /// into a transaction with a sibling-table insert.
    ///
    /// The report's `task_id` and `attempt` must match the task's; a mismatch is a
    /// programming error on the caller's side and is refused.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Transition`] if the Running -> Reported edge is illegal for
    /// the task's current state, [`StoreError::StaleTaskState`] if the stored row moved
    /// under the caller, [`StoreError::NoSuchTask`] if no row exists under this owner,
    /// [`StoreError::ReportTaskMismatch`] if the report's `(task_id, attempt)` does not
    /// match the task's, or a SQLite error.
    //
    // `similar_names`: the `u_*_i` locals are typed from the schema's column names and are
    // only in scope for the one INSERT. `too_many_lines`: the SQL is a 17-column row, and
    // breaking the function would split a single transaction.
    #[allow(clippy::similar_names, clippy::too_many_lines)]
    pub fn write_report_and_transition_to_reported(
        &self,
        task: &mut Task,
        report: &AgentReport,
    ) -> Result<(), StoreError> {
        if report.task_id != *task.id() || report.attempt != task.attempt() {
            return Err(StoreError::ReportTaskMismatch {
                report_task_id: report.task_id.as_str().to_owned(),
                report_attempt: report.attempt.get(),
                task_id: task.id().as_str().to_owned(),
                task_attempt: task.attempt().get(),
            });
        }

        let from = task.state().kind();
        let from_attempt = task.attempt();
        let mut moved = task.clone();
        moved.transition(TaskState::Reported)?;
        let now = OffsetDateTime::now_utc().format(&Rfc3339)?;

        let denials_json = serde_json::to_string(&report.permission_denials)?;

        let transaction = self.connection.unchecked_transaction()?;

        // The guarded CAS and the transitions log go through the single-writer helper,
        // so the lint that counts UPDATE-sites sees exactly one.
        self.cas_and_log_transition(&transaction, &moved, from, from_attempt, &now)?;

        let duration_i = i64_from_u64("duration_ms", report.duration_ms)?;
        let cost_i = i64_from_u64("cost_micros_usd", report.cost_micros_usd)?;
        let u_in_i = i64_from_u64("usage_input", report.usage.input)?;
        let u_out_i = i64_from_u64("usage_output", report.usage.output)?;
        let u_cr_i = i64_from_u64("usage_cache_read", report.usage.cache_read)?;
        let u_cc_i = i64_from_u64("usage_cache_create", report.usage.cache_creation)?;

        transaction.execute(
            "INSERT INTO reports (
                owner_user, task_id, attempt, result_text, session_id, num_turns,
                duration_ms, cost_micros_usd, usage_input, usage_output,
                usage_cache_read, usage_cache_create, permission_denials, stop_reason,
                auth_mode, raw_envelope, created_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17
             )",
            params![
                self.owner.as_str(),
                report.task_id.as_str(),
                i64::from(report.attempt.get()),
                report.result_text,
                report.session_id,
                i64::from(report.num_turns),
                duration_i,
                cost_i,
                u_in_i,
                u_out_i,
                u_cr_i,
                u_cc_i,
                denials_json,
                report.stop_reason,
                report.auth_mode.as_str(),
                report.raw_envelope,
                now,
            ],
        )?;

        transaction.commit()?;
        *task = moved;
        Ok(())
    }

    /// The most recent report for a task, by attempt, under this store's owner.
    ///
    /// Owner-scoped: a different owner's report for the same `task_id` is not returned,
    /// which is invariant 7 applied to the reports table (slice 0031 scenario 2).
    ///
    /// Returns the highest-attempt row. A `Lost` attempt followed by a retry can leave
    /// two rows; the latest is what an operator wants when they ask "what did the agent
    /// say about this task".
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a row whose columns the current build
    /// cannot read.
    pub fn latest_report_for_task(
        &self,
        task_id: &TaskId,
    ) -> Result<Option<AgentReport>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT task_id, attempt, result_text, session_id, num_turns, duration_ms,
                    cost_micros_usd, usage_input, usage_output, usage_cache_read,
                    usage_cache_create, permission_denials, stop_reason, auth_mode,
                    raw_envelope
               FROM reports
              WHERE owner_user = ?1 AND task_id = ?2
              ORDER BY attempt DESC
              LIMIT 1",
        )?;
        let row = statement
            .query_row(
                params![self.owner.as_str(), task_id.as_str()],
                extract_report_columns,
            )
            .optional()?;
        row.map(decode_report).transpose()
    }

    /// The latest-attempt report for every task under this store's owner that has at
    /// least one report row, paired with the current `tasks` row for the same task id.
    ///
    /// Slice 0032's list surface. Ordered by `task_id` ascending to match
    /// [`Self::list_tasks`] and so stdout is stable across runs. Owner-scoped on both
    /// sides of the join (invariant 7); a report whose attempt predates the current
    /// `tasks.attempt` is still returned, because the operator's question is "what did
    /// the agent say", and the historical report is the answer even when a retry is in
    /// flight.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a row whose columns the current
    /// build cannot read.
    pub fn list_latest_reports(&self) -> Result<Vec<(Task, AgentReport)>, StoreError> {
        // Build a `t.`-qualified column list from `TASK_COLUMNS` to disambiguate the two
        // `task_id`/`owner_user` columns the join brings into scope.
        let task_select = TASK_COLUMNS
            .split(',')
            .map(|c| format!("t.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = self.connection.prepare(&format!(
            "SELECT {task_select},
                    r.task_id, r.attempt, r.result_text, r.session_id, r.num_turns,
                    r.duration_ms, r.cost_micros_usd, r.usage_input, r.usage_output,
                    r.usage_cache_read, r.usage_cache_create, r.permission_denials,
                    r.stop_reason, r.auth_mode, r.raw_envelope
               FROM reports r
               JOIN tasks t ON t.owner_user = r.owner_user AND t.task_id = r.task_id
              WHERE r.owner_user = ?1
                AND r.attempt = (SELECT MAX(attempt) FROM reports r2
                                  WHERE r2.owner_user = r.owner_user
                                    AND r2.task_id = r.task_id)
              ORDER BY r.task_id ASC"
        ))?;
        let rows = statement
            .query_map(params![self.owner.as_str()], |row| {
                let task_columns = extract_task_columns(row)?;
                let report_columns = extract_report_columns_offset(row, 18)?;
                Ok((task_columns, report_columns))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(task_cols, report_cols)| {
                let task = decode_task(task_cols)?;
                let report = decode_report(report_cols)?;
                Ok((task, report))
            })
            .collect()
    }

    /// Latest-attempt report and current task row for a single `task_id`, joined under
    /// the same contract as [`Self::list_latest_reports`].
    ///
    /// Slice 0032's `--task-id` surface. Shares the join with the list path so the two
    /// cannot disagree: an orphan report (a report row with no matching task row) is
    /// invisible to both, and a concurrent slice-0031 writer cannot leave the two reads
    /// out of sync the way separate `latest_report_for_task` + `read_task` calls would.
    /// The 2026-12-08 adversarial review of slice 0032 flagged both.
    ///
    /// Owner-scoped; a different owner's row for the same `task_id` is not returned.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a row whose columns the current
    /// build cannot read.
    pub fn latest_report_with_task(
        &self,
        task_id: &TaskId,
    ) -> Result<Option<(Task, AgentReport)>, StoreError> {
        let task_select = TASK_COLUMNS
            .split(',')
            .map(|c| format!("t.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = self.connection.prepare(&format!(
            "SELECT {task_select},
                    r.task_id, r.attempt, r.result_text, r.session_id, r.num_turns,
                    r.duration_ms, r.cost_micros_usd, r.usage_input, r.usage_output,
                    r.usage_cache_read, r.usage_cache_create, r.permission_denials,
                    r.stop_reason, r.auth_mode, r.raw_envelope
               FROM reports r
               JOIN tasks t ON t.owner_user = r.owner_user AND t.task_id = r.task_id
              WHERE r.owner_user = ?1 AND r.task_id = ?2
                AND r.attempt = (SELECT MAX(attempt) FROM reports r2
                                  WHERE r2.owner_user = r.owner_user
                                    AND r2.task_id = r.task_id)"
        ))?;
        let row = statement
            .query_row(params![self.owner.as_str(), task_id.as_str()], |row| {
                Ok((
                    extract_task_columns(row)?,
                    extract_report_columns_offset(row, 18)?,
                ))
            })
            .optional()?;
        let Some((task_cols, report_cols)) = row else {
            return Ok(None);
        };
        Ok(Some((decode_task(task_cols)?, decode_report(report_cols)?)))
    }

    /// Writes a pending approval row (slice 0034, ADR-0033).
    ///
    /// Idempotent by content: a second call for the same `(owner_user, approval_id)`
    /// returns the stored row rather than inserting a duplicate, and the first write's
    /// `created_at` is preserved. The approval identity derives from the task id, the
    /// attempt and the proposal's content hash, so two writes that agree on all three
    /// agree on the identity and the second finds this row.
    ///
    /// Owner scoping runs first (invariant 7): a row whose attribution names an owner
    /// other than this store's owner is refused with [`StoreError::OwnerMismatch`], and
    /// the attribution must name an agent (invariant 6).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on an owner mismatch, a missing agent id, or a SQLite error
    /// other than a primary-key conflict (which is mapped to a read-back of the stored
    /// row).
    pub fn record_approval_request(
        &self,
        approval: &ApprovalRequest,
    ) -> Result<ApprovalRequest, StoreError> {
        if approval.attribution().user.as_str() != self.owner.as_str() {
            return Err(StoreError::OwnerMismatch {
                expected: self.owner.as_str().to_owned(),
                actual: approval.attribution().user.as_str().to_owned(),
            });
        }
        if approval.state().kind() != ApprovalStateKind::Pending {
            return Err(StoreError::ApprovalNotPending {
                state: approval.state().kind().as_str(),
            });
        }
        let agent_id = match &approval.attribution().agent {
            ExecutingAgent::Agent { id } => id.as_str().to_owned(),
            ExecutingAgent::NoAgent => return Err(StoreError::ApprovalMissingAgentId),
        };

        let columns = approval_columns(approval);
        let result = self.connection.execute(
            "INSERT INTO approvals (
                owner_user, approval_id, task_id, attempt, proposal_bytes, proposal_digest,
                state, created_at, decided_at, decided_by, decision_reason,
                cancellation_cause, worker, agent_id
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
             )",
            params![
                self.owner.as_str(),
                approval.id().as_str(),
                approval.task_id().as_str(),
                i64::from(approval.attempt().get()),
                columns.proposal_bytes,
                columns.proposal_digest,
                columns.state,
                approval.created_at(),
                columns.decided_at,
                columns.decided_by,
                columns.decision_reason,
                columns.cancellation_cause,
                approval.attribution().worker.as_str(),
                agent_id,
            ],
        );

        match result {
            Ok(_) => Ok(approval.clone()),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.extended_code == SQLITE_CONSTRAINT_PRIMARYKEY =>
            {
                // A row for this identity is already there. Read it back so the caller
                // sees exactly what the store holds, including the original `created_at`.
                // Scenario 2's "the first write's created_at is preserved" turns on this.
                let existing = self.read_approval_by_id(approval.id())?;
                existing.ok_or_else(|| StoreError::ApprovalConcurrentDelete {
                    approval_id: approval.id().as_str().to_owned(),
                })
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Reads back the approval with `approval_id` under this store's owner, if any.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a stored row whose columns the current
    /// build cannot decode.
    fn read_approval_by_id(
        &self,
        approval_id: &ApprovalRequestId,
    ) -> Result<Option<ApprovalRequest>, StoreError> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {APPROVAL_COLUMNS}
               FROM approvals
              WHERE owner_user = ?1 AND approval_id = ?2",
        ))?;
        let row = statement
            .query_row(
                params![self.owner.as_str(), approval_id.as_str()],
                extract_approval_columns,
            )
            .optional()?;
        row.map(|cols| decode_approval(cols, &self.owner))
            .transpose()
    }

    /// The most recent approval for a task, by attempt, under this store's owner.
    ///
    /// Owner-scoped (invariant 7): a different owner's approval for the same task id is
    /// not returned. Ordered by `attempt DESC` with `created_at DESC` as a defense-in-depth
    /// tiebreaker (one approval per attempt by id construction, so a tie is unreachable
    /// through the public API).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a stored row the current code cannot
    /// decode.
    pub fn latest_approval_for_task(
        &self,
        task_id: &TaskId,
    ) -> Result<Option<ApprovalRequest>, StoreError> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {APPROVAL_COLUMNS}
               FROM approvals
              WHERE owner_user = ?1 AND task_id = ?2
              ORDER BY attempt DESC, created_at DESC
              LIMIT 1",
        ))?;
        let row = statement
            .query_row(
                params![self.owner.as_str(), task_id.as_str()],
                extract_approval_columns,
            )
            .optional()?;
        row.map(|cols| decode_approval(cols, &self.owner))
            .transpose()
    }

    /// The recorded transitions of one task, in the order they were applied.
    ///
    /// Ordered by insertion rather than by `occurred_at`, because two transitions can share a
    /// timestamp at this resolution and the order they happened in is the fact a reader wants.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on a SQLite error or a row whose state columns the current
    /// build cannot read.
    pub fn task_transitions(&self, id: &TaskId) -> Result<Vec<RecordedTransition>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT attempt, from_state, to_state, occurred_at
               FROM task_transitions
              WHERE owner_user = ?1 AND task_id = ?2
              ORDER BY rowid ASC",
        )?;
        let rows = statement
            .query_map(params![self.owner.as_str(), id.as_str()], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(attempt, from, to, occurred_at)| {
                Ok(RecordedTransition {
                    attempt: decode_attempt(attempt)?,
                    from: TaskStateKind::parse(&from).map_err(StoredTaskError::from)?,
                    to: TaskStateKind::parse(&to).map_err(StoredTaskError::from)?,
                    occurred_at,
                })
            })
            .collect()
    }
}

/// One rule-fire the poll loop submits for persistence (slice 0019).
///
/// Built by the poll loop out of the reactor's attribution and the tick's observation
/// identity. Not derived from a `ReactionReceipt` directly: the react crate's receipt type
/// carries kind-specific payload the slice 0019 schema deliberately omits, so the carrier
/// here is narrower.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionRecord {
    /// The three identities accountable for this reaction. The `agent` field must be an
    /// [`ExecutingAgent::Agent`]; a `NoAgent` attribution returns [`StoreError::MissingAgentId`].
    pub attribution: Attribution,
    /// The pull request's owner (e.g. "octo-org").
    pub pr_owner: String,
    /// The pull request's repo (e.g. "contributron").
    pub pr_repo: String,
    /// The pull request's number.
    pub pr_number: u64,
    /// What the rule did.
    pub outcome: ReactionRecordOutcome,
    /// The identity of the observation this reaction fired against. Pairs with `agent_id`
    /// to form the reaction's own identity.
    pub event_id: EventId,
}

/// What a persisted reaction was (slice 0019).
///
/// Only `Posted` and `AlreadySettled` are persisted: `NotApplicable` has no operation to
/// record, and `Failed` never completed an operation against the provider (the error
/// surfaces on the tick stream instead). The variants here mirror the two success cases of
/// [`contributron_poll::ReactionReport`] rather than re-exporting that type so the store
/// crate keeps its dependency direction (store → domain, never store → poll).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReactionRecordOutcome {
    /// The rule performed a write against the provider.
    Posted,
    /// The rule confirmed the desired state was already in place; no write.
    AlreadySettled,
}

impl ReactionRecordOutcome {
    /// Column text written to the `outcome` column, and parsed back by `list_reactions`.
    fn as_str(self) -> &'static str {
        match self {
            Self::Posted => "posted",
            Self::AlreadySettled => "already-settled",
        }
    }

    fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "posted" => Ok(Self::Posted),
            "already-settled" => Ok(Self::AlreadySettled),
            other => Err(StoreError::UnknownReactionOutcome {
                value: other.to_owned(),
            }),
        }
    }
}

/// A reaction row read back from the store (slice 0019 round-trip surface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredReaction {
    /// The derived reaction identity.
    pub reaction_id: String,
    /// The three identities, reconstructed from the stored columns.
    pub attribution: Attribution,
    /// The pull request's owner.
    pub pr_owner: String,
    /// The pull request's repo.
    pub pr_repo: String,
    /// The pull request's number.
    pub pr_number: u64,
    /// What the rule did.
    pub outcome: ReactionRecordOutcome,
    /// The timestamp the row was written with.
    pub observed_at: String,
}

struct StoredReactionColumns {
    reaction_id: String,
    owner: String,
    worker: String,
    agent_id: String,
    pr_owner: String,
    pr_repo: String,
    pr_number: i64,
    outcome: String,
    observed_at: String,
}

fn decode_reaction(columns: StoredReactionColumns) -> Result<StoredReaction, StoreError> {
    let pr_number = u64::try_from(columns.pr_number).map_err(|_| StoreError::NegativePrNumber {
        value: columns.pr_number,
    })?;
    let attribution = Attribution {
        user: UserId::new(columns.owner)?,
        worker: WorkerId::new(columns.worker)?,
        agent: ExecutingAgent::Agent {
            id: contributron_domain::actor::AgentId::new(columns.agent_id)?,
        },
    };
    Ok(StoredReaction {
        reaction_id: columns.reaction_id,
        attribution,
        pr_owner: columns.pr_owner,
        pr_repo: columns.pr_repo,
        pr_number,
        outcome: ReactionRecordOutcome::parse(&columns.outcome)?,
        observed_at: columns.observed_at,
    })
}

/// Derives the reaction identity from `(event_id, agent_id)`: SHA-256 over
/// `"{event_id}:{agent_id}"`, which is the same derivation [`contributron_domain::task::TaskId`]
/// uses and the reason that hasher now lives in one place (slice 0025). The colon separator
/// cannot appear inside an `event_id` (lowercase hex only) and the react crate's agent id
/// literals are `rule:*` strings whose own colon is part of the identity namespace, so there
/// is no ambiguity.
///
/// Stored rows are keyed on this value, so it must keep producing the digests it produced
/// before the extraction. `crates/store/tests/reactions.rs` pins one.
fn reaction_id(event_id: &EventId, agent_id: &str) -> String {
    digest::of_pair(event_id.as_str(), agent_id)
}

struct StoredColumns {
    owner: String,
    worker: String,
    agent_json: String,
    payload_json: String,
}

fn extract_strings(row: &Row<'_>) -> rusqlite::Result<StoredColumns> {
    Ok(StoredColumns {
        owner: row.get(0)?,
        worker: row.get(1)?,
        agent_json: row.get(2)?,
        payload_json: row.get(3)?,
    })
}

fn decode_from_strings(columns: StoredColumns) -> Result<PullRequestObservation, StoreError> {
    let pull_request: ObservedPullRequest = serde_json::from_str(&columns.payload_json)?;
    let agent: ExecutingAgent = serde_json::from_str(&columns.agent_json)?;
    let attribution = Attribution {
        user: UserId::new(columns.owner)?,
        worker: WorkerId::new(columns.worker)?,
        agent,
    };
    Ok(PullRequestObservation::new(attribution, pull_request))
}

/// Every column `decode_task` reads, in the order [`extract_task_columns`] expects them.
/// Named once so the two query sites cannot drift from the extractor.
const TASK_COLUMNS: &str = "task_id, owner_user, worker, agent_id, attempt, description, \
     pr_owner, pr_repo, pr_number, head_sha, capabilities, wall_clock_secs, \
     max_output_bytes, state, failure_reason, worker_pid, worker_start_time, worker_boot_id";

/// One recorded step of a task's lifecycle (slice 0025).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedTransition {
    /// Which attempt the task was on after the transition was applied.
    pub attempt: Attempt,
    /// The state it left.
    pub from: TaskStateKind,
    /// The state it entered.
    pub to: TaskStateKind,
    /// When, as RFC 3339.
    pub occurred_at: String,
}

/// A stored task row that no domain value can be built from.
///
/// Every variant is a loud refusal rather than a best-effort reading. A task row whose state
/// cannot be decoded is a task that must not be acted on: ADR-0023's whole point is that the
/// state decides whether a retry is correct.
#[derive(Debug, thiserror::Error)]
pub enum StoredTaskError {
    /// The `task_id` column was not a well-formed identity.
    #[error(transparent)]
    Id(#[from] MalformedTaskId),
    /// The `attempt` column was zero.
    #[error(transparent)]
    Attempt(#[from] ZeroAttempt),
    /// The `state` column held an unknown value.
    #[error(transparent)]
    State(#[from] UnknownTaskState),
    /// A column that must carry a value was blank.
    #[error(transparent)]
    Field(#[from] BlankTaskField),
    /// A stored limit was zero.
    #[error(transparent)]
    Limits(#[from] InvalidTaskLimits),
    /// The stored liveness columns did not identify a worker.
    #[error(transparent)]
    Liveness(#[from] InvalidWorkerLiveness),
    /// The `pr_number` column was zero.
    #[error(transparent)]
    PrNumber(#[from] InvalidPullRequestNumber),
    /// The row's attribution named no agent.
    #[error(transparent)]
    NoAgent(#[from] TaskWithoutAgent),
    /// The combination of columns is one no task can hold: a `running` row missing its
    /// worker, a terminal row still carrying one, a `failed` row with no reason.
    #[error("a stored {state} row {problem}")]
    Shape {
        /// The row's state.
        state: &'static str,
        /// What was wrong with it.
        problem: &'static str,
    },
}

/// The state-dependent columns of a task row.
struct StateColumns {
    state: &'static str,
    failure_reason: Option<String>,
    worker_pid: Option<i64>,
    worker_start_time: Option<i64>,
    worker_boot_id: Option<String>,
}

/// Projects a [`TaskState`] onto its columns.
///
/// The liveness columns are `Some` exactly when the state is `Running` and the failure reason
/// exactly when it is `Failed`, because both live inside their variant. That is what makes
/// "a terminal row never carries a pid that outlived its meaning" structural rather than a
/// clearing step someone has to remember (ADR-0024 consequence 2).
fn state_columns(state: &TaskState) -> Result<StateColumns, StoreError> {
    let failure_reason = match state.failure_reason() {
        Some(reason) => Some(serde_json::to_string(reason)?),
        None => None,
    };
    let (worker_pid, worker_start_time, worker_boot_id) = match state.worker() {
        Some(worker) => (
            Some(i64::from(worker.pid())),
            Some(fits_sqlite("worker_start_time", worker.start_time_ticks())?),
            Some(worker.boot_id().to_owned()),
        ),
        None => (None, None, None),
    };
    Ok(StateColumns {
        state: state.kind().as_str(),
        failure_reason,
        worker_pid,
        worker_start_time,
        worker_boot_id,
    })
}

/// Narrows an unsigned value to SQLite's integer, naming the field if it does not fit.
///
/// Saturating would store a different number than the caller passed, which for a limit means
/// silently relaxing it.
fn fits_sqlite(what: &'static str, value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::OutOfRange { what, value })
}

struct StoredTaskColumns {
    task_id: String,
    owner: String,
    worker: String,
    agent_id: String,
    attempt: i64,
    description: String,
    pr_owner: String,
    pr_repo: String,
    pr_number: i64,
    head_sha: String,
    capabilities: String,
    wall_clock_secs: i64,
    max_output_bytes: i64,
    state: String,
    failure_reason: Option<String>,
    worker_pid: Option<i64>,
    worker_start_time: Option<i64>,
    worker_boot_id: Option<String>,
}

/// The fifteen columns one `reports` row decodes from, in their stored order.
type StoredReportColumns = (
    String, // 0 task_id
    i64,    // 1 attempt
    String, // 2 result_text
    String, // 3 session_id
    i64,    // 4 num_turns
    i64,    // 5 duration_ms
    i64,    // 6 cost_micros_usd
    i64,    // 7 usage_input
    i64,    // 8 usage_output
    i64,    // 9 usage_cache_read
    i64,    // 10 usage_cache_create
    String, // 11 permission_denials (JSON)
    String, // 12 stop_reason
    String, // 13 auth_mode
    String, // 14 raw_envelope
);

fn extract_report_columns(row: &Row<'_>) -> rusqlite::Result<StoredReportColumns> {
    extract_report_columns_offset(row, 0)
}

fn extract_report_columns_offset(
    row: &Row<'_>,
    base: usize,
) -> rusqlite::Result<StoredReportColumns> {
    // `saturating_add` keeps clippy's `arithmetic_side_effects` happy; the caller only
    // ever passes a small literal base and these offsets fit in any real column index.
    let at = |offset: usize| base.saturating_add(offset);
    Ok((
        row.get(at(0))?,
        row.get(at(1))?,
        row.get(at(2))?,
        row.get(at(3))?,
        row.get(at(4))?,
        row.get(at(5))?,
        row.get(at(6))?,
        row.get(at(7))?,
        row.get(at(8))?,
        row.get(at(9))?,
        row.get(at(10))?,
        row.get(at(11))?,
        row.get(at(12))?,
        row.get(at(13))?,
        row.get(at(14))?,
    ))
}

// `similar_names`: the `u_*_i` locals mirror the schema's column names and are only
// in scope for the one decode.
#[allow(clippy::similar_names)]
fn decode_report(columns: StoredReportColumns) -> Result<AgentReport, StoreError> {
    let (
        task_id_s,
        attempt_i,
        result_text,
        session_id,
        num_turns_i,
        duration_i,
        cost_i,
        u_in_i,
        u_out_i,
        u_cr_i,
        u_cc_i,
        denials_json,
        stop_reason,
        auth_mode_s,
        raw_envelope,
    ) = columns;

    let task_id = TaskId::from_stored(task_id_s).map_err(StoredTaskError::from)?;
    let attempt = decode_attempt(attempt_i)?;
    let num_turns = u32::try_from(num_turns_i).map_err(|_| StoreError::OutOfRange {
        what: "num_turns",
        value: u64::try_from(num_turns_i).unwrap_or(0),
    })?;
    let duration_ms = u64::try_from(duration_i).map_err(|_| StoreError::OutOfRange {
        what: "duration_ms",
        value: u64::try_from(duration_i).unwrap_or(0),
    })?;
    let cost_micros_usd = u64::try_from(cost_i).map_err(|_| StoreError::OutOfRange {
        what: "cost_micros_usd",
        value: u64::try_from(cost_i).unwrap_or(0),
    })?;
    let usage = TokenUsage {
        input: u64::try_from(u_in_i).map_err(|_| StoreError::OutOfRange {
            what: "usage_input",
            value: u64::try_from(u_in_i).unwrap_or(0),
        })?,
        output: u64::try_from(u_out_i).map_err(|_| StoreError::OutOfRange {
            what: "usage_output",
            value: u64::try_from(u_out_i).unwrap_or(0),
        })?,
        cache_read: u64::try_from(u_cr_i).map_err(|_| StoreError::OutOfRange {
            what: "usage_cache_read",
            value: u64::try_from(u_cr_i).unwrap_or(0),
        })?,
        cache_creation: u64::try_from(u_cc_i).map_err(|_| StoreError::OutOfRange {
            what: "usage_cache_create",
            value: u64::try_from(u_cc_i).unwrap_or(0),
        })?,
    };
    let permission_denials: Vec<String> = serde_json::from_str(&denials_json)?;
    let auth_mode = AuthMode::from_stored(&auth_mode_s)?;

    Ok(AgentReport {
        task_id,
        attempt,
        auth_mode,
        result_text,
        session_id,
        num_turns,
        duration_ms,
        cost_micros_usd,
        usage,
        permission_denials,
        stop_reason,
        raw_envelope,
    })
}

fn extract_task_columns(row: &Row<'_>) -> rusqlite::Result<StoredTaskColumns> {
    Ok(StoredTaskColumns {
        task_id: row.get(0)?,
        owner: row.get(1)?,
        worker: row.get(2)?,
        agent_id: row.get(3)?,
        attempt: row.get(4)?,
        description: row.get(5)?,
        pr_owner: row.get(6)?,
        pr_repo: row.get(7)?,
        pr_number: row.get(8)?,
        head_sha: row.get(9)?,
        capabilities: row.get(10)?,
        wall_clock_secs: row.get(11)?,
        max_output_bytes: row.get(12)?,
        state: row.get(13)?,
        failure_reason: row.get(14)?,
        worker_pid: row.get(15)?,
        worker_start_time: row.get(16)?,
        worker_boot_id: row.get(17)?,
    })
}

/// Narrows a `u64` to SQLite's `i64`, naming which field was out of range.
fn i64_from_u64(what: &'static str, value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::OutOfRange { what, value })
}

fn decode_attempt(value: i64) -> Result<Attempt, StoredTaskError> {
    let narrowed = u32::try_from(value).map_err(|_| StoredTaskError::Shape {
        state: "task",
        problem: "has an attempt counter outside the representable range",
    })?;
    Ok(Attempt::from_stored(narrowed)?)
}

fn decode_task(columns: StoredTaskColumns) -> Result<Task, StoreError> {
    let kind = TaskStateKind::parse(&columns.state).map_err(StoredTaskError::from)?;
    let state = decode_task_state(
        kind,
        columns.failure_reason,
        columns.worker_pid,
        columns.worker_start_time,
        columns.worker_boot_id,
    )?;
    let number = u64::try_from(columns.pr_number).map_err(|_| StoredTaskError::Shape {
        state: "task",
        problem: "has a negative pull request number",
    })?;
    let wall_clock_secs =
        u32::try_from(columns.wall_clock_secs).map_err(|_| StoredTaskError::Shape {
            state: "task",
            problem: "has a wall clock limit outside the representable range",
        })?;
    let max_output_bytes =
        u64::try_from(columns.max_output_bytes).map_err(|_| StoredTaskError::Shape {
            state: "task",
            problem: "has a negative output limit",
        })?;
    let snapshot = TaskSnapshot {
        id: TaskId::from_stored(columns.task_id).map_err(StoredTaskError::from)?,
        attempt: decode_attempt(columns.attempt)?,
        description: TaskDescription::new(columns.description).map_err(StoredTaskError::from)?,
        repository_context: RepositoryContext::new(
            columns.pr_owner,
            columns.pr_repo,
            PullRequestNumber::new(number).map_err(StoredTaskError::from)?,
            columns.head_sha,
        )
        .map_err(StoredTaskError::from)?,
        capabilities: serde_json::from_str::<CapabilitySet>(&columns.capabilities)?,
        limits: TaskLimits::new(wall_clock_secs, max_output_bytes)
            .map_err(StoredTaskError::from)?,
        attribution: Attribution {
            user: UserId::new(columns.owner)?,
            worker: WorkerId::new(columns.worker)?,
            agent: ExecutingAgent::Agent {
                id: contributron_domain::actor::AgentId::new(columns.agent_id)?,
            },
        },
        state,
    };
    Ok(Task::rehydrate(snapshot).map_err(StoredTaskError::from)?)
}

/// Rebuilds a [`TaskState`] from the state column and the four state-dependent ones.
///
/// Total in both directions: a `running` row must carry all three liveness columns and no
/// failure reason, a `failed` row must carry a reason and no liveness, and the three
/// data-free states must carry neither. Any other combination is a corrupted row, and
/// reading it as the nearest valid state would mean acting on a task whose owner is unknown.
fn decode_task_state(
    kind: TaskStateKind,
    failure_reason: Option<String>,
    worker_pid: Option<i64>,
    worker_start_time: Option<i64>,
    worker_boot_id: Option<String>,
) -> Result<TaskState, StoreError> {
    let carries_liveness =
        worker_pid.is_some() || worker_start_time.is_some() || worker_boot_id.is_some();
    match kind {
        TaskStateKind::Running => {
            if failure_reason.is_some() {
                return Err(StoredTaskError::Shape {
                    state: "running",
                    problem: "carries a failure reason",
                }
                .into());
            }
            let (Some(pid), Some(start_time), Some(boot_id)) =
                (worker_pid, worker_start_time, worker_boot_id)
            else {
                return Err(StoredTaskError::Shape {
                    state: "running",
                    problem: "is missing one of its worker columns",
                }
                .into());
            };
            let pid = u32::try_from(pid).map_err(|_| StoredTaskError::Shape {
                state: "running",
                problem: "has a pid outside the representable range",
            })?;
            let start_time = u64::try_from(start_time).map_err(|_| StoredTaskError::Shape {
                state: "running",
                problem: "has a negative worker start time",
            })?;
            let worker =
                WorkerLiveness::new(pid, start_time, boot_id).map_err(StoredTaskError::from)?;
            Ok(TaskState::Running { worker })
        }
        TaskStateKind::Failed => {
            if carries_liveness {
                return Err(StoredTaskError::Shape {
                    state: "failed",
                    problem: "still carries its worker columns",
                }
                .into());
            }
            let Some(reason) = failure_reason else {
                return Err(StoredTaskError::Shape {
                    state: "failed",
                    problem: "is missing its failure reason",
                }
                .into());
            };
            Ok(TaskState::Failed {
                reason: serde_json::from_str::<FailureReason>(&reason)?,
            })
        }
        TaskStateKind::Queued | TaskStateKind::Reported | TaskStateKind::Lost => {
            if carries_liveness || failure_reason.is_some() {
                return Err(StoredTaskError::Shape {
                    state: kind.as_str(),
                    problem: "carries columns only another state can hold",
                }
                .into());
            }
            Ok(match kind {
                TaskStateKind::Queued => TaskState::Queued,
                TaskStateKind::Reported => TaskState::Reported,
                _ => TaskState::Lost,
            })
        }
    }
}

/// The columns an approvals row stores and decodes from, named once so the two query
/// sites cannot drift from the extractor.
const APPROVAL_COLUMNS: &str = "approval_id, task_id, attempt, proposal_bytes, proposal_digest, \
    state, created_at, decided_at, decided_by, decision_reason, cancellation_cause, worker, \
    agent_id";

/// A stored approvals row that no domain value can be built from.
///
/// Every variant is a loud refusal rather than a best-effort reading, same shape as
/// [`StoredTaskError`]. An approval whose identity, state or shape cannot be decoded is
/// one that must not be acted on; an operator reading an approval list needs the truth,
/// not a default.
#[derive(Debug, thiserror::Error)]
pub enum StoredApprovalError {
    /// The `approval_id` column was not a well-formed identity.
    #[error(transparent)]
    Id(#[from] MalformedApprovalRequestId),
    /// The `task_id` column was not a well-formed identity.
    #[error(transparent)]
    TaskId(#[from] MalformedTaskId),
    /// The `attempt` column was zero.
    #[error(transparent)]
    Attempt(#[from] ZeroAttempt),
    /// The `state` column held an unknown value.
    #[error(transparent)]
    State(#[from] UnknownApprovalState),
    /// The `proposal_digest` column was not a well-formed digest.
    #[error(transparent)]
    Digest(#[from] MalformedProposalDigest),
    /// The `proposal_bytes` column was empty, which the domain refuses.
    #[error(transparent)]
    Blank(#[from] BlankApprovalField),
    /// The row disagreed with itself at the identity or digest level.
    #[error(transparent)]
    Rehydrate(#[from] ApprovalRehydrationError),
    /// The combination of state and decision columns is one no approval can hold: a
    /// `pending` row carrying `decided_at`, a terminal row missing it, a `rejected` row
    /// with no reason, a `cancelled` row with no cause.
    #[error("a stored {state} approval row {problem}")]
    Shape {
        /// The row's state.
        state: &'static str,
        /// What was wrong with it.
        problem: &'static str,
    },
    /// The stored `cancellation_cause` column held an unknown value.
    #[error("unknown cancellation cause in stored row: {value:?}")]
    UnknownCancellationCause {
        /// The unrecognised column value.
        value: String,
    },
    /// The row's attempt counter was outside the representable range.
    #[error("stored approval row has an attempt counter outside the representable range")]
    AttemptRange,
    /// A column that must be non-empty was blank in the row.
    #[error("stored approval row has an empty {field:?} column")]
    Empty {
        /// The column that was unexpectedly empty.
        field: &'static str,
    },
}

/// The state-dependent columns of an approvals row.
struct ApprovalColumns {
    proposal_bytes: Vec<u8>,
    proposal_digest: String,
    state: &'static str,
    decided_at: Option<String>,
    decided_by: Option<String>,
    decision_reason: Option<String>,
    cancellation_cause: Option<String>,
}

fn approval_columns(approval: &ApprovalRequest) -> ApprovalColumns {
    let (decided_at, decided_by, decision_reason, cancellation_cause) = match approval.state() {
        ApprovalState::Pending => (None, None, None, None),
        ApprovalState::Approved {
            operator,
            decided_at,
        } => (
            Some(decided_at.clone()),
            Some(operator.as_str().to_owned()),
            None,
            None,
        ),
        ApprovalState::Rejected {
            operator,
            decided_at,
            reason,
        } => (
            Some(decided_at.clone()),
            Some(operator.as_str().to_owned()),
            Some(reason.clone()),
            None,
        ),
        ApprovalState::Expired { decided_at } => (Some(decided_at.clone()), None, None, None),
        ApprovalState::Cancelled { decided_at, cause } => (
            Some(decided_at.clone()),
            None,
            None,
            Some(cancellation_cause_str(*cause).to_owned()),
        ),
    };
    ApprovalColumns {
        proposal_bytes: approval.proposal().bytes().to_vec(),
        proposal_digest: approval.proposal_digest().as_str().to_owned(),
        state: approval.state().kind().as_str(),
        decided_at,
        decided_by,
        decision_reason,
        cancellation_cause,
    }
}

fn cancellation_cause_str(cause: contributron_domain::approval::CancellationCause) -> &'static str {
    use contributron_domain::approval::CancellationCause as C;
    match cause {
        C::TaskTerminated => "task-terminated",
        C::OperatorCancelled => "operator-cancelled",
    }
}

fn parse_cancellation_cause(
    value: &str,
) -> Result<contributron_domain::approval::CancellationCause, StoredApprovalError> {
    use contributron_domain::approval::CancellationCause as C;
    match value {
        "task-terminated" => Ok(C::TaskTerminated),
        "operator-cancelled" => Ok(C::OperatorCancelled),
        other => Err(StoredApprovalError::UnknownCancellationCause {
            value: other.to_owned(),
        }),
    }
}

/// The thirteen columns one `approvals` row decodes from, in the order
/// [`APPROVAL_COLUMNS`] lists.
struct StoredApprovalColumns {
    approval_id: String,
    task_id: String,
    attempt: i64,
    proposal_bytes: Vec<u8>,
    proposal_digest: String,
    state: String,
    created_at: String,
    decided_at: Option<String>,
    decided_by: Option<String>,
    decision_reason: Option<String>,
    cancellation_cause: Option<String>,
    worker: String,
    agent_id: String,
}

fn extract_approval_columns(row: &Row<'_>) -> rusqlite::Result<StoredApprovalColumns> {
    Ok(StoredApprovalColumns {
        approval_id: row.get(0)?,
        task_id: row.get(1)?,
        attempt: row.get(2)?,
        proposal_bytes: row.get(3)?,
        proposal_digest: row.get(4)?,
        state: row.get(5)?,
        created_at: row.get(6)?,
        decided_at: row.get(7)?,
        decided_by: row.get(8)?,
        decision_reason: row.get(9)?,
        cancellation_cause: row.get(10)?,
        worker: row.get(11)?,
        agent_id: row.get(12)?,
    })
}

fn decode_approval(
    columns: StoredApprovalColumns,
    owner: &UserId,
) -> Result<ApprovalRequest, StoreError> {
    let id =
        ApprovalRequestId::from_stored(columns.approval_id).map_err(StoredApprovalError::from)?;
    let task_id = TaskId::from_stored(columns.task_id).map_err(StoredApprovalError::TaskId)?;
    let attempt_u =
        u32::try_from(columns.attempt).map_err(|_| StoredApprovalError::AttemptRange)?;
    let attempt = Attempt::from_stored(attempt_u).map_err(StoredApprovalError::from)?;
    let proposal = Proposal::new(columns.proposal_bytes).map_err(StoredApprovalError::from)?;
    let proposal_digest =
        ProposalDigest::from_stored(columns.proposal_digest).map_err(StoredApprovalError::from)?;
    let state_kind = ApprovalStateKind::parse(&columns.state).map_err(StoredApprovalError::from)?;
    let state = decode_approval_state(
        state_kind,
        columns.decided_at,
        columns.decided_by,
        columns.decision_reason,
        columns.cancellation_cause,
    )?;
    if columns.worker.trim().is_empty() {
        return Err(StoredApprovalError::Empty { field: "worker" }.into());
    }
    if columns.agent_id.trim().is_empty() {
        return Err(StoredApprovalError::Empty { field: "agent_id" }.into());
    }
    let snapshot = ApprovalSnapshot {
        id,
        task_id,
        attempt,
        proposal,
        proposal_digest,
        state,
        created_at: columns.created_at,
        attribution: Attribution {
            user: owner.clone(),
            worker: WorkerId::new(columns.worker)?,
            agent: ExecutingAgent::Agent {
                id: contributron_domain::actor::AgentId::new(columns.agent_id)?,
            },
        },
    };
    Ok(ApprovalRequest::rehydrate(snapshot).map_err(StoredApprovalError::from)?)
}

fn decode_approval_state(
    kind: ApprovalStateKind,
    decided_at: Option<String>,
    decided_by: Option<String>,
    decision_reason: Option<String>,
    cancellation_cause: Option<String>,
) -> Result<ApprovalState, StoreError> {
    match kind {
        ApprovalStateKind::Pending => {
            if decided_at.is_some()
                || decided_by.is_some()
                || decision_reason.is_some()
                || cancellation_cause.is_some()
            {
                return Err(StoredApprovalError::Shape {
                    state: "pending",
                    problem: "carries decision metadata",
                }
                .into());
            }
            Ok(ApprovalState::Pending)
        }
        ApprovalStateKind::Approved => {
            let (Some(decided_at), Some(by)) = (decided_at, decided_by) else {
                return Err(StoredApprovalError::Shape {
                    state: "approved",
                    problem: "is missing its operator or decided_at",
                }
                .into());
            };
            if decision_reason.is_some() || cancellation_cause.is_some() {
                return Err(StoredApprovalError::Shape {
                    state: "approved",
                    problem: "carries a reason or cancellation cause",
                }
                .into());
            }
            Ok(ApprovalState::Approved {
                operator: UserId::new(by)?,
                decided_at,
            })
        }
        ApprovalStateKind::Rejected => {
            let (Some(decided_at), Some(by), Some(reason)) =
                (decided_at, decided_by, decision_reason)
            else {
                return Err(StoredApprovalError::Shape {
                    state: "rejected",
                    problem: "is missing its operator, decided_at or reason",
                }
                .into());
            };
            if cancellation_cause.is_some() {
                return Err(StoredApprovalError::Shape {
                    state: "rejected",
                    problem: "carries a cancellation cause",
                }
                .into());
            }
            Ok(ApprovalState::Rejected {
                operator: UserId::new(by)?,
                decided_at,
                reason,
            })
        }
        ApprovalStateKind::Expired => {
            let Some(decided_at) = decided_at else {
                return Err(StoredApprovalError::Shape {
                    state: "expired",
                    problem: "is missing its decided_at",
                }
                .into());
            };
            if decided_by.is_some() || decision_reason.is_some() || cancellation_cause.is_some() {
                return Err(StoredApprovalError::Shape {
                    state: "expired",
                    problem: "carries an operator, reason or cancellation cause",
                }
                .into());
            }
            Ok(ApprovalState::Expired { decided_at })
        }
        ApprovalStateKind::Cancelled => {
            let (Some(decided_at), Some(cause)) = (decided_at, cancellation_cause) else {
                return Err(StoredApprovalError::Shape {
                    state: "cancelled",
                    problem: "is missing its decided_at or cause",
                }
                .into());
            };
            if decided_by.is_some() || decision_reason.is_some() {
                return Err(StoredApprovalError::Shape {
                    state: "cancelled",
                    problem: "carries an operator or reason",
                }
                .into());
            }
            Ok(ApprovalState::Cancelled {
                decided_at,
                cause: parse_cancellation_cause(&cause)?,
            })
        }
    }
}
