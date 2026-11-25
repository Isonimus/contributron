---
id: '0025'
title: "Agent task contract and lifecycle persistence"
type: slice
status: accepted
date: 2026-11-25
supersedes: []
superseded_by: []
---

## Goal

Ship the first half of M3: the `Task` contract ADR-0023 decided, its five-state machine with
exactly five legal transitions, and the persistence that makes a task survive a restart. No
agent runs in this slice. Nothing is dispatched, no worktree is created, no `/proc` is read,
and the Claude Code adapter does not exist yet. What ships is the shape the rest of M3 is
built against, plus the test that turns standing invariant 11 from a declaration into a
check.

Splitting the contract from the execution is deliberate. ADR-0023 and ADR-0024 were written
as two decisions for the same reason: the contract is reviewable without the operating-system
detail that answers only one of its states. The implementation follows the same seam, so the
state machine can be wrong in a test rather than wrong in a worktree holding a half-finished
agent run.

This slice carries the ledgered `[feature]` *"Enforce standing invariant 11 (legal task
transitions, and `Failed` never automatically re-dispatched) with a test the first M3 slice
ships"*. The invariant row in `CLAUDE.md` declares `pending (LEDGER)` today because the state
machine it governs did not exist; at this slice's merge the row flips to `verified_by:` naming
the lifecycle test below, and the ledger line is deleted. Three other M3 ledger lines are
**not** this slice's: invariant 12's enforcement (the execution slice), the report's persisted
shape (the adapter does not exist), and the operator-triggered `Failed -> Queued` edge (a CLI
action, and an explicit non-goal here, since ADR-0023 gives `Failed` no outgoing transition on
purpose).

## Definition of Done

- **Given** an observed event with identity `E` and an agent id `A`
- **When** a `Task` is built for that pair twice, in two separate processes, from
  independently constructed but equal `RepositoryContext`, `CapabilitySet` and `TaskLimits`
  values
- **Then** both carry the same `TaskId`, equal to `sha256("{E}:{A}")`, and the digest matches
  a value pinned in the test rather than recomputed by the same code under test.

- **Given** a `TaskDescription` constructed from an empty or whitespace-only string
- **When** the constructor runs
- **Then** it returns an error naming the field, and no `Task` can exist carrying a blank
  description. The same holds for a `RepositoryContext` whose owner or repo is blank and for a
  `TaskLimits` whose `wall_clock` is zero or whose `max_output_bytes` is zero: a limit of zero
  is not a limit, it is a task that cannot produce output.

- **Given** a task in each of the five states
- **When** every one of the twenty-five ordered state pairs is attempted as a transition
- **Then** exactly the five transitions ADR-0023 declares legal succeed
  (`Queued -> Running`, `Running -> Reported`, `Running -> Failed`, `Running -> Lost`, plus
  `Lost -> Queued`), and every other pair returns an `IllegalTransition` error naming both
  states. No pair is a silently ignored no-op, including a self-transition (invariant 3).

- **Given** a task in state `Failed`
- **When** a transition to `Queued` is attempted by any code path in the workspace
- **Then** it returns `IllegalTransition`. This is the asymmetry ADR-0023 chose against the
  reactor's `advance_or_park` retry-forever behaviour, and it is asserted as its own scenario
  rather than left implied by the matrix above, because it is the one edge a later change is
  most likely to add by accident.

- **Given** a task transitioning `Lost -> Queued`
- **When** the transition is applied
- **Then** the attempt counter increments by exactly one and the task identity is unchanged.
  A task retried three times has `attempt == 4` and the same `TaskId` it was created with.

- **Given** a transition into `Running`
- **When** it is applied
- **Then** it cannot be applied without a `WorkerLiveness` value carrying a pid, a start-time
  and a boot id, because the `Running` state holds that value rather than taking it as an
  optional field. A `Running` task that does not name its owning worker is unrepresentable,
  which is the first clause of invariant 12 enforced by the type rather than by review.

- **Given** a transition out of `Running` to any terminal state
- **When** it is applied and the row is read back
- **Then** the three liveness columns are `NULL`. ADR-0024 consequence 2: they are
  worker-instance facts meaningful only while the state is `Running`, so a terminal row never
  carries a pid that outlived its meaning.

- **Given** an event store opened at schema version 3 holding events and reactions rows
- **When** the current build opens it
- **Then** the schema migrates in place to version 4, the `tasks` and `task_transitions`
  tables are created, and every existing `events` and `reactions` row is untouched. A build
  older than this slice opening a version-4 file still refuses with `SchemaVersionMismatch`.

- **Given** a task written at `Queued`, then transitioned to `Running` and to `Reported`
- **When** the store is closed and reopened in a new process
- **Then** the task reads back at `Reported`, with its `TaskId`, attempt, description,
  repository context, capability set, limits and attribution intact, and
  `task_transitions` holds the two transitions in order with their recorded times.

- **Given** a task persisted at `Running`
- **When** a transition from `Queued` to `Running` is submitted for it (a stale caller acting
  on a state it read earlier)
- **Then** the write is refused with `IllegalTransition` and the stored row is unchanged. The
  update is a compare-and-swap on the stored state, so a transition computed against a stale
  read cannot overwrite a newer one.

- **Given** a task whose attribution names a user other than the store's owner
- **When** the write is attempted
- **Then** it is refused with `OwnerMismatch` and nothing is persisted (invariant 7), the same
  check `write` and `write_reaction` already apply.

- **Given** a task whose attribution carries `ExecutingAgent::NoAgent`
- **When** the write is attempted
- **Then** it is refused. ADR-0023 requires `attribution.agent` to be
  `ExecutingAgent::Agent`: a task is the first operation in this codebase where the agent
  identity names an actual agent, and a task with no agent is not a task.

## Design

### Where the contract lives

A new module `crates/domain/src/task.rs`, exported from `lib.rs` alongside `actor`, `event`
and `pull_request`. Nothing in it names a provider concept (invariant 1): `RepositoryContext`
carries `owner`, `repo`, `pull_request_number` and `head_sha` as normalized values, the same
way `ObservedPullRequest` does, and the GitHub adapter is what fills them.

Types, following the newtype-with-validating-constructor idiom the crate already uses for
`AuthorLogin`, `Label` and `ThreadId` (slice 0020 hardened these; the error types are per-type
and name the field):

- `TaskId`, opaque, constructed only by derivation. No public constructor from a string: an
  identity that can be asserted rather than derived is one a caller can get wrong, and
  idempotent dispatch is the whole point (ADR-0023 force 2).
- `Attempt`, a `NonZeroU32` wrapper starting at one, with a checked `next()`. The workspace
  denies `arithmetic_side_effects`, so the increment is a named checked operation rather than
  `+ 1`.
- `TaskDescription`, non-empty trimmed string, the same shape and the same trimming contract
  as the identity newtypes.
- `RepositoryContext { owner, repo, pull_request_number: PullRequestNumber, head_sha }`, with
  `owner`, `repo` and `head_sha` validated non-empty. It reuses the existing
  `PullRequestNumber` newtype rather than carrying a bare `u64`, which is the one piece of
  this struct the domain crate already models.
- `Capability`, a closed enum holding only the read capabilities M3 dispatches, and
  `CapabilitySet`, a set over it. No write capability is defined (ADR-0023: M4 is the ADR that
  introduces one).
- `TaskLimits { wall_clock: Duration, max_output_bytes: NonZeroUsize }`, both refusing zero.
- `WorkerLiveness { pid: u32, start_time_ticks: u64, boot_id: String }`.
- `Task`, carrying all of the above plus `Attribution` and `TaskState`.

`WorkerLiveness` holds operating-system facts, which is a fair objection to its living in the
domain crate. It is here because it is *recorded* data about a task, in the same category as
`Attribution`, and because the thing that is actually Linux-specific is the **acquisition**:
reading `/proc/<pid>/stat` field 22 and `/proc/sys/kernel/random/boot_id`. That reader is the
execution slice's, lives in the crate that spawns workers, and is where ADR-0024's loud
non-Linux build failure belongs. Keeping the data type portable is also what lets every
lifecycle test in this slice run anywhere.

### The state machine

```rust
pub enum TaskState {
    Queued,
    Running { worker: WorkerLiveness },
    Reported,
    Failed { reason: FailureReason },
    Lost,
}
```

The liveness record is a field of the `Running` variant rather than three `Option` fields on
`Task`. That is the difference between invariant 12's second clause being a rule someone
checks and being a state the compiler refuses to express: there is no way to hold a `Running`
task without a pid, start-time and boot id, and no way to read a pid off a terminal one.

Transitions are a method on the state, not on the store:

```rust
pub fn transition(&self, to: TaskStateKind) -> Result<TaskState, IllegalTransition>
```

Returning `Result` rather than an `Option` or a bool is invariant 3: an illegal transition is
an error returned to the caller, never a silently ignored no-op. The twenty-five-pair test
below is what keeps the match exhaustive in behaviour as well as in syntax, since a `_ =>` arm
added later would compile fine and be caught only by that matrix.

`FailureReason` is a bounded enum, not a free string: a non-zero exit with its code, a signal
with its number, or a breached limit naming which limit. ADR-0023 lists exactly those three as
what a living worker can observe, and a string here would be the open vocabulary the same ADR
rejected for capabilities, in the field that decides whether an operator retries.

### Two tables, not one

`SCHEMA_USER_VERSION` goes from 3 to 4. The migration arm for `3` is additive, matching the
`2 -> 3` arm slice 0019 added: the new DDL plus the version bump in one `execute_batch`, so a
crash cannot leave a table ahead of its advertised version.

```sql
CREATE TABLE IF NOT EXISTS tasks (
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
);

CREATE TABLE IF NOT EXISTS task_transitions (
    owner_user  TEXT NOT NULL,
    task_id     TEXT NOT NULL,
    attempt     INTEGER NOT NULL,
    from_state  TEXT NOT NULL,
    to_state    TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    PRIMARY KEY (owner_user, task_id, attempt, to_state)
);
```

The `tasks` primary key is `(owner_user, task_id)`, exactly as ADR-0023 fixed it, and
owner-scoped like every other row (invariant 7). The three liveness columns are nullable
because they are meaningful only at `Running`, and the round-trip is total: a `Running` row
always has all three, a non-`Running` row always has none, and the decode refuses any other
combination rather than best-effort reading it.

`task_transitions` is the second table because the roadmap's M3 bullet asks for *persistent
task instances with recorded state transitions*, and a mutable `state` column records the
current state, not the transitions. Without it, `Lost -> Queued` overwrites the only evidence
that the previous attempt was lost, which is precisely the audit record ADR-0023 consequence 3
says the attempt counter should make visible: the counter says *how many times*, the log says
*what happened each time*. The composite key includes `attempt` and `to_state` so re-applying
the same transition is a primary-key conflict rather than a duplicate line, reusing the dedup
path `write` and `write_reaction` already have.

The alternative was a single `state` column and no log. Rejected on the roadmap requirement
above and on the overwrite. The opposite alternative, dropping the mutable `state` column and
deriving the current state by folding the log, was also rejected: it makes every read a scan
and an aggregate, and it puts the current state behind a reduction that has to agree with the
state machine. ADR-0023 fixed a `tasks` table carrying the state; the log is additive
evidence, not the source of truth.

`capabilities` is stored as a JSON array of the enum's kebab-case names. The vocabulary is
closed, so an unknown name in a stored row is a decode error naming the value, the same way
`ReactionRecordOutcome::parse` refuses an unknown outcome rather than mapping it to a default.

### Transitions are a compare-and-swap, not a read-then-write

`EventStore::transition_task` takes the task id, the state it expects to find, and the state
to move to. It validates the pair through the domain's `transition` first, then issues a
single `UPDATE tasks SET state = ?new ... WHERE owner_user = ? AND task_id = ? AND state =
?expected`, and treats `rows_affected == 0` as a refusal rather than a success. The
transitions row is inserted in the same SQLite transaction, so a crash cannot persist a state
change whose evidence is missing.

A read-then-write would have been simpler to write and wrong in the one case M3 creates: the
execution slice's startup reconciliation classifies `Running` rows while a live worker may be
transitioning one of them to `Reported`. A stale read plus an unconditional write is how a
reconciler marks a finished task `Lost`. The compare-and-swap costs one WHERE clause and
makes that outcome impossible rather than unlikely.

### What existing code was considered

- **`reaction_id` in `crates/store/src/lib.rs`.** `TaskId` is `sha256("{event_id}:{agent_id}")`,
  byte-identical in shape to the reaction identity. With `EventId::event_id` in the domain
  crate, the store's `reaction_id`, and now `TaskId`, this is the **third** instance of the
  same derivation, and the two copies of the private `hex` helper (domain `event.rs` and store
  `lib.rs`) are the third and fourth copies of that. The rule of three is met, so this slice
  extracts `crates/domain/src/digest.rs` holding `hex` and a two-part digest helper, and
  rewrites both call sites onto it. `reaction_id` must keep producing the same digests it
  produced before: the extraction is pure refactoring, and `crates/store/tests/reactions.rs`
  asserts idempotency rather than a pinned digest, so this slice adds a pinned-digest
  assertion for both `reaction_id` and `TaskId` to make a future drift fail loudly instead of
  silently orphaning stored rows.
- **`PullRequestLocator` in `crates/poll/src/lib.rs`.** Considered for `RepositoryContext`'s
  owner/repo/number triple, and deliberately not reused, for the reason ADR-0023 already
  records: the rule of three says reuse arrives on the third instance, and `PullRequestLocator`
  sits in a crate the domain must not depend on. Unifying them would invert the dependency
  direction invariant 1 exists to protect.
- **`PullRequestNumber` in `crates/domain/src/pull_request.rs`.** Reused directly inside
  `RepositoryContext`. It already refuses zero and is already the workspace's answer to "a
  pull request number is not any `u64`".
- **The `events`/`reactions` write path.** Reused in shape, not in code: the owner-scope
  check, the `SQLITE_CONSTRAINT_PRIMARYKEY` mapping to `WriteOutcome::Duplicate`, and the
  `Clock` error variant for the RFC 3339 timestamp are all followed as precedent, which is why
  this slice introduces no new error-handling idiom. No `TaskStore` trait is introduced: the
  poll crate already holds an `EventStore` and the methods land on it directly, the same
  decision slice 0019 made and for the same rule-of-three reason.
- **`ReactionRecordOutcome::parse`.** Reused as the pattern for every stored enum column here
  (`state`, `failure_reason`, `capabilities`): refuse an unknown value with an error naming it,
  never map it to a default.

### Explicit non-goals

No dispatcher, no policy-engine call site, no worktree, no `/proc` reader, no adapter, no CLI
subcommand, and no transition out of `Queued` performed by production code. The only thing
that drives the state machine in this slice is its tests. That is what makes the next slice's
job "spawn a worker and record what it did" rather than "spawn a worker and also decide what a
task is".

## Verification

Unit tests in `crates/domain/tests/`:

- `task_identity.rs::task_id_is_the_digest_of_event_and_agent`: pinned digest, computed
  independently of the code under test, covering DoD scenario 1.
- `task_identity.rs::two_independently_built_tasks_for_the_same_pair_share_an_id`: the
  idempotence claim, with equal-but-separately-constructed contexts and limits.
- `task_validation.rs::blank_description_is_refused`,
  `::blank_repository_context_fields_are_refused`,
  `::zero_wall_clock_is_refused`, `::zero_max_output_bytes_is_refused`: DoD scenario 2.
- `task_lifecycle.rs::every_state_pair_matches_the_declared_transition_table`: the full
  twenty-five-pair matrix from DoD scenario 3, written as a table of
  `(from, to, expected_legal)` so a missing pair is a compile-time arity mismatch rather than
  an untested gap.
- `task_lifecycle.rs::failed_never_returns_to_queued`: DoD scenario 4, asserted on its own.
- `task_lifecycle.rs::lost_to_queued_increments_the_attempt_and_keeps_the_id`: DoD
  scenario 5.
- `task_lifecycle.rs::running_cannot_be_constructed_without_a_liveness_record`: DoD
  scenario 6. This is partly a compile-time property, so the test asserts the runtime half
  (a `Running` state yields its three liveness values) and the slice records that the
  unrepresentable half is enforced by the variant's shape.

Unit tests in `crates/store/tests/tasks.rs`:

- `::write_then_read_round_trips_every_field`: DoD scenario 9's field-by-field half.
- `::transition_clears_the_liveness_columns_on_leaving_running`: DoD scenario 7.
- `::a_stale_expected_state_is_refused_and_leaves_the_row_unchanged`: DoD scenario 10, the
  compare-and-swap.
- `::transitions_are_recorded_in_order_with_their_times`: the `task_transitions` half of
  DoD scenario 9, including a `Lost -> Queued` retry so the lost attempt's record survives.
- `::reapplying_the_same_transition_is_a_duplicate_not_a_second_row`: the composite-key
  dedup path.
- `::a_task_under_a_different_owner_is_refused`: DoD scenario 11, invariant 7.
- `::a_task_with_no_agent_is_refused`: DoD scenario 12.
- `::opening_a_v3_file_migrates_to_v4_without_touching_events_or_reactions`: DoD scenario 8,
  with rows present in both existing tables before the migration.
- `::opening_a_v4_file_with_an_older_build_refuses_loud`: the `SchemaVersionMismatch` half
  of DoD scenario 8.
- `::a_running_row_missing_a_liveness_column_is_a_decode_error`: the total-round-trip claim
  from the Design section, driven by writing a malformed row with raw SQL.

Cross-process durability is asserted the way `crates/store/tests/cross_process.rs` already
does it for events: write, drop the store, reopen the file, read back.

No `scripts/0025-verify.mjs` is required and none is wired. Every claim above is in-process
behaviour assertable against the real SQLite store and the real state machine; there is no
rendering, timing or runtime-only property here. The parts of M3 that will need a verify
script are the worktree lifecycle and the liveness classification, which are the next slice's
and already have their measured probe in `scripts/worktree-lifecycle-probe.mjs`.

## As built

Shipped as designed. The contract, the state machine and both tables landed; nothing
dispatches, spawns or reads `/proc`, which stays the next slice's job. Standing invariant 11
moved from `pending (LEDGER)` to `verified_by:` in the same change, and its ledger line was
deleted.

- **`crates/domain/src/task.rs`** holds the contract: `TaskId`, `Attempt`, `TaskDescription`,
  `RepositoryContext`, `Capability`, `CapabilitySet`, `TaskLimits`, `WorkerLiveness`,
  `FailureReason`, `TaskStateKind`, `TaskState`, `Task` and `TaskSnapshot`. Every value has a
  validating constructor and the rejections name the field.
- **`crates/domain/src/digest.rs`** holds the extracted hasher (`hex`, `of_bytes`, `of_pair`).
  `EventId::event_id` and the store's `reaction_id` were both rewritten onto it, removing the
  two private copies of `hex`.
- **`LEGAL_TRANSITIONS`** is a public `[(TaskStateKind, TaskStateKind); 5]`, and
  `may_transition_to` checks membership in it. The table is declared as data rather than as
  match arms so a test can enumerate it, which is what makes "nothing else is legal" an
  assertion rather than a reading of the source.
- **`crates/store`** moved to `SCHEMA_USER_VERSION = 4` with `tasks` and `task_transitions`
  exactly as the Design states them, additive arms from both v2 and v3, and five methods:
  `write_task`, `read_task`, `list_tasks`, `transition_task`, `task_transitions`.
- **Three measured confirmations** rather than three claims. The pinned task digest
  (`b7db0507…`) was computed with `sha256sum` before the code ran and matches
  `TaskId::derive`. A pinned reaction digest (`2a3f1f2e…`) was added to
  `crates/store/tests/reactions.rs`, which proves the hasher extraction is byte-compatible
  with the rows slice 0019 already wrote; slice 0019 asserted only idempotency, which would
  have passed for any formula. And the lifecycle suite was mutation-checked: changing one
  entry of `LEGAL_TRANSITIONS` from `(Lost, Queued)` to `(Failed, Queued)` fails four tests,
  including `failed_never_returns_to_queued`, so the suite fails before the fix and passes
  after it.

### What the adversarial pass changed

One reviewer, briefed blind to the reasoning above and given only the diff, `CLAUDE.md` and
`adr/INDEX.md` (stele:ADR-0017). Three findings, two fixed and one ledgered.

1. **The compare-and-swap was ABA-vulnerable, and that was a real bug.** Matching on the state
   kind alone is not enough, because `Lost -> Queued -> Running` returns a task to a state an
   older handle may still be holding. Reproduced: a handle captured while attempt 1 was
   `Running` could transition the row to `Reported` after attempt 2 had already claimed it,
   rewinding the attempt counter from 2 to 1 and clearing the live worker's liveness columns.
   That is a direct violation of standing invariant 12, produced by the very mechanism meant to
   prevent it, and `a_stale_expected_state_is_refused_and_leaves_the_row_unchanged` missed it
   because it only crossed state kinds. The update now names the attempt as well as the state,
   `StoreError::StaleTaskState` carries the expected attempt, and
   `a_stale_caller_cannot_overwrite_a_newer_attempt_of_the_same_state` fails before the fix and
   passes after it. The liveness columns were deliberately **not** added to the comparison:
   `Queued -> Running` happens once per attempt, so `(state, attempt)` already identifies the
   worker that won it, and comparing a pid as well would be a redundant clause someone would
   later wonder about.
2. **The derived `Deserialize` bypassed the validating constructors.** `TaskDescription`,
   `TaskId`, `RepositoryContext`, `TaskLimits`, `WorkerLiveness` and `TaskState` all derived it,
   so `from_str::<TaskDescription>("\"\"")` would have produced a blank description and
   `TaskId` would have accepted any string, contradicting its own documented guarantee. Nothing
   deserializes those types today, so this was latent rather than live. The derive was removed
   from all six and each site now says why, because adding it back is exactly the "fix" a later
   operator would reach for; the note names `#[serde(try_from = ...)]` as the way to get it
   right. `Attempt` keeps the derive, since `NonZeroU32`'s own `Deserialize` refuses zero and
   that is its entire invariant.
3. **`write_task` cannot distinguish "the same task" from "a different contract under the same
   identity".** Accepted as real and ledgered rather than fixed: first-write-wins is the
   deliberate semantics that `write` and `write_reaction` already have, and changing it here
   alone would make three write paths disagree. It matters once an operator edits a rule's
   limits between a park and its retry, which is a shape nothing in M3 produces yet.

The reviewer also caught a **false claim in a comment**, which the Design section above
repeats: `execute_batch` is not a transaction, so keeping the DDL and the `PRAGMA
user_version` in one batch does not make the pair atomic. SQLite autocommits each statement.
The migration is nevertheless safe, because every arm is `CREATE TABLE IF NOT EXISTS` and
re-entering an arm is a no-op, so a crash between the two leaves the next open to finish the
job. The comment at the site now says that, and names the idempotent DDL rather than the
batching as the reason. The Design's sentence above is wrong as written and this paragraph is
its correction; the inherited comment came from slice 0019 and the same correction applies
there.

Nothing was rejected: all three findings carried a reproducible scenario, which is why the
brief demanded one.

### Deviations from the Design, in order of relevance

1. **The transition signature is not the one the Design wrote.** The Design stated
   `transition(&self, to: TaskStateKind)`, which cannot express a destination that carries
   data: `Running` holds a `WorkerLiveness` and `Failed` a `FailureReason`, which is the whole
   point of putting them inside their variants. What shipped is
   `TaskStateKind::may_transition_to(self, to: Self)` for the legality of a pair and
   `Task::transition(&mut self, to: TaskState)` for applying one. The kind-level function is
   what the twenty-five-pair matrix drives.
2. **Definition-of-Done scenario 10 is refused by a different error than it predicted.** The
   scenario expected `IllegalTransition` for a stale caller submitting `Queued -> Running`
   against a row stored at `Running`. That pair *is* legal, so the state machine accepts it
   and the refusal comes from the compare-and-swap instead, as `StoreError::StaleTaskState`
   naming the task and the state the caller believed it was in. The scenario's observable
   outcome (the write is refused and the stored row is unchanged) holds exactly as written;
   only the error's name was wrong in the prediction. A second error,
   `StoreError::NoSuchTask`, distinguishes "someone moved it" from "it was never here",
   because those call for different operator responses.
3. **Scenario 12 is enforced one layer earlier than it said.** `Task::queued` and
   `Task::rehydrate` both refuse a `NoAgent` attribution, so a task with no agent cannot be
   constructed, let alone written. The store's `MissingAgentId` check was kept anyway, since
   that is the boundary which writes the column and invariant 6 is not a claim this crate
   delegates; the arm is unreachable through either constructor and says so in a comment. The
   test therefore lives in `crates/domain/tests/task_validation.rs`, not in the store suite.
4. **The "reapplying the same transition is a duplicate" test was dropped.** The
   compare-and-swap refuses a re-application before the insert is reached, so the composite
   key on `task_transitions` can only fire if the state machine and the log already disagree.
   That is not a no-op, so it surfaces as a SQLite error rather than being mapped to
   `WriteOutcome::Duplicate`. The key stays as the insurance; the test it would have needed
   would have asserted an unreachable path.
5. **`opening_a_v4_file_with_an_older_build_refuses_loud` lives in `reactions.rs`.** That file
   already held the future-version test, which asserted "expected 3, found 4"; the version
   bump moved it to "expected 4, found 5" rather than earning a second copy in `tasks.rs`. Two
   slice-0019 tests were updated for the bump, and one was renamed from
   `opening_a_v2_file_migrates_to_v3_without_touching_events` to
   `..._migrates_to_the_current_version_...`, since what it is about is that the migration is
   additive, not which number it lands on.
6. **`TaskLimits` takes whole seconds and a `u64` byte budget**, not a `Duration` and a
   `usize`. The stored column is whole seconds, so a sub-second limit would round-trip to
   zero, and a limit that survives persistence as "no limit" is the failure direction that
   lets a runaway agent run forever. `wall_clock()` still returns a `Duration` for the
   spawner. The byte budget is a `u64` because it is compared against a child process's
   output and persisted as an integer, neither of which depends on this machine's pointer
   width; it also removed the only cast in the write path.
7. **`TaskSnapshot` was added and is not in the Design.** `Task` keeps its fields private so
   the state and the attempt move only through `transition`, which left the store no way to
   rebuild one. A flat all-public snapshot plus `Task::snapshot` and `Task::rehydrate` is the
   crossing, and it also kept the rehydrating constructor from being an eight-argument
   function.
8. **Some test names moved, and the suite is larger than the list.** The Verification
   section's names were written before the tests existed and a few read better once written
   out (`task_id_is_the_digest_of_the_event_and_the_agent`, for one). Every named proof exists
   under those files, and the suites also grew cases the plan did not list: a self-transition
   refusal per state, the attempt counter *not* moving on the ordinary path, the stored-state
   text round trip, a terminal row carrying a worker, owner-scoped listing, and the pinned
   reaction digest. Forty-one new tests in all (5 + 12 + 9 in the domain, 14 in the store, and
   the pinned reaction digest); the workspace is at 205 passing.
9. **One boyscout fix outside the slice.** `InvalidPullRequestNumber` did not implement
   `std::error::Error`, unlike every other rejection in the domain crate, so the decode path
   could not propagate it with `?`. It now derives `thiserror::Error`. No caller changed.
