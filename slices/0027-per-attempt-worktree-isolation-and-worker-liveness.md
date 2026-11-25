---
id: '0027'
title: "Per-attempt worktree isolation, worker liveness and startup reconciliation"
type: slice
status: accepted
date: 2026-11-25
supersedes: []
superseded_by: []
---

# Slice 0027: Per-attempt worktree isolation, worker liveness and startup reconciliation

## Goal

Build the half of agent execution that ADR-0024 already decided: a locked Git worktree
created per task attempt at the task's recorded `head_sha`, a worker liveness record read
from `/proc`, and a startup pass that classifies every `Running` row it finds and reclaims
the ones whose owner cannot exist. Slice 0025 shipped the contract and the persistence; this
slice makes the `Lost` state reachable from on-disk evidence instead of being a variant
nothing can produce.

Nothing in this slice spawns a child process, talks to the Claude Code CLI or checks a
capability before dispatch. Those are the other three M3 roadmap bullets and they depend on
a result shape that is an open ledger deferral ("where an agent's report is persisted, and
in what normalized shape"), so a Definition of Done written for them today would be a guess
corrected at merge. What is in scope is exactly what ADR-0024 fixed in writing, which is
why its acceptance criteria can be written before the code.

Ledger items this slice answers:

- `[feature]` Enforce standing invariant 12 (every attempt runs in a locked per-attempt
  worktree at the recorded `head_sha`; a `Running` row names pid, start-time and boot id),
  `pending (LEDGER)` until the first M3 execution slice ships (ADR-0024). This slice ships
  the worktree half and the classification half; the row-naming half becomes reachable only
  when a dispatcher writes a `Running` row, which is the next slice. The line is deleted at
  merge, not at scaffold: until the tests exist it is still the only record of the debt.
- `[feature]` Enforce the single-writer half of standing invariant 13 with a check
  (ADR-0026). The ledger line names startup reconciliation as the exact place a later
  operator would add the forbidden bulk `UPDATE ... WHERE state = 'running'`. This slice
  writes that reconciliation, so it is the slice that must make the prohibition executable
  rather than aspirational. Closed here.

Ledger items deliberately left open: portable liveness for non-Linux platforms (a port
supersedes ADR-0024 rather than patching around it), and the two ADR-0023 deferrals about
the report shape and the task-to-observation link.

## Definition of Done

- **Given** a repository and a task recording a `head_sha`
- **When** an attempt claims a worktree
- **Then** a worktree exists at a path derived from the task id and the attempt, its
  checkout is at that exact `head_sha`, and a branch named
  `contributron/task/<task_id_short>/<attempt>` points at it

- **Given** a freshly created attempt worktree
- **When** the claim completes
- **Then** `git worktree list --porcelain` reports it locked, and the lock reason names the
  full task id and the attempt

- **Given** a locked attempt worktree
- **When** removal is attempted without unlocking first
- **Then** the removal fails rather than succeeding, and the worktree and its checkout are
  still present afterwards

- **Given** an attempt that reached a terminal state and whose cleanup never ran
- **When** the next attempt of the same task claims a worktree
- **Then** it succeeds, because both the path and the branch name carry the attempt number,
  and the stale attempt's branch is still present and untouched

- **Given** the current process
- **When** its liveness record is read
- **Then** the record carries this process's pid, a start-time in clock ticks matching
  `/proc/<pid>/stat` field 22 read independently, and the host's
  `/proc/sys/kernel/random/boot_id`

- **Given** a liveness record whose boot id differs from the current host's
- **When** it is classified
- **Then** the verdict is lost, with a reason naming the boot id mismatch, and no `/proc`
  lookup for the pid is required to reach it

- **Given** a liveness record naming a pid that is not alive
- **When** it is classified
- **Then** the verdict is lost, with a reason naming the absent process

- **Given** a liveness record naming a live pid but a start-time that differs from that
  pid's actual start-time
- **When** it is classified
- **Then** the verdict is lost, with a reason naming the pid reuse, and not live

- **Given** a liveness record whose boot id, pid and start-time all match a living process
- **When** it is classified
- **Then** the verdict is live and the owning task is left alone

- **Given** a store holding a `Running` task whose owner cannot exist and a `Running` task
  owned by a living process
- **When** startup reconciliation runs
- **Then** the first row is `Lost` at the same attempt number, the second row is still
  `Running` with its liveness columns unchanged, and `task_transitions` holds exactly one
  new row, for the first task

- **Given** a `Running` task whose owner is gone and whose locked worktree is still on disk
- **When** startup reconciliation runs
- **Then** the worktree is unlocked, removed and pruned, its branch is deleted, and
  `git worktree list` no longer reports it

- **Given** reconciliation that has marked a row `Lost`
- **When** the row is inspected
- **Then** it is still `Lost` and was not advanced to `Queued`: re-dispatch is a separate
  decision and ADR-0023 charges the retry edge with incrementing the attempt

- **Given** the workspace source
- **When** the single-writer check runs
- **Then** exactly one site writes `tasks.state`, and a second site, including a bulk
  `UPDATE ... WHERE state = 'running'`, fails the check

- **Given** a non-Linux target
- **When** the worker crate is compiled for it
- **Then** compilation fails with a message naming `/proc` and ADR-0024, rather than
  building a pid-only comparison

## Design

### A new crate

The worktree and liveness code goes in `crates/worker`, a new workspace member. The
workspace manifest's own comment says the layout stays flat "until a boundary earns a crate
of its own", and this one earns it on a property no existing crate has: it is the only code
that shells out to `git` and reads `/proc`, so it is the only code that cannot compile off
Linux. Putting it in `crates/react` would make the reactor, which is pure async logic over
the poll and store crates, non-portable by association, and the compile_error guard would
then fire for every consumer of the reactor rather than for the consumers of execution.

What was considered and not reused: `crates/github` already runs IO at a boundary, but it is
the provider adapter and invariant 1 keeps provider concepts inside it, so a git-local
concern does not belong there. `crates/store` owns persistence and already holds
`transition_task`; reconciliation calls it rather than reimplementing the guarded update,
which is what keeps ADR-0026's single-writer clause true. `WorkerLiveness` already exists in
`crates/domain` from slice 0025, with its own validating constructor, so this slice adds a
reader that produces that type and adds no second representation of the same three fields.
`std::process::Command` is used directly for git rather than adding a git library
dependency: the probe that produced ADR-0024's numbers drove the real `git` binary, so the
measurements only hold for the thing being measured, and the operations in scope are five
subcommands with porcelain output.

### Naming and paths

Branch `contributron/task/<task_id_short>/<attempt>` and a worktree path of the same shape
under a root the caller supplies, per ADR-0024. The ADR fixes the shape but not the length
of `<task_id_short>`, so this slice fixes it at 12 hex characters as a named constant. 12 is
not a collision argument dressed up as a number: the full 64-character task id is recorded
in the lock reason and in the row, so the short form is a path-length convenience and the
identity is never read back from the path. Git's own abbreviation default starts at 7 and
grows with repository size, which is exactly the behaviour a stable path cannot have.

The worktree root is a constructor parameter, not a derived or compiled-in location. Nothing
in this repo hardcodes an absolute path, and more specifically the tests need a temp root
while the eventual CLI wiring needs an operator-visible one.

### Liveness

`/proc/<pid>/stat` field 22 is read by splitting on the last `)` first, because the second
field is the executable name in parentheses and may itself contain spaces and parentheses.
This is the one parsing hazard in the file and it is the reason the reader does not simply
split on whitespace. Verified against the probe's own reading: 760852 ticks at `CLK_TCK` 100
against 7608.54 seconds of uptime.

Classification follows ADR-0024's four cases in its order, and the order is load-bearing:
the boot id is compared first because it is a single file read that settles the case without
any per-pid lookup, and because after a reboot the pid and start-time pair can legitimately
collide with a dead worker's.

Pid liveness is tested with `/proc/<pid>` existing rather than `kill(pid, 0)`: the signal
probe needs the pid to be signalable by this user, so it conflates "gone" with "owned by
somebody else", and a worktree claimed by another user's worker is not a worktree whose
owner is gone.

### Reconciliation

`EventStore::list_tasks` already exists, so reconciliation reads every task, filters
`Running` in Rust, classifies each one, and calls `transition_task` once per lost row. The
filtering is deliberately not a SQL `WHERE state = 'running'` feeding a bulk update: ADR-0026
forbids that shape, and the per-row call is what carries the expected attempt into the
`WHERE` clause and writes the matching `task_transitions` row in the same transaction.

Reconciliation marks `Lost` and stops. It does not advance to `Queued`, because ADR-0023
makes that edge the one that increments the attempt, and a reclaim pass that also re-queued
would decide a retry policy this slice has no basis for.

Cleanup order per reclaimed attempt: unlock, remove the worktree, delete the branch, then
`git worktree prune` once for the whole pass. Unlock before remove because the probe showed
`remove --force` refusing a locked worktree; prune last and once because it is bookkeeping
over the whole root rather than per attempt. A cleanup failure is reported, not swallowed:
the row is already `Lost` by then, and a worktree that could not be removed is the evidence
an operator needs.

### The single-writer check

`scripts/lint-task-state-writer.mjs`, wired as `npm run lint:task-writer` and run by
`npm run lint`. It scans the tracked Rust corpus for an `UPDATE tasks` statement that sets
`state` and fails unless there is exactly one, in `crates/store/src/lib.rs`. A grep-shaped
check is the right instrument here for the reason the ledger line gives: a test cannot see a
statement nobody calls, so the thing to assert is the absence of a second site, not the
behaviour of the first. It is a lint, so it says what it found and where.

## Verification

Unit and integration tests, by Definition-of-Done scenario:

- `crates/worker/tests/worktree.rs`: scenarios 1 to 4, plus three added after the adversarial
  pass (`release` is idempotent and tolerates a half-made claim, `is_locked` sees through a
  symlinked root, an option-shaped revision is refused). Each builds a real git repository in
  a temp directory, commits, and drives the real `git` binary, because the behaviour under
  test is git's and a mock would assert our belief about git rather than git.
- `crates/worker/tests/liveness.rs`: scenarios 5 to 9. Scenario 5 compares the reader's
  output against an independent read of `/proc/self/stat` in the test. Scenarios 7 and 8
  spawn a short-lived child to obtain a pid whose life and start-time the test controls:
  scenario 7 reaps it and then classifies, scenario 8 keeps it alive and perturbs the
  recorded start-time.
- `crates/worker/tests/reconcile.rs`: scenarios 10 to 12, plus three added after the
  adversarial pass (an unreadable signal leaves one task undecided without abandoning the
  pass, another repository's task is left for its own pass, a cleanup that genuinely cannot
  run is reported). Against a real store in a temp directory and a real git repository,
  asserting the `task_transitions` rows as well as the task states so that "exactly one new
  transition row" is checked rather than assumed.
- `scripts/lint-task-state-writer.mjs`, wired as `npm run lint:task-writer`, run by
  `npm run lint` and by the pre-commit hook: scenario 13. The negative half is proven by
  adding a second writer and asserting the script exits 1 naming it, recorded in the script's
  own header with the exact statement used.
- `crates/worker/tests/platform_guard.rs`: scenario 14. The real proof is
  `cargo check -p contributron-worker --target <non-linux>`, and this slice does not use it:
  only `x86_64-unknown-linux-gnu` is installed here, so wiring that check would mean a
  toolchain download in every CI run for something that would otherwise skip every time, and
  a check that always skips is the failure R11 exists to prevent. The test asserts instead
  that the non-Linux `cfg` guards a `compile_error!` and nothing else, and that its message
  names `/proc` and cites ADR-0024. That covers the risk that exists, which is the guard
  being deleted or relaxed into a silent fallback; it does not cover whether the compiler
  honours `compile_error!`, which is a language guarantee rather than a property of this
  repository. Stated here rather than discovered later.

No mutation check: `scripts/check-mutants.mjs` does not exist in this repo.

## As built

Shipped as `crates/worker`, a new workspace member, with 21 tests of its own. The workspace
moved from 206 tests to 227. `cargo fmt --check`, `cargo clippy --all-targets --all-features
-- -D warnings` and `npm run lint` are green.

Every Definition-of-Done scenario was met. Scenario 13's check is
`scripts/lint-task-state-writer.mjs`, which closed the invariant-13 ledger line, and the
single-writer clause of standing invariant 13 moved from `pending (LEDGER)` to `verified_by:`.
Standing invariant 12 moved from `pending (LEDGER)` to `verified_by:` for the worktree and
liveness halves, with its "no agent task executes outside" clause still pending, because
nothing executes yet; the ledger line was narrowed to that remainder rather than deleted.

### What the adversarial pass changed

One reviewer, Sonnet, correctness brief, blind to intent and to this slice's claims, given
the changed files plus `CLAUDE.md` and `adr/INDEX.md`. It returned seven findings. All seven
were accepted, six as defects and one as defence in depth after measurement contradicted its
premise. Four were in code written in this slice with no test watching the path, which is the
part worth recording: the tests written before the review covered the behaviour the slice set
out to build, and none of them covered what happens when that behaviour is interrupted.

1. **`release` was not idempotent, so a half-made claim could never be cleared (HIGH).** It
   ran `unlock`, `remove` and `branch --delete` unconditionally, and git errors on each
   "already done" state, so the first such error returned early and the rest never ran. A
   worker dying between `worktree add` and `worktree lock` therefore left a checkout and a
   branch that no later pass would remove, since reconciliation reads only `Running` rows and
   that row is `Lost` by then. Each step is now guarded by what git currently reports.
   Reproduced before the fix by unlocking a claim by hand and calling `release`.
2. **A crash between the state change and the cleanup leaked a locked worktree (MEDIUM).**
   The two statements were swapped so cleanup runs first: a death in between now leaves the
   row `Running` with a dead owner, which the next pass reclaims from the start, and
   `release` being idempotent makes repeating it free. This fix has **no test that fails
   without it**, which was checked rather than assumed: reversing the statements passes the
   whole suite, because discriminating the orders needs the process killed between two
   statements. It is argued in a code comment and carried as a ledger item instead of being
   claimed as verified.
3. **A mid-loop error discarded the record of work already done (MEDIUM).** One unreadable
   `/proc` record aborted the whole pass through `?`, dropping every completed reclaim and
   its cleanup failures and skipping the prune. Classification failures are now a field of
   the report, the task is left `Running` with no verdict guessed, and a prune failure is a
   field too rather than a return.
4. **The pass did not scope tasks to its own repository (MEDIUM).** It read every `Running`
   task while holding one repository's worktrees, so another repository's task was marked
   `Lost` and then "cleared" through the wrong repository: the row ended `Lost` with its real
   worktree still locked and nothing willing to revisit it. `reconcile` now takes a
   `ReconciledRepository` and leaves other repositories' tasks alone.
5. **Relative and symlinked roots resolved inconsistently (MEDIUM).** `path_for` resolved a
   relative root against this process's working directory while `git -C <repository>` resolved
   the same string against the repository, and `git worktree list --porcelain` reports
   resolved absolute paths, so `is_locked` answered `false` about a locked worktree. That is
   the failure direction that lets a second claim proceed over a live one. Both paths are now
   resolved once in the constructor, which is why `AttemptWorktrees::new` became fallible.
6. **An option-shaped revision reached git's argument parser (LOW).** Measured rather than
   assumed: git already refuses `--help` in the revision position by printing usage and
   failing, and refuses `-B` alongside `--detach` outright, so there is no wrong-state path
   here. Accepted as defence in depth anyway, because `--` costs one argument: the claim now
   passes `worktree add --detach -- <path> <sha>` and refuses a leading `-` before git sees
   it. Recorded at the site as defence in depth so a later reader does not go looking for the
   bug it fixed.
7. **The pre-commit hook checked the working tree rather than the commit (LOW).** The new
   lint was wired the way `lint-secrets.mjs` is, against `$root`, so a second writer staged
   and then fixed in the working copy would have greened a commit containing it: the defect
   stele:ADR-0018 exists to close, reintroduced by the very next check added. The script
   gained a directory walk for the case where it is handed a tree that is not a git
   repository, `crates` joined the hook's extraction list (85 files, roughly 90ms at the
   ~1.1ms per file that ADR measured), and the hook now passes `$staged`. Reproduced both
   ways before and after: with the statement staged and the working copy clean, the
   working-tree run exits 0 and the extracted-commit run exits 1 naming it.

The reviewer found no defect in `liveness.rs`, and said so explicitly about the parse on the
last `)`, the boot-id-first ordering and the `NotFound` handling.

Findings 1 to 4 are not local repairs: they settle how the reclaim path behaves when it is
interrupted, scoped wrongly, or partially blocked, and a later pass could undo any of them
without a test objecting. They are recorded as ADR-0028 with standing invariant 14, written in
the same change as this slice.

### Deviations from the plan above

1. **Scenario 14's proof is not the planned verify script.**
   `scripts/0027-verify.mjs` would have run `cargo check` against a non-Linux target, which
   needs that target's standard library installed. Only `x86_64-unknown-linux-gnu` is present
   here, so the script would have skipped on every run unless CI downloaded a toolchain
   forever, and a check that always skips is what R11 exists to prevent. The proof is
   `crates/worker/tests/platform_guard.rs`, which asserts the non-Linux `cfg` guards a
   `compile_error!` and nothing else and that its message names `/proc` and cites ADR-0024.
   It covers the guard being deleted or softened, not whether the compiler honours
   `compile_error!`, which is a language guarantee rather than a property of this repository.
2. **`contributron-worker` is a workspace member but not a workspace dependency.** Nothing
   consumes it yet and `unused_crate_dependencies` is warned on in this workspace, so the
   entry was left out with a comment saying it returns with its first consumer.
3. **Reconciliation is not wired into any command.** ADR-0024 makes the startup pass
   mandatory, and that mandate binds the first code path that creates a `Running` row.
   Nothing creates one yet, so wiring it now would mean designing the operator-facing
   worktree-root option against a dispatcher that does not exist. It lands with the slice
   that spawns the child.
4. **`task_id_short` was fixed at 12 hex characters**, which ADR-0024 left open. The reason
   is recorded as a constant's doc comment rather than only here.
5. **The invariant table's blank line before row 13 was removed** (boyscout). It split the
   markdown table in two, which rendered as two tables with the second one headerless.
