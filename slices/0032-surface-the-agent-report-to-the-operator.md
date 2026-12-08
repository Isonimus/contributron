---
id: '0032'
title: "surface the agent report to the operator"
type: slice
status: accepted
date: 2026-12-08
supersedes: []
superseded_by: []
---

## Goal

Close the M3 "Agent Execution" milestone's "the report reaches the operator" clause by
giving the operator a read-side CLI that surfaces the `AgentReport` rows slice 0031
persists. Until this ships, a `Reported` task is a database row no one reads: the agent
finishes, the store has every column from `result_text` to `cost_micros_usd`, and the
operator is told nothing. The gap was flagged in docs/roadmap.md's M3 Done clause
("the report reaches the operator with no mutation of the remote") and the smoke test
that proved the capture/record/list path also showed there is no equivalent entry
point for `reports`. Read-only, no remote mutation: a `reports` subcommand that reads
the store under the local operator and prints the report to stdout, and a `reports
--task-id <id>` variant that prints one.

## Definition of Done

- **Given** a store holding a `Reported` task whose `reports` row carries a result,
  session id, four token buckets, cost micros, auth mode, and stop reason
- **When** the operator runs `contributron reports --store <path>`
- **Then** stdout names the task id, attempt, auth mode, stop reason, num turns, duration
  ms, cost micros usd, input/output/cache-read/cache-create token counts, permission
  denials (or `(none)`), and a bounded preview of `result_text`, one block per
  `Reported` task under the local operator ordered by task id ascending

- **Given** the same store, and a known `task_id` whose latest attempt has a report
- **When** the operator runs `contributron reports --store <path> --task-id <id>`
- **Then** stdout names the same fields for only that task, and exits non-zero naming
  the task id when no report row exists for that id under the local operator

- **Given** a store holding a task that is not yet `Reported` (`Queued`, `Running`, or
  `Lost`) and no task with a report
- **When** the operator runs `contributron reports --store <path>`
- **Then** stdout is a single explanatory line (`no reports yet`) and exit code is zero,
  so an operator polling the command does not have to distinguish "nothing yet" from
  "command failed"

- **Given** a store whose `reports` table carries a row written by a different owner
  (invariant 7)
- **When** the operator runs `contributron reports --store <path>` under the local
  operator
- **Then** the other owner's row is not surfaced, matching the owner-scoping
  `latest_report_for_task` already enforces at the store boundary

## Design

**Surface shape.** A new `Command::Reports` subcommand under the CLI, read-only, with
one required `--store <path>` and one optional `--task-id <id>` filter. No new flags
touch the network or the worktree: this slice is a reader over rows already written
by slice 0031. The output shape is plain-text blocks (one per task) rather than JSON:
the M3 clause is "the report reaches the operator", and an operator reading the
terminal wants something they can scan, not a payload they would still have to pipe
through `jq`. A later slice can add `--format json` when a caller needs it; the shape
is isolated behind a `render_report(&AgentReport) -> String` function so adding a
second renderer is additive.

**Store API.** The slice adds **one** method on `EventStore`:
`list_latest_reports(&self) -> Result<Vec<(Task, AgentReport)>, StoreError>` that joins
`tasks` and `reports` on `(owner_user, task_id)` and returns the latest-attempt row per
task where a report exists, ordered by `task_id ASC` to match `list_tasks`. Returning
`(Task, AgentReport)` pairs keeps the renderer honest: the task's own state is visible
alongside the report, which matters when a retry has left a `Lost` attempt with an
earlier report and a newer `Reported` attempt with a later one. The pre-existing
`latest_report_for_task` already handles the single-task path and gets reused by the
`--task-id` branch without modification.

**What existing code was considered.**
- `EventStore::list()` and `render_state()` at [crates/cli/src/lib.rs:20](crates/cli/src/lib.rs#L20)
  are the symmetric reader for observations; the new command mirrors their shape
  (open the store under `LOCAL_USER`, read, print, exit) rather than inventing a new
  entry point. Reused: the opening and error-wrapping idiom at
  [crates/cli/src/main.rs:335-343](crates/cli/src/main.rs#L335-L343). Not reused:
  `render_state` itself, because it renders `PullRequestObservation` and a report is a
  different shape; a narrower `render_report` per `AgentReport` is clearer than widening
  `render_state` to a tagged union.
- `EventStore::latest_report_for_task` at
  [crates/store/src/lib.rs:1110](crates/store/src/lib.rs#L1110) is reused as-is for the
  `--task-id` branch.
- `EventStore::list_tasks` at
  [crates/store/src/lib.rs:871](crates/store/src/lib.rs#L871) is **not** reused for the
  list branch, even though a naive implementation could call `list_tasks` then
  `latest_report_for_task` in a loop. That would be N+1 round-trips through
  `prepare` for a table whose join `reports.task_id = tasks.task_id AND reports.attempt
  = tasks.attempt` is the natural index use. One prepared statement is the shape that
  also survives into a future `--since <timestamp>` filter without a rewrite. The two
  methods stay separate because they answer different questions: `list_tasks` includes
  tasks with no report, which the reporter does not want to list as blank blocks.
- `contributron_domain::report::preview_raw` at
  [crates/domain/src/report.rs:160](crates/domain/src/report.rs#L160) is reused to cap
  the `result_text` preview; it is already UTF-8-boundary safe. The cap used by the
  renderer is a separate `RESULT_TEXT_PREVIEW_BYTES = 2048` constant (previews on
  terminal output tolerate more than previews on a stored row), not the 256-byte
  `PARSE_FAILURE_PREVIEW_BYTES`.

**Owner scoping.** `list_latest_reports` includes `owner_user = ?1` in the join on
both sides, matching invariant 7 and the owner-scope test at
[crates/store/tests/owner_scope.rs](crates/store/tests/owner_scope.rs). Tested by
scenario 4 of the Definition of Done and by a new case in `owner_scope.rs` that writes
a `Reported` task with a report under one owner and reads under another.

**Stable ordering.** `ORDER BY task_id ASC` on the join, same as `list_tasks`. No
timestamp dependency: two `Reported` tasks with the same owner get the same block
order on every run, which matters for the integration test's assertion over stdout
and for any future diff an operator pipes through.

**What the renderer does not do.** No mutation, no network, no worktree access, no
posting to a PR comment. The M3 Done clause explicitly calls out "no mutation of the
remote"; an eventual "post the report as a PR comment" surface is a separate feature
and belongs to M4's approval-request shape, not here.

## Verification

- `crates/store/tests/reports.rs` — new test file. Three cases:
  1. `list_latest_reports_returns_one_row_per_task_with_a_report_in_task_id_order` —
     writes two single-attempt `Reported` tasks under the same owner, asserts the result
     holds both in `task_id ASC` order and that each `(task, report)` pair is correctly
     joined by `session_id`. The multi-attempt "latest wins" claim the join's `MAX(attempt)`
     subquery handles is not reachable through the public state machine (ADR-0023 makes
     `Reported` terminal, so the retry loop that would produce a second report row does
     not exist); the subquery is defence against a future state addition rather than a
     current behaviour, and is covered by the SQL review rather than a test that would
     require bypassing the state machine.
  2. `list_latest_reports_omits_tasks_with_no_report` — writes a `Queued`, a `Running`,
     and a `Reported` task; asserts only the `Reported` one surfaces.
  3. `latest_report_with_task_returns_matched_pair_or_none` — asserts the single-task
     join returns `(Task, AgentReport)` for a reported task and `None` for a
     well-formed id with no report. Added after the 2026-12-08 adversarial review
     flagged that the previous two-query `--task-id` path could disagree with the list
     path on an orphan report.
  4. `list_latest_reports_is_owner_scoped` — writes a `Reported` task with a report
     under owner A, opens the store under owner B, asserts the result is empty.
- `crates/cli/tests/reports.rs` — new integration test, binary under test is the
  `contributron` CLI via `CARGO_BIN_EXE_contributron`. Three cases:
  1. `reports_lists_every_reported_task_with_its_report` — seeds a store with one
     `Reported` task carrying known values across every column; asserts the stdout
     block names each one.
  2. `reports_with_task_id_prints_only_that_task_or_exits_nonzero` — seeds a store
     with two `Reported` tasks; runs with each known `--task-id` and asserts the
     block matches; runs with an unknown `--task-id` and asserts a non-zero exit with
     the id in the message.
  3. `reports_prints_no_reports_yet_when_none_exist` — seeds a store with no
     `Reported` tasks; asserts stdout is `no reports yet\n` and exit is zero.
  4. `reports_preserve_newlines_and_sanitize_untrusted_characters` — seeds a report
     with a multi-line `result_text` carrying a bidi override and a zero-width space
     in a denial name; asserts the preview keeps `\n` with two-space indent on
     continuation lines, and that the bidi / zero-width characters are replaced with
     `\u{fffd}`. Added after the 2026-12-08 adversarial review of slice 0032 flagged
     that the first renderer collapsed newlines and that `char::is_control` alone lets
     bidi-override characters reach the terminal from untrusted agent output.
- `crates/cli/src/lib.rs` tests: four unit tests cover `preview_result_text` and
  `as_one_inert_line` directly — newline preservation, bidi/zero-width neutralization,
  and the byte-budget trim naming the remaining byte count.

All four Definition-of-Done scenarios are covered: scenario 1 by cli test 1 and store
test 1; scenario 2 by cli test 2; scenario 3 by cli test 3 and store test 2; scenario
4 by store test 3 and the existing `crates/store/tests/owner_scope.rs` extension.

No verify script: the behaviour is fully assertable in unit and integration tests, so
the stele R11 exemption for verify scripts does not apply here (stele:ADR-0004).

## As built

<!-- Filled in at merge. -->
