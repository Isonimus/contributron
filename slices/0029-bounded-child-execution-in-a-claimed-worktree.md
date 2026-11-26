---
id: '0029'
title: "Bounded child execution in a claimed worktree"
type: slice
status: accepted
date: 2026-11-25
supersedes: []
superseded_by: []
---

## Goal

Run a child process for an agent task inside the worktree slice 0027 claims for that
attempt, bounded by the limits slice 0025 put in the task contract, and record the outcome
the lifecycle declares. This is the first code path in the repository that creates a
`Running` row, so it is the first on which ADR-0024's "reconciliation is mandatory on
startup" actually binds, and the first that can assert the half of standing invariant 12
that slice 0027 had to leave unenforced because nothing executed.

Two open ledger items fold in. The `[feature]` item asking for the execution half of
invariant 12 closes here: its recorded shape is "the spawn's working directory is the
claimed path and the child inherits no path outside it", which is what scenarios 1 and 2
assert. The `[bug]` item that a reclaimed attempt whose worktree could not be cleared is
never revisited closes by its second route: ADR-0028 wanted the abandoned claim to be
loud, nothing surfaced the reconciliation report to anybody, and the command added here
prints every outcome the pass produced before it dispatches anything.

The capability check this slice adds closes no ledger line, because none was open for it.
It is the roadmap's M3 entry for capabilities declared in the task contract and checked
before dispatch (ADR-0023), reaching the one capability this slice can genuinely gate:
`ReadWorktree`, which is exactly the effect a child spawned in the claimed checkout
performs.

What this slice deliberately does not do is name an agent. The command takes the program to
run as an argument, so the process machinery is proven against a trivial command before an
adapter's result shape is argued about. The Claude Code CLI adapter, and with it the
decision about where a report is persisted and in what normalized shape, stay the open
deferral ADR-0023 recorded; the ledger line for it is untouched.

## Definition of Done

- **Scenario 1: the child runs in the claim and nowhere else**
- **Given** a queued task granting `ReadWorktree`, and a repository whose head commit the
  task's `head_sha` names
- **When** it is dispatched
- **Then** the child's working directory is the claimed worktree path, and a child that
  prints its own working directory prints that path

- **Scenario 2: the child inherits no path from the parent**
- **Given** a dispatch whose parent process holds an environment variable naming a path
  outside the worktree
- **When** the child runs
- **Then** the child's environment holds no variable at all, and a child that prints its
  environment prints nothing

- **Scenario 3: a task that was not granted the worktree is refused before anything exists**
- **Given** a queued task whose capability set does not hold `ReadWorktree`
- **When** it is dispatched
- **Then** the dispatch is refused naming the missing capability, no worktree is created,
  no child is spawned, and the row is still `Queued` with no recorded transition

- **Scenario 4: a program that is not an absolute path is refused before the claim**
- **Given** a dispatch whose program is a bare name or a relative path
- **When** it is dispatched
- **Then** the dispatch is refused naming the program, and no worktree is created

- **Scenario 5: a clean exit is `Reported` and the output reaches the caller**
- **Given** a task whose program exits zero after writing to stdout
- **When** it is dispatched
- **Then** the row is `Reported`, the recorded transitions are `Queued` to `Running` to
  `Reported`, the captured stdout is returned to the caller, and neither the worktree nor
  its branch is left behind

- **Scenario 6: a non-zero exit is `Failed` carrying the code**
- **Given** a task whose program exits with status 3
- **When** it is dispatched
- **Then** the row is `Failed` with reason `ExitCode { code: 3 }`, and that reason is
  readable from the transition log rather than only from the return value

- **Scenario 7: a child killed by another process is `Failed` carrying the signal**
- **Given** a task whose program terminates itself with `SIGTERM` before its limits expire
- **When** it is dispatched
- **Then** the row is `Failed` with reason `Signal { signal: 15 }`, distinguished from a
  limit breach because this slice did not send that signal

- **Scenario 8: the wall-clock limit is enforced against a real child**
- **Given** a task whose limits allow one second and whose program sleeps far longer
- **When** it is dispatched
- **Then** the child is killed, the row is `Failed` with reason
  `LimitBreached { limit: WallClock }`, the dispatch returns within one poll interval plus
  one second of the limit, and the child process no longer exists

- **Scenario 9: the output limit is enforced and the capture is bounded**
- **Given** a task whose limits allow a small number of output bytes and whose program
  writes far more
- **When** it is dispatched
- **Then** the child is killed, the row is `Failed` with reason
  `LimitBreached { limit: OutputBytes }`, and the output handed back to the caller is no
  longer than the declared limit, so a runaway child cannot exhaust the parent's memory

- **Scenario 10: a claim left by an interrupted dispatch does not block its own retry**
- **Given** a queued task whose previous dispatch died between claiming the worktree and
  writing the `Running` row, leaving a locked worktree for that same attempt
- **When** it is dispatched again
- **Then** the stale claim is cleared, the dispatch proceeds, and the attempt number is
  unchanged, because ADR-0023 charges only the `Lost` to `Queued` edge with incrementing it

- **Scenario 11: the command reconciles before it dispatches, and says what it found**
- **Given** a store holding a `Running` row whose recorded worker names a pid that cannot
  exist
- **When** the command runs
- **Then** the reconciliation pass runs first, that row is `Lost`, every outcome the pass
  produced is printed on stdout including any cleanup failure, and only then is the new
  task queued and dispatched

- **Scenario 12: a dispatch does not reconcile a repository it was not pointed at**
- **Given** a store holding a `Running` row of a different repository with a dead owner
- **When** the command runs against this repository
- **Then** that row is untouched and reported as belonging to another repository's pass,
  which is ADR-0028's scope decision holding at the point an operator can observe it

## Design

### What already exists, and what is reused

`crates/worker/src/worktree.rs` claims, locks, releases and lists the per-attempt worktree,
and `crates/worker/src/liveness.rs` produces this process's own `WorkerLiveness` through
`ProcFs::current`. Both are reused unchanged; this slice adds no git invocation of its own,
which is the point of having put them in a crate. `crates/worker/src/reconcile.rs`
is reused unchanged as well, called by the new command before it dispatches.

`contributron_domain::task` already carries everything the outcome needs: `TaskLimits` with
`wall_clock` as a `Duration` and `max_output_bytes`, `FailureReason` with its three
variants, and `BreachedLimit` with its two. Nothing new is added to the domain crate, which
is the test of whether slice 0025 picked the right vocabulary: this slice is its first
consumer and it fits. `EventStore::transition_task` is the only writer of `tasks.state`
(invariant 13), and this slice adds no second one, so `scripts/lint-task-state-writer.mjs`
keeps passing without an exemption.

What is deliberately not reused is `tokio`, which `crates/poll` uses for the watch loop. One
child with two pipes and a deadline needs two reader threads and a poll loop, and pulling an
async runtime into the worker crate to supervise a single process would buy nothing and
would put a second concurrency model in a crate whose other three modules are synchronous.
The worker crate stays free of async until something in it genuinely waits on many things at
once.

### The order of the steps, and why it is that order

A dispatch is: check the capability, clear any stale claim for this attempt, claim, write
`Running`, spawn, wait under the limits, clear the claim, write the terminal state.

Two of those orderings are load-bearing and are the same reasoning ADR-0028 recorded for
the reclaim path, which is why that ADR is cited at both sites rather than restated.

`Running` is written before the spawn. A death between them leaves a `Running` row whose
recorded worker is this now-dead process, which the next pass reclaims; the reverse leaves
an orphan child with a `Queued` row that nothing connects to it, because only `Running` rows
name a worker.

The claim is cleared before the terminal state is written. A death between them leaves the
row `Running` with a dead owner, which the next pass reclaims and clears again, idempotently;
the reverse leaves a terminal row with a locked worktree that reconciliation never revisits,
because it reads only `Running` rows. That is precisely the defect the `[bug]` ledger line
this slice closes described, and writing the terminal state first would reintroduce it on
the success path, where it would be the common case rather than an edge.

Clearing a stale claim before claiming is new here and has no equivalent in the reclaim
path. It exists because the three steps before `Running` can be interrupted: a death between
`claim` and the `Running` write leaves the worktree on disk while the row still says
`Queued`, and ADR-0023 does not increment the attempt on a re-dispatch of a queued task, so
the retry would ask git to add a worktree at a path that already exists and fail forever.
Clearing first is safe because the row being `Queued` is itself the proof that no live
worker owns that path: a live owner would be named in a `Running` row. `release` is
idempotent by ADR-0028, so the call costs nothing in the ordinary case.

### The capability gate

The check is `capabilities.contains(Capability::ReadWorktree)`, run before the stale-claim
clear and therefore before anything exists on disk. This is the engine as the security
boundary (roadmap principle 1) at its smallest honest size: one capability, checked at the
one place the effect happens, refused rather than negotiated. It is not a policy engine and
the slice does not call it one. A vocabulary of three read capabilities with one of them
enforced is still a gate; what it is not yet is a dispatcher that routes several effects
through a shared check, and that arrives with the second effect, not by being designed
against the first.

### Limits, and how they are enforced

The child is spawned with both pipes captured. Two reader threads, one per stream, read into
a buffer that stops growing at `max_output_bytes` and raise a flag once the limit is passed;
the main thread polls `try_wait` on an interval until the child exits, the flag is raised, or
the deadline passes, then kills the child in the latter two cases and joins the readers.

The poll interval is a named constant at 10ms. `TaskLimits` measures wall-clock in whole
seconds and refuses zero, so the smallest limit expressible is one second and the interval is
one percent of it: the overshoot a scenario can observe is bounded by the interval, which is
what scenario 8 asserts rather than asserting an exact duration.

Reading on threads rather than reading the pipes inline is not decoration. A child that
fills a pipe buffer and is never drained blocks in `write`, so an inline reader that waits on
the process and a process that waits on the reader deadlock, and the wall-clock limit would
be the only thing that ever ended it: the limit would appear to work while actually masking a
hang, which is the shape of silent failure the quality bar forbids.

The capture is capped rather than truncated after the fact. A child that writes a gigabyte
must not cost the parent a gigabyte of memory before the limit is noticed, so the buffer
stops growing at the limit and the excess is counted, not stored. Scenario 9 asserts the
returned output is no longer than the limit, which is the observable form of that.

Precedence is fixed and the order is declared rather than incidental: the output flag is
checked before the deadline, so a child that breaches both is reported as `OutputBytes`. A
child this slice killed is never reported as `Signal`, because the signal it died of is the
one sent here and reporting it would turn a limit breach into an apparently external event.
Scenario 7 is what keeps the genuine `Signal` path distinguishable from that.

### The command

`contributron investigate` takes the store, the repository to work in, the pull request
number, the agent id, the task description, the limits, and the program and arguments to run.
The event identity is not a flag: the command reads the latest recorded observation for that
pull request number out of the store and derives the task id from its event id, so a task can
only be dispatched against state this system actually observed. The worktree root defaults to
a `worktrees` directory beside the store file and is overridable.

The command reconciles before it queues anything, which is ADR-0024's startup mandate, and
prints every list the pass returns. That print is the whole of what closes the `[bug]` ledger
line: the pass already reported cleanup failures as values and nobody ever looked at them.

The limits are flags with defaults rather than constants, because an operator changing the
wall-clock bound of an investigation is an ordinary thing to want and a recompile is not an
ordinary way to want it.

## Verification

Unit and integration tests, in `crates/worker/tests/execute.rs` unless noted. Every scenario
is assertable in a test: there is no rendering, timing-sensitive animation or runtime-only
behaviour here, so no `scripts/*-verify.mjs` is added. The one timing assertion, scenario 8,
is a bound rather than an equality and is stated as such.

- Scenario 1: `the_child_runs_with_the_claimed_worktree_as_its_working_directory`, which
  dispatches `/bin/pwd` and compares its stdout against the claimed path.
- Scenario 2: `the_child_inherits_no_environment_from_the_parent`, which sets a variable on
  the spawned command's parent-side configuration, dispatches `/usr/bin/env`, and asserts the
  output is empty. The parent's own environment is not mutated: `std::env::set_var` is unsafe
  under edition 2024 and forbidden here, and a test that mutates process-global state is a
  test that depends on which other tests share its binary.
- Scenario 3: `a_task_without_the_worktree_capability_is_refused_before_any_claim`, which
  asserts the error, that the worktree root holds no entry, and that `task_transitions` is
  empty.
- Scenario 4: `a_program_that_is_not_an_absolute_path_is_refused`.
- Scenario 5: `a_clean_exit_is_reported_and_the_claim_is_gone`, which asserts the state, the
  three recorded transitions in order, the returned stdout, and that neither the worktree
  entry nor the branch exists.
- Scenario 6: `a_non_zero_exit_is_failed_carrying_the_code`, reading the reason back through
  `task_transitions` rather than only from the return value.
- Scenario 7: `a_child_that_signals_itself_is_failed_carrying_the_signal`.
- Scenario 8: `a_child_that_outruns_its_wall_clock_limit_is_killed_and_failed`, which asserts
  the reason, an elapsed time below the limit plus a stated margin, and that the pid is gone.
- Scenario 9: `a_child_that_outruns_its_output_limit_is_killed_and_its_capture_is_bounded`.
- Scenario 10: `a_claim_left_by_an_interrupted_dispatch_does_not_block_its_own_retry`, which
  claims the worktree by hand, leaves the row `Queued`, and dispatches.
- Scenarios 11 and 12: `crates/cli/tests/investigate.rs`, which seeds a store with an
  observation and a `Running` row whose worker names an impossible pid, runs the command
  against a temporary repository, and asserts on stdout and on the stored rows. Scenario 12
  seeds a second row under a different owner and repository and asserts it is untouched.

The existing suites are the regression boundary for what this slice must not disturb:
`crates/store/tests/tasks.rs` for the guarded transition, `crates/worker/tests/reconcile.rs`
for the pass, and `scripts/lint-task-state-writer.mjs` for the single-writer rule, which this
slice is the first new caller to be checked against.

## As built

Thirteen tests in `crates/worker/tests/execute.rs` and two in `crates/cli/tests/investigate.rs` cover every Definition-of-Done scenario and four review findings. 242 workspace tests pass (up from 227 at the start of the slice).

The 2026-11-26 adversarial correctness review (Sonnet 5, briefed blind to intent, aware of law) returned five findings. Three important, one nit, one defence-in-depth. Each important finding has a test that failed before the fix and passes after.

1. **A second dispatch for the same `(event_id, agent)` destroyed the live claim** (important, reproduced in `a_second_dispatch_for_the_same_event_and_agent_does_not_destroy_the_live_claim`). `write_task` is first-write-wins, so a second caller carried on with a stale local `Queued` value and `release` destroyed the first caller's live worktree before any CAS could refuse the stale handle. Fixed by reading the stored row at the top of `dispatch` and refusing unless it is `Queued` at the caller's attempt, which is the only state in which `release` is safe. Two new error variants, `NoSuchTask` and `NotDispatchable`.
2. **A spawn failure stranded a `Running` row with a live-worker record** (important, reproduced in `a_spawn_failure_does_not_strand_the_row_as_running`). `run_child` returning `Spawn` or `ReadFailed` after the `Running` write left the row claimed by this live worker; reconciliation would classify the owner `Live` forever. Fixed by a compensating transition on the forward path: release the worktree, write `Failed { SpawnFailed }`, surface the original error. `FailureReason::SpawnFailed { message }` added to the domain enum as a backward-compatible extension (slice 0025 forgot this case); the store's JSON encoding handles the new variant with no schema change.
3. **A fast-exiting leader with an orphan grandchild stranded the dispatch** (important, reproduced in `a_fast_child_with_an_orphan_grandchild_does_not_strand_the_dispatch`). `sh -c 'sleep 3600 &'` returned 0 instantly but `reader.join` blocked for the grandchild's lifetime, since the grandchild inherited the stdout pipe. The wall-clock limit never applied. Fixed by always signalling the whole process group with SIGKILL before joining the reader, in every poll_until_done outcome, so orphan grandchildren are reaped and EOF propagates immediately. A new `kill_group` helper, used alongside the existing `kill_and_reap` on the cap/deadline paths.
4. **The deadline check preceded the natural-exit check** (nit, accepted on trace). A child that exited just before the deadline could be recorded as `LimitBreached(WallClock)` within one 10ms poll window. Fixed by re-ordering `poll_until_done` to cap > natural-exit > deadline, with the reasoning stated at the site: cap wins over natural exit (the output has been observed over the limit), natural exit wins over deadline (the child finished in time).
5. **Reader panics were silent** (defence in depth). The reviewer could not construct a trigger and the finding is a fail-loud invariant concern rather than a reproduced defect. `reader.join` now returns a panic signal that surfaces as `ReadFailed`, matching invariant 3's no-swallowed-errors rule.

One deviation the slice design did not predict: a `nix` workspace dependency was added, scoped to `crates/worker`, for `kill(-pgid, SIGKILL)`. `unsafe_code = "forbid"` ruled out a direct `libc` call, and `nix`'s safe wrappers were the smallest way to signal a process group. Measured on 2026-11-26: without the group kill, `sh -c 'sleep 30'` with a 1s limit took 30.09s; with it, under 50ms.

One pre-existing boyscout tidy in the same commit: `crates/cli/Cargo.toml` gained `tokio` as a dev-dep with `test-util`, so `cargo test -p contributron-cli` no longer fails on `start_paused = true`. The workspace feature unification was hiding the gap on full-workspace runs. `crates/react` and `crates/poll` already declare it the same way.
