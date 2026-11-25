---
id: '0024'
title: "Worktree-per-task isolation and the worker liveness record"
type: architecture
status: accepted
date: 2026-11-25
supersedes: []
superseded_by: []
---

# ADR-0024: Worktree-per-task isolation and the worker liveness record

## Context

ADR-0023 defines a `Lost` state whose meaning is "the worker that owned this attempt is gone
and nobody observed the outcome". It deliberately does not say how that is determined. This
ADR does, and it also fixes the worktree layout the determination operates on, because the
two answers constrain each other: what a restarted worker can conclude depends entirely on
what the previous worker left on disk.

The alternative to deciding this from measurement was deciding it from the domain type,
which would have meant designing states against signals that may not exist. So the signals
were measured first. `scripts/worktree-lifecycle-probe.mjs`, wired as
`npm run probe:worktree-lifecycle`, was run on 2026-11-25 against two repositories of
different size, with these results.

**Cost of one worktree per task** (median of 7, each repeated 3 times, load average 1.8 to
3.2, ranges tight enough that contention is not moving the numbers):

| repository | tracked files | `.git` | `add` | `remove` | round trip |
|---|---|---|---|---|---|
| contributron | 134 | 2.5M | 29 ms | 21 ms | 50 ms |
| adversary | 671 | 23M | 51 ms | 32 ms | 84 ms |

Five times the tracked files costs 1.7 times the time, so the cost is dominated by fixed
bookkeeping rather than by materializing files, and it scales sub-linearly with checkout
size.

**Signals, identical on both repositories:**

- Git records no owning process. After the holding process is SIGKILLed, the worktree is
  still listed and `prune --dry-run` proposes nothing.
- A lock outlives its process and is a hard block: both `worktree remove` and
  `worktree remove --force` refuse a locked worktree, naming the lock reason.
- A pid is not an identity. `pid_max` on this host is 4194304 and pids are reused.
  `/proc/<pid>/stat` field 22 gives a start-time in clock ticks since boot (verified against
  `/proc/uptime`: 760852 ticks at `CLK_TCK` 100 against 7608.54 seconds of uptime), which
  disambiguates a reused pid. A living parent, by contrast, reads the child's outcome
  exactly, including `signal=SIGKILL`.
- Deleting a checkout without git leaves the administrative directory and the listing
  behind. Only `prune` clears them.
- A branch outlives its worktree, and re-creating the same branch name then fails with
  `a branch named '...' already exists`.

## Decision

### Worktree layout

One worktree per **task attempt**, not per task and not pooled. At 50 to 84 ms against an
agent task measured in minutes, the per-task cost is three to four orders of magnitude below
the work it carries, so a pool is an optimization with no case. The path and the branch are
derived from the task id and the attempt:

- branch `contributron/task/<task_id_short>/<attempt>`
- worktree created detached at the task's recorded `head_sha`, then the branch created from
  it

The attempt appears in both names because a branch outlives its worktree. The branch is
deleted when the attempt reaches a terminal state, and including the attempt means that a
cleanup which did not happen, precisely the case a lost worker produces, cannot block the
retry that follows it.

### The worktree is locked while the attempt is in flight

`git worktree lock --reason` naming the task id and attempt, taken immediately after
creation and released on terminal state. The lock is not a liveness signal: it survives the
death of every process, which the probe confirms. It is a **durable claim**, and because
`--force` does not break it, an unresolved claim has to be cleared deliberately rather than
steamrolled by the next run. That is the behaviour founding principle 3 wants: a worktree
whose owner vanished mid-task becomes something an operator resolves, not something a retry
silently overwrites.

### The liveness record

A `Running` task row carries three columns identifying the worker that owns it:

- `worker_pid`
- `worker_start_time`, from `/proc/<pid>/stat` field 22, in clock ticks since boot
- `worker_boot_id`, from `/proc/sys/kernel/random/boot_id`

The boot id is required, not belt and braces. Start-time is measured *since boot*, so after a
reboot a new process can legitimately hold both the same pid and the same start-time as a
dead one. Without the boot id the pair is ambiguous across exactly the event most likely to
have killed the worker in the first place.

A worker starting up classifies each `Running` row it finds:

1. `worker_boot_id` differs from the current boot id: the owner cannot exist. **`Lost`.**
2. Boot id matches and the pid is not alive: **`Lost`.**
3. Boot id and pid match but `worker_start_time` differs: the pid was reused. **`Lost`.**
4. All three match: another live worker instance owns this task. Leave it alone.

Case 4 cannot be the starting worker itself, since a restarted process has a new pid.

A task is marked `Lost` only through this classification. While a worker is alive it observes
its own children directly and records `Reported` or `Failed` from the actual exit status;
`Lost` is never inferred about a child whose parent is present.

### Startup reconciliation is mandatory

On startup, after classifying, the worker runs `git worktree prune` against the task worktree
root and removes the worktree and branch of every attempt it just marked `Lost`, unlocking
deliberately as it goes. Without this, bookkeeping from a dead worker accumulates invisibly
until it collides with a later attempt.

### This is Linux-only, and says so

`/proc` is not portable. The liveness probe is Linux-specific and the build fails loudly on
other platforms rather than degrading to pid-only comparison, which would silently
misclassify a reused pid as a live owner. That is the worst available failure mode: it leaves
a task that nobody is working on looking like one that is in progress. A portable
implementation supersedes this ADR; it does not get a silent fallback.

## Consequences

1. `Lost` is decidable from on-disk state alone, with no timeout and no guess. A restarted
   worker reaches a verdict immediately rather than waiting out a heartbeat interval.
2. The three liveness columns are worker-instance facts, not task facts, and they are
   meaningful only while the state is `Running`. They are cleared on every transition out of
   it, so a terminal row never carries a pid that outlived its meaning.
3. Contributron is now Linux-only in a way it was not before. This is a real narrowing of
   where it runs, recorded here rather than discovered in CI on another platform.
4. The lock makes an abandoned claim loud. An operator who deletes a task worktree by hand
   will find `remove` refusing until they unlock, which is correct: that worktree may be
   the only remaining evidence of what a lost agent was doing.
5. Per-attempt branch naming means a task retried many times leaves many branches if cleanup
   keeps failing. They are enumerable under one prefix and the attempt counter bounds them,
   so this is observable rather than mysterious.
6. The cost table is the measured refutation of a worktree pool. A future change that
   proposes one needs new numbers, not a new argument.

## Alternatives considered

**A heartbeat column the worker touches on an interval.** Portable, and it needs no `/proc`.
Rejected as the primary mechanism because it converts a decidable question into a timeout
guess: a worker stalled on a slow fetch is alive but silent, so any threshold either declares
live workers lost or waits long enough that a genuinely lost task sits unreclaimed. The
measured signals give a definite answer, and a definite answer is worth a platform
constraint. A heartbeat remains the right fallback for a future non-Linux port, which is why
that port supersedes this ADR rather than patching around it.

**Pid alone, without start-time.** Rejected on measurement: `pid_max` is 4194304 here and
pids are reused, so this misclassifies a reused pid as a live owner, which is the failure
direction that strands work.

**Start-time without boot id.** Rejected on the arithmetic above: start-time is relative to
boot, so the pair collides across a reboot.

**Using the git lock as the liveness signal.** Rejected on measurement: the probe shows the
lock surviving SIGKILL untouched. It says a task claimed the path, never that one is running.

**A worktree pool, reused across tasks.** Rejected on the measured cost, which is noise
against the work it carries, and on isolation: a reused checkout carries the previous task's
untracked files, which is a cross-task information leak in exactly the component
`SECURITY.md` names ("an agent task reading or writing outside its worktree, reaching the
host filesystem, or affecting another task").

**One worktree per task rather than per attempt.** Rejected because the probe shows a branch
outliving its worktree and refusing re-creation, so a retry after a failed cleanup would
collide with its own previous attempt.

**A file lock (`flock`) on the worktree, held by the worker process.** Attractive, because the
kernel releases it when the holder dies, which makes liveness a direct question. Rejected as
the recorded mechanism because it answers "is someone holding this path" rather than "which
worker instance owned this attempt, and is it the one I am looking at", and the audit record
needs the latter to name the worker (invariant 6). It would be a reasonable addition on top
of the recorded columns, not a replacement, and nothing in M3 needs it yet.

**Container-based isolation now.** Already a ledger line, and unchanged by this ADR: M3 is
read-only investigation, and the worktree bounds where the agent reads. Containers become
necessary when an agent is permitted to run untrusted code.
