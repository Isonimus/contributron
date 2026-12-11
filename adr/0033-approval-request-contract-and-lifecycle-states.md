---
id: '0033'
title: "Approval request contract and lifecycle states"
type: architecture
status: accepted
date: 2026-12-08
supersedes: []
superseded_by: []
---

# ADR-0033: Approval request contract and lifecycle states

## Context

M4 is the first milestone where an agent proposes a change to a repository. Founding
principle 3 is that the operator holds authority: an agent-prepared change does not take
effect until the operator approves it. The roadmap names approval requests as "first-class
persisted entities, surviving operator absence", and this ADR decides their contract and
their lifecycle, before the slice that writes one or the slice that reads one is written.

Three forces shape the contract, all of them mirrors of forces the task contract already
answered (ADR-0023).

1. **The operator is away.** An approval sits for hours or days before being decided. It
   must survive a restart of every process in the system: the worker that spawned the
   agent, the reactor that scheduled it, the operator's own CLI. The row is the source of
   truth; nothing in memory is. This is the same reason `tasks` is a persisted table and
   not a channel between the reactor and the worker.

2. **Writes must be idempotent.** The agent produces a proposal at the end of its run and
   the worker records it in the same control path as the report. If the recording partially
   fails and is retried, the retry must find its own earlier row rather than insert a
   duplicate. ADR-0023 solved the same problem for tasks by deriving identity from observed
   content (sha256({event_id}:{agent_id})); invariant 9 generalizes the rule. This ADR
   applies it: the approval id is a digest of what the agent observed itself proposing.

3. **"Decided" is not one outcome.** A pending approval ends in one of four ways, and they
   are not interchangeable from the operator's point of view: an explicit yes, an explicit
   no, a timeout they never got to, or a cancellation because the thing being asked about
   became moot. Collapsing them into a boolean loses the audit the mechanism exists to
   produce.

A fourth force is absent on purpose. ADR-0023 distinguishes `Lost` from `Failed` because a
living worker's presence is the thing that makes the distinction decidable. Nothing
analogous applies here: an approval is decided by a human, not observed by a process, so
no state in this machine turns on process liveness.

## Decision

### The contract

An `ApprovalRequest` in `crates/domain` carries:

- `id: ApprovalRequestId`, derived as `sha256({task_id}:{attempt}:{proposal_digest})`.
  Two writes of the same proposal from the same task attempt converge on one row. A new
  attempt gets a new id even with byte-identical content, because the attempt is in the
  hash: the audit of which attempt produced which proposal is part of the identity.
- `task_id: TaskId` and `attempt: Attempt`. The approval names the task attempt that
  produced it; a join yields the `head_sha`, repository and capabilities the proposal
  was prepared against.
- `proposal: Proposal`, whose shape is the business of the slice that prepares commits.
  This ADR fixes only that it has a stable byte representation whose hash is
  `proposal_digest`, because that is what the identity derivation needs. The in-crate
  type is reserved here; its fields are decided when a slice first writes one.
- `state: ApprovalState`.
- `created_at: Timestamp`, `decided_at: Option<Timestamp>`.
- `attribution: Attribution`. Invariant 6 holds: the owner, the worker and the agent that
  produced the proposal are all named.

### The lifecycle

Four states:

- **`Pending`.** Written by the worker at the end of a successful agent run. The operator
  has not decided.
- **`Approved { operator, decided_at }`.** Terminal. The operator said yes; the action that
  realizes the proposal is now permitted.
- **`Rejected { operator, decided_at, reason }`.** Terminal. The operator said no.
- **`Expired { decided_at }`.** Terminal. A configurable TTL passed without a decision.
  The sweep that applies this state is deferred to a later slice; the state exists in the
  machine from the start so that slice does not have to supersede this ADR.
- **`Cancelled { decided_at, cause }`.** Terminal. The proposal became moot: the parent
  task moved to `Failed` or `Lost`, or the operator cancelled the request before deciding
  it.

The legal transitions are exactly:

```
Pending -> Approved | Rejected | Expired | Cancelled
```

Every terminal state is terminal. There is no "revise and resubmit" edge: a revised
proposal is a new proposal with a new `proposal_digest`, which is a new approval id.
A rejected approval does not become pending again. The ADR-0023 asymmetry carries over
for the same reason: operator authority (founding principle 3) means a new operator
action is a new row, and overwriting a decision would erase the audit this mechanism
exists to produce.

Any other transition is an error returned to the caller, not a silently ignored no-op
(invariant 3).

### Persistence

An `approvals` table in `crates/store`, at `user_version = 6`, primary key
`(owner_user, approval_id)`, owner-scoped (invariant 7). The migration from 5 is additive,
mirroring the shape slice 0019 used for `reactions` and ADR-0023 used for `tasks`: the
new DDL plus the version bump in one `execute_batch`.

### State changes are a guarded compare-and-swap

The mechanism is identical to ADR-0026's for tasks. Every state change names the expected
state and is applied as one guarded `UPDATE` whose `rows_affected == 0` is a refusal
returned to the caller, not a silent no-op. No other code path writes `approvals.state`.
A standing invariant carries the single-writer rule (added in the same commit as this
ADR).

Approvals need no `attempt` guard column of their own, because the attempt is already in
the `approval_id`: two writers racing on the same approval are racing on one attempt's one
proposal, and the state guard alone is sufficient. The ABA cycle ADR-0026 defends against
does not exist here (there is no retry loop in this state machine).

### Transition log

`approval_transitions` is append-only, written in the same SQLite transaction as the state
change. Rows are never updated and never deleted. The current state stays in the
`approvals` row; the log is evidence that an operator decided a specific way at a specific
time, which is the auditable thing operator authority (principle 3) requires.

## Consequences

1. The slice that writes a `Pending` approval is a persistence slice, exactly parallel to
   slice 0031's `reports` write. The slice that lets an operator decide one is a write
   slice against a guarded update, parallel to the dispatch slices against `tasks`. The
   slice that surfaces pending approvals to the operator is a read slice, parallel to
   slice 0032's `reports` surface.
2. The agent never writes its own approval row. The worker does, from a normalized return
   value, so founding principle 4 (adapter-agnostic) stays true: an adapter does not learn
   what an approval is, it just returns a prepared change for the worker to persist.
3. An approval is bound to one task attempt. A reattempt of a lost task that ends with a
   proposal produces a new approval row with a new id, and the operator can see both;
   neither is updated in place. The attempt counter on the task is the correlator.
4. Cancellation needs a sweep: when a task moves to `Failed` or `Lost`, any `Pending`
   approval it produced is cancelled with `cause: TaskTerminated`. That sweep is a later
   slice. The state is defined here so the sweep is not a schema change.
5. Expiry needs a background pass. Same note: the state exists so the pass does not
   supersede this ADR.
6. The absence of a `Lost` state is deliberate. There is no process whose disappearance
   makes an approval's outcome unknown: the outcome is a human decision, and until a human
   decides, the approval is `Pending`.
7. A later standing invariant 15 carries the single-writer rule for `approvals.state`,
   mirroring invariant 13 for tasks. It is added in the same commit as this ADR so no
   future reader is left wondering whether the parallel to ADR-0026 was intentional.

## Alternatives considered

**A boolean `approved` flag with a nullable `decided_at`.** Rejected. It cannot
distinguish `Rejected` from `Expired` from `Cancelled`, which differ in operator
semantics (a rejection is a judgment, an expiry is an absence, a cancellation is a change
of context). A boolean also loses the structured decision metadata (operator identity,
reason) that the terminal variants carry.

**Pending -> Revised -> Pending as an in-place edit loop.** Rejected. An edited proposal
is a new proposal; its content digest differs; its approval id differs. Overwriting the
original would erase the earlier proposal the operator might still want to review, and
would break the "identity is a digest of observed content" invariant that already holds
elsewhere (invariant 9).

**One approval per task, mutated across attempts.** Rejected. It is the same mistake as
above at a coarser granularity: it hides the per-attempt audit the attempt counter exists
to expose, and it reintroduces the ABA cycle that ADR-0026 had to defend against for
tasks.

**Random (UUID) approval ids.** Rejected. Idempotent writes are the reason the identity
derivation exists for events, reactions and tasks. Breaking the pattern here would make
the one place dispatch-adjacent writes land the exception.

**Folding `Rejected` and `Cancelled` into one "not approved" state.** Rejected. A
rejection is an operator's explicit no; a cancellation is the system saying the question
is no longer meaningful. A later metric such as "rejection rate" is a question about
operator judgment, and conflating the two makes that question unanswerable.

**Keeping the proposal payload inline in the row rather than as a `proposal_digest` plus
an external artifact (a prepared commit on a task branch).** Deferred. The payload shape
is M4's next decision after this one; ADR-0033 fixes the lifecycle so that decision can be
made on its own merits. A ledger line carries the follow-up against this ADR.

**A heartbeat or TTL timestamp as the mechanism for `Expired`, decided here.** Deferred
to the sweep slice. It is a mechanism, it has measurable alternatives (fixed TTL vs.
operator-set deadline vs. event-driven invalidation), and keeping it out of this ADR is
what lets the lifecycle be reviewed on its own terms. ADR-0024 made the same split from
ADR-0023 and that pattern worked.
