---
id: '0034'
title: "Approval request domain type and persistence"
type: slice
status: accepted
date: 2026-12-08
supersedes: []
superseded_by: []
---

# Slice 0034: Approval request domain type and persistence

## Goal

Open M4 "Supervised mutation" by landing the first half of its persisted-approval story:
the `ApprovalRequest` domain type and the `approvals` table that stores one. ADR-0033
fixed the contract and the lifecycle; this slice makes a row writable, so that the slice
after it can write one from a real worker, the slice after that can surface pending
approvals to the operator, and the slice after that can apply a decision.

Mirror of slice 0024 for tasks (contract plus table, no execution) and slice 0031 for
reports (write path plus one read for test support). Explicitly out of scope:

- The payload shape of `Proposal`. ADR-0033 leaves this to M4's next decision. This slice
  takes a stable byte representation whose hash is `proposal_digest` and no more, so the
  identity derivation has what it needs without pre-committing a schema.
- Deciding an approval (`Pending -> Approved | Rejected | Expired | Cancelled`). The CAS
  write path arrives with the first slice that has an operator action to drive it.
  Shipping the terminal states unreachable mirrors ADR-0023's ship-states-without-dispatch
  pattern; the lifecycle is complete in the domain and unexercised at the store.
- A CLI surface. Slice 0035 ships `contributron approvals`, parallel to 0032's `reports`.
- Cancellation sweep on task termination, expiry sweep on TTL. ADR-0033 Consequence 4 and
  5 defer the mechanisms; the ledger carries the follow-ups.

## Definition of Done

- **Given** a fresh `Store`
- **When** a worker records an `ApprovalRequest` for a task attempt under an owner
- **Then** `latest_approval_for_task(task_id)` returns the same `ApprovalRequest` with
  state `Pending`, created-at preserved, and attribution naming all three identities
  (invariant 6)

- **Given** an owner with an approval stored at `(task_id, attempt, proposal_digest)`
- **When** the same proposal is recorded a second time
- **Then** the store returns the existing row rather than inserting a duplicate, the
  approval id is unchanged, and the first write's `created_at` is preserved

- **Given** owner A with a pending approval for some task
- **When** owner B queries `latest_approval_for_task` for the same task id
- **Then** the store returns `None` (invariant 7: owner-scoping)

- **Given** a fresh database file
- **When** migrations run
- **Then** `PRAGMA user_version` reads `6`, the `approvals` and `approval_transitions`
  tables exist, and reopening the file succeeds without re-running migrations

## Design

### Domain

In `crates/domain`:

- `ApprovalRequest { id, task_id, attempt, proposal, state, created_at, decided_at,
  attribution }`.
- `ApprovalRequestId(String)`, computed as `sha256({task_id}:{attempt}:{proposal_digest})`
  via a `pub fn derive(task_id, attempt, proposal_digest) -> Self` constructor. Parsed
  back via `from_stored` for store reads, mirroring `TaskId` and `ReactionId`.
- `ApprovalState` enum matching ADR-0033's four terminal variants plus `Pending`.
  Terminal variants carry their decision metadata (`operator`, `decided_at`, `reason` or
  `cause`) as structured fields so the type system enforces the audit shape.
- `Proposal { bytes: Vec<u8> }`, with `fn digest(&self) -> ProposalDigest` returning a
  sha256 over the bytes. This is the "stable byte representation" ADR-0033 reserves; the
  real `Proposal` shape lands in a later slice via a superseding type or an additive
  structured view. A ledger line against ADR-0033 carries the follow-up.
- A legality check `ApprovalState::is_legal_transition(from, to) -> bool` validating only
  `Pending -> {Approved, Rejected, Expired, Cancelled}`. No store code exercises it yet;
  it is the domain's own guard and ships with a transition test over all pairs, same
  shape as `crates/domain/tests/task_lifecycle.rs`.

### What existing code was considered

- `TaskId` and `ReactionId`: reused the sha256-derivation + `from_stored` pattern. Not
  unified: three instances of the derivation pattern (events, reactions, tasks) does not
  yet justify a `ContentDerivedId<Tag>` abstraction, and forcing one would break the
  grep-ability of the derivation inputs at each site. Rule of three applies on reuse, not
  on abstraction: the fourth is where the common trait earns its keep.
- `TaskState` / `TaskLifecycle::is_legal_transition`: reused the shape of the state table
  and the pair-exhaustive test. Not unified: the two state machines have different
  retriability semantics (approvals have no cycles) and different terminal metadata, so a
  shared trait would be a lowest-common-denominator with carve-outs. One parallel file is
  cheaper than one shared module with two consumers' caveats.
- `Store::record_report` / `latest_report_for_task` (slice 0031): reused as the write
  shape. Re-used literally: free helper for `extract_approval_columns`, the same
  ambiguous-column fix (`t.`-qualified in any future join), the same migration guard
  (`execute_batch` with DDL + `user_version` bump atomic).

### Store

In `crates/store`:

- `user_version = 6`. One `execute_batch` adding the `approvals` table, the
  `approval_transitions` table, and `PRAGMA user_version = 6` as the last statement so a
  crash cannot leave a table ahead of its advertised version.
- `approvals` columns: `(owner_user, approval_id, task_id, attempt, proposal_bytes,
  proposal_digest, state, created_at, decided_at, decided_by, decision_reason,
  cancellation_cause, worker_identity, agent_identity)`. Decision metadata fields are
  nullable because `Pending` rows do not carry them; the domain enforces presence per
  state when a row is decoded.
- `approval_transitions` columns: `(owner_user, approval_id, from_state, to_state,
  applied_at, sequence_number)`. Primary key `(owner_user, approval_id, sequence_number)`.
  Appended in the same transaction as any future state write. No row is written on
  `record_approval_request` because `Pending` is the initial state and there is no "from".
- `pub fn record_approval_request(&self, &ApprovalRequest) -> Result<ApprovalRequest,
  StoreError>`. Idempotent by content: an `INSERT OR IGNORE` keyed on
  `(owner_user, approval_id)`; a conflict reads back the existing row and returns it, so
  a retry observes exactly one row. The returned value is what the store holds, not what
  was passed in.
- `pub fn latest_approval_for_task(&self, &TaskId) -> Result<Option<ApprovalRequest>,
  StoreError>`. Filters by owner. If multiple attempts have proposals, returns the one
  with the highest `attempt`; a tie (impossible today, one approval per attempt by id
  construction) is broken by `created_at DESC` as a defense-in-depth tiebreaker.

### Standing invariant 15

ADR-0033 Consequence 7 adds the single-writer rule for `approvals.state` as standing
invariant 15, landing with the ADR per the "add the row in the same commit as the ADR"
rule in `CLAUDE.md` §4. It is declared `pending (LEDGER)` until the first slice applies
a decision and the `scripts/lint-task-state-writer.mjs` pattern is extended to
`approvals.state`. A ledger line carries the debt.

## Verification

Unit tests in `crates/domain/tests/`:

- `approval_identity.rs` — digest derivation, round-trip through `from_stored`, and
  that two identical proposals under the same `(task_id, attempt)` converge on one id.
- `approval_lifecycle.rs` — all four-by-five state pairs: from `Pending` only the four
  terminal targets are legal; from any terminal state no target is legal; a transition
  to itself is refused. The test is pair-exhaustive, mirroring the task lifecycle test
  the standing-invariant row cites.

Integration tests in `crates/store/tests/`:

- `approvals.rs`:
  - `records_and_reads_back_pending` — covers DoD scenario 1.
  - `second_write_is_idempotent_and_preserves_created_at` — covers DoD scenario 2.
  - `owner_scoped` — covers DoD scenario 3.
  - `migration_lands_at_user_version_six` — covers DoD scenario 4, and asserts a reopen
    does not re-run migrations by reading `user_version` across two opens.

No verify script: all four scenarios are assertable in a unit or integration test (§3
of `CLAUDE.md` governs when a verify script is needed, and none of these turn on
rendering, timing or external observation).

## As built

Shipped on 2026-12-08. The four Definition-of-Done scenarios held:

1. `record_approval_request` persists a `Pending` row; `latest_approval_for_task` returns
   it with `state = Pending`, the stored `created_at`, and attribution naming all three
   identities (invariant 6). Covered by `crates/store/tests/approvals.rs::records_and_reads_back_pending`.
2. A second write of a byte-identical proposal under the same `(task_id, attempt)`
   returns the existing row rather than inserting a duplicate; the first write's
   `created_at` is preserved. Covered by
   `crates/store/tests/approvals.rs::second_write_is_idempotent_and_preserves_created_at`.
3. A second owner sees no approval for the same task id. Covered by
   `crates/store/tests/approvals.rs::owner_scoped`.
4. A fresh database lands at `PRAGMA user_version = 6`, with both `approvals` and
   `approval_transitions` tables present, and a reopen leaves the version at 6. Covered
   by `crates/store/tests/approvals.rs::migration_lands_at_user_version_six`.

A fifth integration test (`latest_approval_for_task_returns_none_for_a_task_with_no_approval`)
pins the None-case behaviour. The two domain-level tests in
`crates/domain/tests/approval_identity.rs` and `approval_lifecycle.rs` ship the
Definition-of-Done-adjacent claims the Design section names: six identity cases
(convergence, attempt-sensitivity, content-sensitivity, round-trip, refusal of a
malformed stored value, and digest determinism) and five lifecycle cases (declared
table matches ADR, pair-exhaustive legality over all 25 ordered pairs, self-transitions
refused, every terminal state terminal, and state-column round trip).

Deviations from the slice's Design:

- The `attempt` column is populated from the row rather than derived from the identity,
  because the identity is a digest and is opaque. This is the design the task-store crate
  already uses and is consistent with slice 0025.
- Two migration arms (v4 and v5) are present; v5 is additive because only slice 0034
  added the approval tables and nothing else.
- The in-store `decode_approval` takes the store's owner by reference so that a
  decoded row's `Attribution.user` is the store's owner rather than whatever happens to
  be in the row. The `owner_user` column is only queried through a WHERE filter, so this
  is belt-and-braces rather than a correctness fix, but it matches the single-owner
  contract the invariant 7 tests pin.

Adversarial review (2026-12-09, Sonnet subagent, one reviewer, blind-to-intent per
stele:ADR-0017) surfaced two important findings, both acted on:

1. `ApprovalRequest::rehydrate` checked that the stored id derived from
   `(task_id, attempt, proposal_digest)` but not that the stored digest hashed the stored
   bytes. A row whose `proposal_bytes` was tampered with while its `proposal_digest`
   stayed the same decoded successfully, so an operator could approve bytes the identity
   does not cover. Fix: `rehydrate` now also asserts
   `proposal.digest() == proposal_digest`, and the single `ApprovalIdentityMismatch`
   error became an enum `ApprovalRehydrationError::{IdentityMismatch, DigestMismatch}`.
   Regression test
   `crates/domain/tests/approval_identity.rs::rehydrate_refuses_a_row_whose_digest_does_not_hash_the_proposal_bytes`.
2. `ApprovalSnapshot` and `ApprovalRequest::rehydrate` are public, so a caller could
   rehydrate a snapshot already in `Approved | Rejected | Expired | Cancelled` and hand
   it to `record_approval_request`, landing a terminal row with no matching
   `approval_transitions` entry. Standing invariant 15 is `pending (LEDGER)` until the
   first decide slice, so the store boundary now refuses with the new
   `StoreError::ApprovalNotPending` variant. Regression test
   `crates/store/tests/approvals.rs::record_refuses_an_approval_already_in_a_terminal_state`.

The review's nit on the idempotent-read-back path was also acted on: an INSERT conflict
followed by a missing row now returns a dedicated `StoreError::ApprovalConcurrentDelete`
variant naming the approval id, rather than the generic
`rusqlite::Error::QueryReturnedNoRows` the earlier code mapped to.
