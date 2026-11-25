---
id: '0026'
title: "Task state changes are a guarded compare-and-swap with an append-only transition log"
type: architecture
status: accepted
date: 2026-11-25
supersedes: []
superseded_by: []
---

# ADR-0026: Task state changes are a guarded compare-and-swap with an append-only transition log

## Context

ADR-0023 fixed the five states, the five legal transitions and the `tasks` table. It said
nothing about *how* a state change is applied, because at the time there was no code to
apply one. There is now (slice 0025), and the mechanism turns out to be load-bearing in a
way the state machine alone is not.

The reason is that the next M3 slice reconciles at startup. ADR-0024 requires a starting
worker to classify every `Running` row it finds and mark the abandoned ones `Lost`. That
runs concurrently with live workers finishing their children, so two writers reach for the
same row with different beliefs about its state. The failure direction is specific: a
reconciler acting on a stale read marks a task `Lost` that a live worker has just reported,
which strands finished work and, worse, invites a retry of work that already succeeded.

This is not a hypothetical. The naive mechanism was implemented first, reviewed
adversarially on 2026-11-25, and the review reproduced a concrete failure against it. The
first implementation guarded the update with the expected **state** alone, which is
ABA-vulnerable because `Lost -> Queued -> Running` is a cycle (ADR-0023 consequence 3 names
it as the only one). The reproduction:

1. A task is `Running` at attempt 1, owned by worker W1. A handle holds that read.
2. The task is lost, retried, and is `Running` again at attempt 2, owned by W2.
3. The attempt-1 handle applies `Running -> Reported`. The stored state is still `running`,
   so the guard matched and the write succeeded.
4. The row then read `Reported` at **attempt 1**, with W2's liveness columns cleared.

The attempt counter went backwards, a live worker lost ownership of its own row, and
standing invariant 12 was violated by the mechanism that existed to protect it. A state-only
guard is therefore not sufficient, and this ADR records the sufficient one so that the
reconciliation slice is written against it rather than rediscovering this.

A second force is the audit record. The `tasks` row holds the *current* state, which is not
the same fact as the transitions. `Lost -> Queued` overwrites the only evidence that the
previous attempt was lost, and the roadmap's M3 bullet asks for recorded state transitions
by name.

## Decision

### Every task state change is one guarded update

A state change names both the state **and the attempt** it expects to find:

```sql
UPDATE tasks SET ... WHERE owner_user = ? AND task_id = ? AND state = ? AND attempt = ?
```

`rows_affected == 0` is a refusal returned to the caller, never a success and never a silent
no-op. The two reasons are distinguished, because they call for different operator
responses: the row exists but has moved on (a stale caller), or no such row exists for this
owner.

`(state, attempt)` is sufficient and nothing more is compared. `Queued -> Running` happens
at most once per attempt, so the `Running` row at attempt N always names the worker that won
that update; comparing the liveness columns as well would be a redundant clause that a later
reader would have to reason about and might "simplify" incorrectly.

### No other code path writes a task's state

This includes reconciliation, which is the obvious place to reach for one bulk statement
over every `Running` row. A reconciler reads the rows it means to classify, then issues one
guarded update per row. A bulk `UPDATE ... WHERE state = 'running'` is forbidden: it cannot
name a per-row expected attempt, so it reintroduces exactly the failure above, and it cannot
write a per-row log entry inside the same transaction.

### Legality is checked by the domain, not by SQL

The state machine validates the pair before the statement runs, so an illegal transition is
refused by the type system's own rules rather than by a constraint whose violation arrives
as a database error. SQL guards *concurrency*; the domain guards *legality*. Keeping them
separate is what lets the twenty-five-pair transition test run without a database.

### `task_transitions` is append-only, and written in the same transaction

One row per applied transition, inserted in the same SQLite transaction as the state change,
so a crash cannot persist a state change whose evidence is missing. Rows are never updated
and never deleted. The log is evidence, not the source of truth: the current state stays in
the `tasks` row, and a reader that disagrees with the log has found a bug rather than a
reason to recompute.

### The in-memory task is mutated only after the commit

A caller's value is updated after the transaction commits, never before, so an in-memory
task never claims a state the file does not hold. A refused transition leaves the caller's
copy untouched.

## Consequences

1. The reconciliation slice is constrained before it is written: it loops, and each
   iteration is a guarded update that may legitimately be refused because a live worker got
   there first. A refusal during reconciliation is normal operation, not an error to report.
2. A guarded update is one statement per row rather than one statement per sweep. At the
   scale this system runs, a handful of tasks per operator, that cost is not worth a
   measurement; if a future deployment makes it worth one, the measurement is what would
   justify revisiting this, not the aesthetics of the loop.
3. The attempt counter is now part of a row's identity for writing purposes. Any future
   column that changes with an attempt is covered by the same guard for free.
4. Two writers can never both believe they own one task, so invariant 12 holds under
   concurrency rather than only in a single-threaded test.
5. The log grows without bound by design. It is bounded in practice by the attempt counter
   and enumerable per task, and a retention policy is a question for whenever a real
   deployment has one, not now.

## Alternatives considered

**Read the row, decide in Rust, then write unconditionally.** The simplest thing, and wrong
in the case the next slice creates: the window between the read and the write is where the
live worker's update lands, and an unconditional write erases it.

**Guard on the expected state only.** Implemented first and refuted by the reproduction
above. It is correct for a machine without a cycle, which is exactly what ADR-0023's retry
edge makes this not.

**One bulk `UPDATE` for reconciliation, guarded on `state = 'running'` plus a boot id
mismatch.** Tempting, because the boot-id case (ADR-0024 case 1) really does apply to every
row at once. Rejected: it cannot write the per-row log entries in the same transaction, and
it hard-codes one of the four classification cases into SQL while the other three still need
the loop. One mechanism that handles every case beats two that disagree at the edges.

**Drop the mutable `state` column and fold the log to derive the current state.** Rejected:
it makes every read a scan and an aggregate, and it puts the current state behind a reduction
that must agree with the state machine. ADR-0023 fixed a `tasks` table carrying the state.

**A mutex, or serializing every task write through one thread.** Rejected because it is a
guarantee that holds only inside one process. Two `contributron` processes against one
SQLite file are not prevented today, and the guard is correct for them without anybody
remembering to think about it.
