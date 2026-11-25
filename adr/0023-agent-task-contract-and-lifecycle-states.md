---
id: '0023'
title: "Agent task contract and lifecycle states"
type: architecture
status: accepted
date: 2026-11-25
supersedes: []
superseded_by: []
---

# ADR-0023: Agent task contract and lifecycle states

## Context

M3 dispatches bounded, isolated, read-only AI work. The roadmap names four pieces: the task
contract, the Claude Code CLI adapter, execution in an isolated worktree, and a full task
lifecycle that distinguishes a lost worker from a terminated process. This ADR decides the
first and the last. The worktree layout and the mechanism that determines liveness are
ADR-0024, so that the contract is reviewable without the operating-system detail that
answers only one of its states.

Three forces shape the contract.

1. **The policy engine checks capabilities before dispatch.** Founding principle 1 makes the
   engine the security boundary, and M2 deliberately rolled the policy engine into M3
   because a capability check has nothing to check until an agent is the thing being
   dispatched. The capability set therefore has to be part of what a task *is*, not a
   parameter the dispatcher supplies alongside it. An open vocabulary (free-form strings)
   cannot be checked, so the vocabulary is closed.

2. **Dispatch must be idempotent.** The reactor's `advance_or_park` re-runs a parked tick on
   the next interval. For an M2 rule that meant one duplicate comment at worst, and slice
   0019 solved it by deriving the reaction identity from `sha256({event_id}:{agent_id})` so
   a retry finds its own earlier row. An agent task is minutes of work rather than one HTTP
   write, so the same retry against a non-idempotent dispatch spawns a second agent on the
   same pull request. The task identity is derived the same way, for the same reason.

3. **"Lost" and "failed" are not facts about the process.** The probe
   (`scripts/worktree-lifecycle-probe.mjs`, run 2026-11-25) measured what is actually
   observable. Git records no owning process: a worktree whose holder was SIGKILLed is
   listed exactly as a live one is, and `prune` proposes nothing. A living parent, by
   contrast, reads the outcome exactly, down to `signal=SIGKILL`. So the distinguishing
   question is not *what happened to the process*, which is frequently unknowable after the
   fact, but **whether a living worker was present to observe it**. That is decidable, and
   it is the definition this ADR adopts.

## Decision

### The contract

A `Task` in `crates/domain` carries:

- `id: TaskId`, derived as `sha256({event_id}:{agent_id})`, mirroring the slice 0019
  reaction identity. Two dispatches from the same observed event for the same agent are the
  same task, so a parked-and-retried tick re-finds the existing row instead of starting a
  second agent.
- `attempt: Attempt`, a counter starting at one. The identity is stable across retries; the
  attempt distinguishes them. ADR-0024 uses it to keep a retry's worktree and branch from
  colliding with a previous attempt's leftovers.
- `description: TaskDescription`, a validated non-empty string: the bounded question the
  agent is asked.
- `repository_context: RepositoryContext { owner, repo, pull_request_number, head_sha }`.
  The `head_sha` is recorded rather than resolved at execution time, because a pull
  request's head moves and a report that does not name the commit it describes is not
  evidence. This is the second type in the codebase holding an owner/repo pair, after
  `PullRequestLocator` in `contributron-poll`. They are deliberately not unified: the rule
  of three says reuse arrives on the third instance, and `PullRequestLocator` sits in a
  crate the domain must not depend on.
- `capabilities: CapabilitySet`, a set over a closed `Capability` enum. M3 is read-only, so
  the enum holds only the read capabilities M3 dispatches. No write capability is defined
  here: M4 is the ADR that introduces one, and defining them early would hand the policy
  engine a vocabulary of permissions nothing can yet grant.
- `limits: TaskLimits { wall_clock, max_output_bytes }`. Both are enforceable against a
  child process by the thing that spawns it. A limit that cannot be enforced is not a limit.
- `attribution: Attribution`, where `agent` must be `ExecutingAgent::Agent`. Invariant 6 has
  been satisfied by literal `rule:*` agent ids since M2; a task is the first operation where
  the agent identity names an actual agent.

### The lifecycle

Five states:

- **`Queued`.** The row is persisted. No worktree, no process.
- **`Running`.** A worktree exists and a child process was spawned. The row carries the
  liveness record ADR-0024 defines.
- **`Reported`.** The agent exited successfully and a normalized report was persisted.
  Terminal.
- **`Failed { reason }`.** A living worker observed the attempt not succeed: a non-zero
  exit, a signal, or a breached limit. Terminal.
- **`Lost`.** The worker that owned this attempt is gone and nobody observed the outcome.
  Terminal for the attempt, not for the task.

The legal transitions are exactly:

```
Queued  -> Running
Running -> Reported | Failed | Lost
Lost    -> Queued     (retry, attempt + 1)
```

Any other transition is an error returned to the caller, not a silently ignored no-op
(invariant 3). In particular `Failed` has no outgoing edge: **a failed task is not
re-dispatched automatically.** This is deliberate. `advance_or_park` was built for transient
failures and re-runs a parked tick every interval forever, which two open ledger lines
already carry as a defect for one-shot HTTP writes. Inheriting that behaviour for an agent
task would re-run minutes of work against a permanent failure on every tick. Re-dispatching
a `Failed` task is an operator action, which is founding principle 3.

`Lost` is retriable because its meaning is "we do not know", and the correct response to not
knowing is to look again.

### Persistence

A `tasks` table in `crates/store`, at `user_version = 4`, primary key
`(owner_user, task_id)`, owner-scoped like every other row (invariant 7). The migration from
3 is additive, following the shape slice 0019 used for `reactions`: the new DDL plus the
version bump in one `execute_batch`, so a crash cannot leave a table ahead of its advertised
version.

## Consequences

1. The capability set is checked by the policy engine at one call site, in the dispatch
   slice. Because the vocabulary is a closed enum, "capability the policy engine does not
   know" is a compile error rather than a runtime string mismatch.
2. Idempotent dispatch means a task is identified by what was observed, not when it was
   dispatched. A rule firing twice on redelivery of the same event converges on one task.
3. `Lost -> Queued` is the only loop in the state machine, so the number of attempts is the
   number of times a worker died holding this task. That makes an unbounded retry loop
   visible as a growing attempt counter rather than invisible as repeated work.
4. The `Failed` dead end is a deliberate asymmetry with M2's reactor behaviour. A later
   circuit-breaker slice, which the ledger already carries against ADR-0012, may give
   `Failed` an operator-triggered edge back to `Queued`. It must not give it an automatic
   one without superseding this ADR.
5. `head_sha` in the contract means a task investigates a commit, not a branch. If the pull
   request advances while the task is queued, the report describes the commit it was given,
   and deciding whether a superseded report is still useful is a later question. This is the
   correct direction of error: a stale report that names its commit is evidence, and a
   report that silently describes whatever happened to be checked out is not.
6. Nothing in this ADR knows what an agent is. The `Capability` enum, the limits and the
   lifecycle hold for any adapter; founding principle 4 stays true.

## Alternatives considered

**A random or time-based task id (UUID).** Rejected. It makes dispatch non-idempotent, which
is the one property the existing reactor's retry behaviour makes expensive to lack. Slice
0019 already paid for this lesson at the reaction layer.

**One `Terminated` state covering both failure and loss.** Rejected: distinguishing them is
the explicit M3 roadmap requirement, and they differ in the only way that matters
operationally, which is whether retrying is correct.

**`Lost` as a `Failed { reason: WorkerLost }` variant.** Tempting, because both are "it did
not report". Rejected because retriability differs, and encoding that difference inside a
reason field means every call site that decides whether to retry must match on a string
inside an error rather than on the state. The state machine should make the illegal thing
unrepresentable.

**Capabilities as free-form strings, validated at dispatch.** Rejected. The policy engine is
the security boundary (principle 1), and a boundary whose vocabulary is open validates
spelling rather than permission. A typo would be a silent grant-nothing or, worse, a
grant-by-accident when a later match is added.

**Defining write capabilities now so M4 does not have to.** Rejected as speculative
generality. The read-only constraint is what makes M3 safe to ship; a permission vocabulary
that includes effects nothing can perform is an attractive nuisance in exactly the component
that must not have one.

**A heartbeat timestamp on the row as the liveness signal, decided here.** Deferred to
ADR-0024 on purpose. It is a mechanism, it has a measured alternative, and keeping it out of
this ADR is what lets the contract be reviewed on its own terms.

**Storing the agent's report in the `tasks` row.** Rejected for now; the report's shape is
the adapter's business and the adapter does not exist. Carried as a ledger line against this
ADR rather than guessed at here.
