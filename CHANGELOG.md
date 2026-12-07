# Changelog

What each release changed for the people who use it, newest first. It is kept by hand, in the
same commit as the change it describes. The decisions behind each entry are in
[`adr/`](adr/); the open work is in [`LEDGER.md`](LEDGER.md).

## Unreleased

Nothing has been released. The repository currently contains its own governance, the first
milestone of observation, the first four deterministic rules of M2 with their audit record,
and the agent-execution scaffolding of M3 through a bounded child process in a claimed
worktree. No agent runs yet.

- **Anonymous capture client for public-repo read paths** (slice 0030, ADR-0013). The
  GitHub capture client accepts `Option<String>` for its token and builds an anonymous
  `octocrab` when `None`, so `watch` against a public repository runs end-to-end without
  `CONTRIBUTRON_TOKEN` or `--token-path`. The write path still refuses credentialed calls
  on an anonymous watch: a qualifying rule fires loud through `MissingTokenClient` rather
  than silently no-oping.
- **Bounded child execution in a claimed worktree** (slice 0029, ADR-0023, ADR-0024). The
  first code path that spawns a child process: it inherits the attempt's locked worktree
  as its working directory, is bounded by the wall-clock and output caps the task contract
  records, and its exit classifies the task as `Completed` or `Failed` with the three
  identities attached. A child that times out is killed and recorded.
- **Per-attempt worktree isolation and worker liveness** (slice 0027, ADR-0024). A task
  acquires a locked Git worktree at its recorded `head_sha`, released idempotently. A
  `Running` row names its owning worker by pid, start-time and boot id, which the three-way
  check from `/proc` turns into a definite answer on restart: alive, lost or terminated.
  Reclaim is cleanup-first (ADR-0028), so a crash between the two statements leaves state a
  later pass can recover rather than strand.
- **Agent task contract and lifecycle persistence** (slice 0025, ADR-0023). The `Task`
  contract: description, repository locator, allowed capabilities, limits. A five-state
  machine with exactly five legal transitions, persisted in SQLite and guarded by a
  compare-and-swap keyed on the expected state and attempt (ADR-0026). An append-only
  `task_transitions` log is written in the same transaction as the state change, and no
  other code path writes `tasks.state`.
- **Fail loud at the provider adapter boundary** (slice 0022). Two silently-swallowed
  provider shapes now stop the operation with a named error, matching invariant 3. A rule
  that cannot verify the current provider state refuses to act rather than deciding on
  partial evidence.
- **Pagination hardening** (slice 0021). Four provider read paths that silently stopped at
  page one now walk every page before a rule decides. Cursor flow is checked against a
  recorded fixture, so a rule can no longer miss state past page one.
- **Boundary validation for identity newtypes** (slice 0020). `UserId`, `WorkerId` and
  `AgentId` now reject blank and whitespace-only input at the constructor, like the other
  identity newtypes already did. A blank identity cannot reach the domain.
- **Persisted reaction records with full three-identity attribution** (slice 0019). Every
  rule fire now writes one row carrying the owning user, the worker and the agent, the
  pull-request locator and the outcome. Invariant 6 holds for M2's reactive path, and the
  `reactions` table is the join target the deferred `event_id` column will eventually use.
- **Request reviewers when a PR is marked ready for review** (slice 0017, ADR-0012). The
  fourth deterministic rule and the first NOTIFY-type reaction. When a pull request
  transitions from draft to ready-for-review, each configured reviewer is requested in its
  own call so one rejection does not block the rest.
- **Apply a needs-rebase label on conflict** (slice 0016). The third deterministic rule,
  and the first whose action is a label rather than a comment. The label applies on
  transition into `Conflicting` and is removed on the return to `Mergeable`, idempotent
  across restarts.
- **React to merge conflicts cleared** (slice 0015). The second deterministic rule. When a
  pull request transitions from `Conflicting` back to `Mergeable`, the reactor posts one
  marker-carrying comment, idempotent the same way slice 0014's is.
- **React to all review threads resolved** (slice 0014, ADR-0013). M2's first rule and the
  project's first write to the provider. When the durable store records that a pull
  request's unresolved review-thread count has transitioned from non-zero to zero, the
  reactor posts one comment carrying `<!-- contributron-rule:threads-cleared -->`,
  idempotent across restarts by scanning existing comments. Tokens come from
  `--token-path` or `CONTRIBUTRON_TOKEN` only; `--token <literal>` is refused because
  shells log argv.
- **Polling loop, scheduler and reconciliation** (slice 0011, ADR-0012). `contributron
  watch` observes without being asked. One or more pull requests are polled on a per-
  target cadence (`--interval-secs`, default 60) with deterministic jitter and exponential
  backoff on error. Each tick writes to the store if the content changed, reports `fresh`
  or `unchanged` on stdout, and keeps running until SIGINT.
- **Durable event store with deduplication** (slice 0009, ADR-0010). Observations outlive
  the process that produced them. SQLite keyed by the content digest from ADR-0008: two
  writes of the same unchanged state leave one row, a process restart loses nothing, and
  `contributron record` and `contributron list` are the write and read entry points.
- **Observation of pull requests and review threads** (slice 0007). A recorded GitHub
  payload normalizes into a domain observation carrying the pull request's number, title,
  draft state, author and review threads with their resolution state, and
  `contributron render` prints it. A `contributron capture` command records a pull request
  from the live API and refuses to write a fixture its own normalizer cannot read, so a
  change in GitHub's response shape fails there rather than silently diverging from the
  recordings the tests trust. Every observation carries all three identities, and an
  operation with no agent says so rather than omitting the field, as a pull request whose
  author account was deleted is observed rather than rejected. A capture that holds only the
  first page of review threads is refused rather than recorded, since an observation that
  omits open threads cannot be told apart from a complete one. A pull request title cannot
  forge lines in the rendered view or reach the operator's terminal. Read-only throughout:
  nothing is stored, polled or acted on.
- **The decision record.** Six ADRs narrowing a multi-year platform design to a reachable
  MVP: one provider adapter and no abstraction until the second (ADR-0001), Rust for the core
  with Node only for the document toolchain (ADR-0002), polling before webhooks (ADR-0003),
  no rule language until three workflows exist (ADR-0004), single operator with actor
  identity first-class from the start (ADR-0005), and the roadmap as a live doc rather than a
  second tracker (ADR-0006).
- **The plan**, through five milestones, in [`docs/roadmap.md`](docs/roadmap.md).
- **The checks.** A pre-commit hook running the document invariants against the commit rather
  than the working tree, with CI as its backstop. A Cargo workspace whose lint configuration
  denies the escape hatches the quality bar prohibits. CodeQL over Rust, JavaScript and the
  workflows. A dependency audit and licence policy.
