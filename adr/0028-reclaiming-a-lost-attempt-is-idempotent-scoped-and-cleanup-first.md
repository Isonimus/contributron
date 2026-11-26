---
id: '0028'
title: "Reclaiming a lost attempt is idempotent, scoped and cleanup-first"
type: architecture
status: accepted
date: 2026-11-25
supersedes: []
superseded_by: []
---

# ADR-0028: Reclaiming a lost attempt is idempotent, scoped and cleanup-first

## Context

ADR-0024 decided what a lost worker *is*: a `Running` row whose three liveness signals cannot
belong to a living process. It also made the startup pass mandatory. It did not say how that
pass behaves when it is interrupted, when it holds the wrong repository's worktrees, or when
one of many tasks cannot be decided, because at the time there was no pass to observe.

Slice 0027 built it, and the 2026-11-25 adversarial review of that slice found four defects
that are all the same defect wearing different clothes: the reclaim path was written for the
case where it runs to completion, and every interruption of it stranded exactly the thing the
path exists to reclaim. Each was reproduced before being fixed.

**1. Clearing a claim was not idempotent.** `release` ran `worktree unlock`, `worktree remove`
and `branch --delete` unconditionally. Git errors on every "already done" state: `unlock` on
an unlocked worktree, `remove` on one it does not list, `branch --delete` on an absent branch.
The first such error returned early and the remaining steps never ran. Reproduced by
unlocking a claim by hand and calling `release`, which then left the checkout and the branch
in place. The consequence is not a failed cleanup, it is a permanent one: a worker that died
between `worktree add` and `worktree lock` leaves an unlocked worktree, the reclaim fails at
the first step, and no later pass revisits it, because reconciliation reads `Running` rows and
that row is `Lost` by the time the cleanup is attempted.

**2. The state change was written before the cleanup.** With that order, a process death
between the two statements leaves a `Lost` row whose worktree is still locked, which nothing
revisits for the same reason. Reversed, the same death leaves a `Running` row with a dead
owner, which is the input the next pass is built to handle.

**3. The pass was not scoped to its own repository.** It read every `Running` task in the
store while holding one `AttemptWorktrees`, which is bound to one git repository. Reproduced:
a dead `Running` task of repository B, reconciled with repository A's worktrees, was marked
`Lost` and its cleanup then ran against the wrong repository and failed. B's worktree and
branch survived, and the row was `Lost`, so nothing would look at it again.

**4. One undecidable task abandoned the whole pass.** A `/proc` record that exists and does
not parse propagated out of the loop through `?`. Reproduced with a fixture process table
holding one malformed stat record: the record of every task already reclaimed, including its
cleanup failures, was discarded with the error, and the prune never ran.

The common root is that the pass treated the happy path as the path. The three decisions below
are what make every one of its states resumable, and the fourth is what keeps its report
honest when part of it cannot be completed.

## Decision

### Clearing a claim is idempotent

The operation that clears an attempt's worktree asks git what it currently reports and acts on
the difference: unlock only a worktree git lists as locked, remove only one git lists, delete
only a branch that exists. Running it twice, or on an attempt that never claimed anything,
succeeds and does nothing.

Git's exit codes are not parsed to distinguish "already done" from "genuinely failed", and
git's stderr is never interpreted. The state is queried first and the error is reported as
git worded it. Interpreting git's messages would make this code's correctness depend on the
wording of another project's error strings.

### The worktree is cleared before the state is written

In that order, and the order is the decision rather than an implementation detail. Every
interruption of the reclaim then leaves the task `Running` with a dead owner, which the next
pass reclaims from the beginning at no cost, because the step before it is idempotent. The
opposite order converts an interruption into a terminal row with a live claim on disk, and a
terminal row is one no pass reads.

The state change is still written when the cleanup fails. The worker is gone either way, and
the row's correctness does not depend on git's bookkeeping. What is left behind is then an
operator's problem, which is what ADR-0024 consequence 4 already decided an unresolvable claim
should be.

### A reconciliation pass is scoped to one repository

The pass names the repository it is reconciling, and a `Running` task whose recorded
repository context names another one is left untouched for that repository's own pass. A
worker holding one repository's worktrees has no basis to decide anything about a task whose
worktree lives in a repository it cannot see, and in particular must not mark it terminal.

### A reconciliation pass is total

Every per-task outcome is a field in the pass's report: reclaimed, left running, another
repository's, undecidable, failed cleanup, failed prune. A single task's unreadable signal, or
a cleanup git refuses, never aborts the pass and never discards the record of the tasks
already finished.

The two conditions that do abort it are a store that cannot be read and a guarded transition
that is refused, both for the reason ADR-0026 gives: only a row whose owner cannot exist is
updated here, a dead owner cannot have written to it, and standing invariant 13 says nothing
else writes `tasks.state`, so a refusal means one of those three statements is false.

An undecidable task is left `Running` with no verdict guessed in either direction. Reporting
it live strands work nobody is doing; reporting it lost reclaims a worktree from a running
agent. ADR-0024 chose decidable signals precisely so that this case is rare, and rare is not
the same as resolvable.

## Consequences

1. The reclaim path is resumable at every point. There is no partial state it can be
   interrupted into that the next pass cannot complete, which is what makes "run it again"
   the correct response to a failed startup rather than a hope.
2. A terminal task's worktree is never revisited by a later pass. This is deliberate, and it
   is the one state the decisions above do not make self-healing: a cleanup that genuinely
   fails leaves a locked worktree an operator resolves. A ledger item carries the missing
   half, which is that nothing yet makes it loud.
3. The statement order rests on a code comment and this ADR, not on a test. Reversing the two
   statements passes the whole suite, which was checked on 2026-11-25 rather than assumed:
   discriminating them requires killing the process between two statements. This is recorded
   as a ledger `[audit]` item naming the harness that would close it, because an enforcement
   claim nobody verified is worse than an honest gap.
4. Multi-repository operation needs one pass per repository, each with that repository's
   worktrees. There is no single pass over everything, and a caller that wants one builds it
   out of scoped passes rather than widening the scope of one.
5. The pass's report is a value with six outcome lists rather than a `Result` with a tidy
   error. A caller that only checks for an error learns nothing, so the report carries
   `is_clean()` for the question "did this pass finish its own business".

## Alternatives considered

**Parsing git's stderr to tell "already done" from a real failure.** Rejected: it makes this
code's correctness depend on the wording of git's error messages, which are not an interface.
Querying the reported state first costs one `worktree list` per reclaim and answers the
question directly.

**Making the cleanup transactional with the state change.** There is no transaction spanning
SQLite and a filesystem, and inventing one (a journal of intended cleanups, replayed on
startup) is a second durable state machine to keep correct. The cleanup-first order gets the
same resumability from the existing one, because the task row *is* the journal: a `Running`
row with a dead owner means "this attempt was not finished being reclaimed".

**Retrying a failed cleanup inside the pass.** Rejected because the failures observed are not
transient: a repository that moved, a worktree an operator locked for their own reasons, a
permission problem. A retry loop converts a condition that needs a human into a spin, and
ADR-0024 already decided an abandoned claim should be resolved deliberately rather than
steamrolled.

**Leaving the task `Running` when its cleanup fails, so a later pass retries both.** Attractive
for symmetry with the interrupted case, and rejected: it keeps a row looking like work in
progress when the worker is provably gone, which is the exact misreporting ADR-0024 refused a
pid-only comparison over. The state must say what is true about the worker; the leftover
worktree is a separate fact and gets a separate report.

**A single global pass that groups tasks by repository itself.** It would need a map from a
repository context to a local checkout, which is operator configuration that does not exist
yet, and inventing its shape here would be a decision made from zero deployments. One scoped
pass per repository composes into that later without changing this decision.

**Aborting the pass on the first undecidable task, on the grounds that an unreadable `/proc`
means something is badly wrong.** Rejected on the measured consequence: it discards the
completed reclaims and skips the prune, so one unreadable record makes the pass do less than
no pass at all. A total pass with an undecidable task reported is strictly more information.

## Amendment - 2026-11-26: the cleanup-first order applies to the forward path too

Slice 0029's dispatch path compensates for a `run_child` failure after the `Running` write (program not executable, read error) by releasing the worktree and then writing a terminal `Failed { SpawnFailed }` row, in the same order this ADR recorded for reclaim. Found by the 2026-11-26 adversarial review as the second of three important findings: without the compensation, the row stayed `Running` with THIS live worker named on it and reconciliation would classify the owner `Live` forever.

The reasoning is the same as decision 2 of this ADR, applied to a different trigger. A death between the release and the terminal state leaves the row `Running` with a dead owner, which the next reconciliation pass reclaims and clears again, idempotently. The reverse order leaves a terminal row with a locked worktree that reconciliation never revisits, because it reads only `Running` rows. The argument this ADR made for the reclaim path transfers verbatim: what differs is which code path hits it, not what the right order is.

What this amendment adds is a scope clarification, not a new rule: "cleanup before the state change" is the invariant, and it binds any code that moves a row out of `Running`, whether that is a reclaim pass or a live worker's own compensation. Standing invariant 14's wording already reads as that general rule.
