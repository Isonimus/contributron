# Ledger

The single mutable file in this repo (stele:ADR-0001). Everything else is
immutable or generated. Open work, deferrals, and known defects all live here — there is
no second tracking file, because two files require manual sync and manual sync does not
happen.

**Closing an item means deleting its line here.** Do not annotate the source ADR; the
ADR's claim ("at the time of this decision we deferred X") stays true forever and needs
no update. Single writer, one direction.

Format: `- [type] description (ADR-NNNN)` — type is `bug` | `feature` | `deferred` |
`audit`. Cite the source ADR where one exists; rule 8 checks that the citation resolves.
A decision that lives in **another** repo is cited `<repo>:ADR-NNNN` — the linter cannot
open that corpus, so it skips qualified references (stele:ADR-0009).

## Open

<!-- One line per open item. Delete the line to close it; the git log is the done-record. -->

- [deferred] Workflow DSL: parser, typed IR, interpreter. Not designed until three real
  workflows exist to generalize from; a language fitted to zero users is a guess.
- [deferred] Visual workflow editor as a projection of the DSL syntax tree, and the workflow
  simulator that replays historical events against a draft without executing actions.
- [deferred] GitLab provider adapter. The provider interface is extracted when this lands,
  not before: it is the test of whether the abstraction was right.
- [deferred] Webhook ingestion, signature validation and a hosted relay. Polling first,
  because a workstation behind NAT cannot receive webhooks and polling is deterministic
  enough to test against recorded fixtures.
- [deferred] Team model: organizations, teams, roles, approval policies, separated
  credentials. Single-operator until an automation actually works.
- [deferred] PostgreSQL and the transactional outbox. Needed when state is shared across
  machines, not before.
- [deferred] Desktop shell (Tauri/Vue). A CLI renders the same state and is assertable on
  stdout.
- [deferred] Distributed worker fleet over WebSockets, and the opt-in team-wide agent pool.
- [deferred] Container-based execution isolation. Git worktrees first; containers when an
  agent is permitted to run untrusted code.
- [deferred] Non-Git event sources: CI pipelines, Sentry, Grafana, filesystem, schedules.
- [audit] Re-run scripts/stack-cycle-probe.mjs on a quiet machine, taking medians over
  repeated runs. The 2026-11-23 attempt is not citable: load average 19.34 produced a 2.6x
  swing on identical work, and the rs+deps stage failed dependency resolution on rustc
  1.86 rather than compiling. The toolchain half is resolved (now rustc 1.100.0); the
  contention half is not. No decision may cite compile-time numbers until this is redone
  (ADR-0002).
- [bug] `scripts/build-index.mjs` escapes `|` but not `\` when rendering an ADR title into
  the `INDEX.md` table, so a title holding a backslash immediately before a pipe emits a
  live cell separator and breaks the table. Reproduced 2026-11-23: `cell('a\|b')` returns
  `a\\|b`, where the pair renders as one literal backslash and the pipe goes unescaped;
  1 of 5 test cases. Escaping backslashes before pipes fixes it. Upstream in
  `@isonimus/stele`, surfaced here by CodeQL `js/incomplete-sanitization` on the first run.
  Patching the vendored copy would diverge from the toolkit, so the fix belongs upstream:
  stele PR #1, open 2026-11-23. Close this line by re-vendoring once it is released.
- [bug] `scripts/check-immutable.mjs` fails obscurely on a bad argument instead of printing
  usage: a non-revision reaches git and the script dies with `fatal: Not a valid object name
  <arg>` plus an unhandled exception. Surfaced here on 2026-11-25 at `cad98e5` by the
  installed `package.json`, which wired `npm run immutable` as
  `node scripts/check-immutable.mjs .` and so could not run at all. The pre-commit hook calls
  the script directly and was unaffected, which is why this went unnoticed: the check worked,
  the manual entry point did not. The script's own no-argument defaults (`HEAD` against
  `git write-tree`) are the correct manual invocation, so the local wiring was fixed by
  dropping the bogus argument, verified both ways: a clean corpus exits 0, and a staged
  rewrite of an immutable body exits 1 naming the deleted line. Both halves remain upstream in
  `@isonimus/stele` like the `build-index` escaping bug, since the installed `package.json`
  template still carries the bogus argument and the script should print usage rather than
  letting git fail. Close this line by re-vendoring once released (stele:ADR-0019).
- [audit] Confirm stele rule R11 (every scripts/*-verify.mjs wired into package.json)
  behaves correctly once package.json exists; the install predates it.
- [deferred] Bump workspace `sha2` from 0.10 to 0.11. Blocked on octocrab: 0.54.9 still
  depends on `sha2 = "0.10"` through its hash stack, so moving the workspace pin would
  duplicate the whole hash stack and trip `cargo deny check bans` (the exact failure the
  Cargo.toml comment at [`workspace.dependencies`] documents, "six duplicated crates").
  Close this line by re-opening Dependabot's bump once octocrab publishes a release whose
  `cargo tree -i sha2` reports a single 0.11. PR #17 was closed 2026-12-07 with this
  reason.

- [feature] Sign agent-authored commits with an SSH signing key distinct from the
  operator's (`gpg.format = ssh`), so that "which identity produced this commit" is
  verifiable by the provider rather than asserted by our own audit record. Cheap, and it
  converts part of invariant 6 from review-only into something a third party can check
  (ADR-0005).
- [feature] Second SIGINT and in-flight fetch cancellation for `contributron watch`. The
  shutdown task awaits `tokio::signal::ctrl_c()` once and exits, so a second Ctrl-C is a
  no-op; and the per-target task does not cancel its in-flight fetch, so a stalled HTTP
  call (octocrab default timeouts bound this, but the window exists) leaves the process
  waiting until the fetch times out. Found by the 2026-11-24 adversarial review of slice
  0011; the slice shipped with the cleaner first-SIGINT-drains contract and routes the
  second-signal escalation here. Fix: replace the one-shot `ctrl_c` await with a loop
  (first signal flips cancel; second signal `std::process::exit(130)`) and wire a per-
  fetch timeout at the `Fetch` boundary (ADR-0012).
- [feature] Harden the `threads-cleared` rule's marker scan against two cases the slice
  0014 shipping semantics accept as-is: a thread reopened and re-cleared is not announced
  a second time, because the first marker comment is permanent (the rule is "at most once
  per PR, ever"), and any commenter who pastes the marker string suppresses the bot,
  because the scan does not filter by author. Fix: filter the scan to the authenticated
  user's own comments, and either accept "at most once per PR, ever" as the rule's
  definition or track a per-transition marker (slice 0014 Design notes marker-only
  idempotency; this is the extension that follows). Found by the 2026-11-24 adversarial
  review (ADR-0001).
- [bug] `chrono` 0.4 is unmaintained (RUSTSEC-2026-0543). Transitive through the dependency
  graph; `cargo audit` surfaces it on every run. No functional impact yet, but the advisory
  will remain noisy until the dependency is replaced or pinned to a maintained fork. Track
  the upstream status and either migrate to `jiff` (the sibling-crate replacement the
  advisory points at) or wait for the ecosystem to migrate transitively. Imported from the
  GitHub-issue tracker on 2026-11-25 under ADR-0018 (ADR-0018).
- [bug] A reclaimed attempt whose worktree could not be cleared is never revisited. The pass
  reports the `CleanupFailure` and the row is correctly `Lost`, but reconciliation reads only
  `Running` rows, so the locked worktree and its branch stay until an operator resolves them.
  ADR-0024 consequence 4 wants an abandoned claim to be loud rather than retried, so this is
  partly by design; what is missing is the loud part, since nothing yet surfaces the report to
  an operator and nothing sweeps the worktree root for claims whose task is terminal. Close
  this either with that sweep or with the operator-facing report, when a command runs the pass
  (ADR-0028).
- [feature] Enforce the execution half of standing invariant 12: that no agent task runs
  outside its claimed worktree. Slice 0027 shipped the claim itself and the liveness
  classification, both now `verified_by:` tests, but nothing executes yet, so "executes
  outside" has nothing to assert against. The check lands with the slice that spawns the
  child, and the shape is that the spawn's working directory is the claimed path and the
  child inherits no path outside it (ADR-0024).
- [deferred] A task row does not name the observation it was dispatched from. `task_id` is
  `sha256({event_id}:{agent_id})`, which proves the link in one direction but is not
  reversible, so "which observed event produced this task" cannot be answered from the row.
  ADR-0023 fixed the column set and an `event_id` column is not in it, so this is a deliberate
  gap rather than an omission; it closes either with that column (additive, a schema bump) or
  with a join through the `reactions` table once a rule dispatches tasks. Not urgent while
  exactly one rule can dispatch one agent (ADR-0023).
- [feature] An operator-triggered edge from `Failed` back to `Queued`. ADR-0023 gives
  `Failed` no outgoing transition on purpose, so a permanently failing task cannot inherit
  `advance_or_park`'s retry-forever behaviour. That leaves the operator with no way to
  re-run a task they have since fixed the cause of. An explicit CLI action is the shape;
  an automatic edge would need to supersede ADR-0023 (ADR-0023).
- [deferred] Portable worker liveness for non-Linux platforms. ADR-0024 reads
  `/proc/<pid>/stat` and `/proc/sys/kernel/random/boot_id`, so the build fails loudly
  elsewhere rather than degrading to an ambiguous pid comparison. The fallback shape is a
  heartbeat column, which trades a decidable answer for a timeout guess; a port supersedes
  ADR-0024 rather than patching around it (ADR-0024).
- [audit] Verify `claude --bare`'s hermetic contract against a real CLI release:
  `ApiKey` mode sets `HOME=<worktree>/.home-scratch` by design (the scratch sweeps with
  the worktree, slice 0031), and the adapter trusts `--bare` not to write anything
  derived from `ANTHROPIC_API_KEY` under `$HOME`. If a future CLI release writes
  credentials, a refresh token, or an OAuth cache under `$HOME` even with `--bare`, a
  secret lands inside the worktree the child is reading, breaching invariant 10. The
  2026-12-07 adversarial review of slice 0031 flagged this as unverifiable blind.
  Close by probing a real `claude --bare` run post-dispatch (`find
  <worktree>/.home-scratch -type f`) and asserting the result matches the vendor's
  stated behaviour, or by hardening the adapter to move `home_scratch` outside the
  worktree and sweep it explicitly (ADR-0013).
- [deferred] Real-CLI smoke script for the Claude Code adapter
  (`scripts/claude-adapter-smoke.mjs`, wired as `smoke:claude-adapter`, gated on
  `ANTHROPIC_API_KEY`). Named in slice 0031 but not shipped: the integration tests
  cover every DoD scenario against a fake CLI, and a network-dependent smoke test is
  not a stele verify script. Close by adding the one-line package.json entry and the
  script once an operator wants a repeat way to confirm the real CLI still speaks the
  envelope shape the adapter parses.
- [feature] Decide an approval request: the operator-driven `Pending -> Approved | Rejected
  | Cancelled` write path via a guarded compare-and-swap and append to `approval_transitions`
  in the same transaction. Slice 0034 ships the lifecycle in the domain and `Pending` at the
  store, with the terminal states declared and unreachable; ADR-0033 fixed the mechanism
  (the same shape as ADR-0026 for tasks) so this slice is write-only wiring. Close by
  landing the slice together with the `scripts/lint-task-state-writer.mjs` extension that
  verifies standing invariant 15 (ADR-0033).
- [feature] Cancellation sweep on task termination. When a task moves to `Failed` or `Lost`,
  any `Pending` approval it produced is cancelled with `cause: TaskTerminated`. ADR-0033
  Consequence 4 defers the mechanism; the state exists so the sweep is not a schema change
  (ADR-0033).
- [feature] Expiry sweep for pending approvals that exceed a configurable TTL. ADR-0033
  Consequence 5 defers the mechanism (fixed TTL vs. operator-set deadline vs. event-driven
  invalidation is itself a measurable question); the `Expired` state exists so the sweep is
  not a schema change (ADR-0033).
- [feature] Concrete `Proposal` payload shape (what an agent-prepared change *is*: a
  reference to a prepared commit on a task branch, a diff, a per-file patch set, or some
  combination). Slice 0034 ships `Proposal` as an opaque byte representation whose hash
  feeds the approval identity derivation, so the lifecycle could be reviewed on its own
  terms (ADR-0033 Alternatives). Close by the first slice that writes an approval from a
  real worker, which is the slice that decides the payload (ADR-0033).
- [feature] Circuit-breaker on non-transient reactor errors. `advance_or_park` was built
  for transient failures (503, rate-limit, network), so a tick that parks on a permanent
  422 or 403 re-runs the failing call every interval forever. Classify client errors and
  escalate the locator (e.g. a `Failed` ledger entry on the persisted reaction row, slice
  TBD) or back off exponentially instead of the fixed per-target interval. Found by the
  2026-11-25 adversarial review of slice 0017 (finding 1) (ADR-0012).

## Resolved

Entries move out of "Open" by deletion. A narrative of what merely *happened* belongs in
the git log; what belongs on an open item is evidence it cannot be re-derived later — a
measured result, a reproduction, a count the eventual decision turns on. Keep that with
the item while it is open, and move it into the ADR that closes it. What this file is not
is a record of completed work.
