# Contributron

<p align="center">
  <img src="docs/contributron-hero.jpeg" alt="Contributron" width="720">
</p>

<p align="center">
  <strong>Rules that watch your repositories and dispatch AI agents on event, without taking your authority away</strong>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT"></a>
  <a href="https://github.com/Isonimus/contributron/actions/workflows/ci.yml"><img src="https://github.com/Isonimus/contributron/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/Isonimus/contributron/actions/workflows/docs.yml"><img src="https://github.com/Isonimus/contributron/actions/workflows/docs.yml/badge.svg" alt="Doc invariants"></a>
  <a href="https://github.com/Isonimus/contributron/actions/workflows/codeql.yml"><img src="https://github.com/Isonimus/contributron/actions/workflows/codeql.yml/badge.svg" alt="CodeQL"></a>
  <a href="https://github.com/Isonimus/contributron/actions/workflows/supply-chain.yml"><img src="https://github.com/Isonimus/contributron/actions/workflows/supply-chain.yml/badge.svg" alt="Supply chain"></a>
  <img src="https://img.shields.io/badge/rust-1.100-333?logo=rust" alt="Rust 1.100">
  <a href="https://www.npmjs.com/package/@isonimus/stele"><img src="https://img.shields.io/badge/method-Stele-6E44FF" alt="Built with Stele"></a>
  <img src="https://img.shields.io/badge/status-pre--alpha-red" alt="Status: pre-alpha, M1 and M2 in, M3 partly built">
</p>

<p align="center">
  <a href="#status">Status</a> &bull;
  <a href="#the-shape-of-the-plan">The plan</a> &bull;
  <a href="#decisions-worth-knowing-before-reading-the-code">Decisions</a> &bull;
  <a href="#this-repository-governs-itself">Checks</a> &bull;
  <a href="#contributing">Contributing</a> &bull;
  <a href="#built-with-stele">Method</a>
</p>

Event-driven automation for Git repositories. An operator declares rules that observe
repository activity (pull requests, review threads, pipelines, issues) and dispatch work on
event: a deterministic action, or an AI agent given a bounded task and an explicit set of
permitted capabilities.

The operator keeps authority. The system reduces their workload without taking away their
decisions.

## Status

**Pre-alpha. M1 and M2 are in; M3 is partly built; no agent runs yet.** This section names
the current milestone and links the slices that shipped; a narrated status would be a
second tracker by another name (ADR-0006). Each slice is a frozen record of what shipped;
the newest-first list of changes is in [`CHANGELOG.md`](CHANGELOG.md).

- **M1 — Observation.** Complete. Normalize a recorded GitHub payload into a domain
  observation ([slice 0007](slices/0007-pull-request-and-review-thread-observation.md));
  persist it in SQLite keyed by its content identity so a redelivery is a no-op the
  database enforces ([slice 0009](slices/0009-durable-event-store-and-deduplication.md));
  watch one or more pull requests on a per-target cadence with jitter and backoff
  ([slice 0011](slices/0011-polling-loop-scheduler-and-reconciliation.md)).
- **M2 — Deterministic reaction.** Four rules, their audit record and fit-and-finish. The
  first rule posts a comment when unresolved review threads clear
  ([slice 0014](slices/0014-react-to-all-review-threads-resolved.md), adds the marker
  `<!-- contributron-rule:threads-cleared -->`); the second comments when a merge
  conflict clears ([slice 0015](slices/0015-react-to-merge-conflicts-cleared.md)); the
  third labels and unlabels on conflict transitions
  ([slice 0016](slices/0016-apply-needs-rebase-label-on-conflict.md)); the fourth
  requests reviewers when a draft is marked ready
  ([slice 0017](slices/0017-request-reviewers-on-ready.md)). Every fire writes one row
  with the full three-identity tuple
  ([slice 0019](slices/0019-persist-reaction-records.md)). Boundary validation
  ([slice 0020](slices/0020-boundary-validation-hardening.md)), pagination
  ([slice 0021](slices/0021-pagination-hardening.md)) and fail-loud at the adapter
  ([slice 0022](slices/0022-fail-loud-provider-adapter.md)) close the hardening gaps M2
  exposed.
- **M3 — Agent execution.** Scaffolding in; no agent runs yet. The `Task` contract and
  its five-state lifecycle, persisted in SQLite and guarded by a compare-and-swap
  ([slice 0025](slices/0025-agent-task-contract-and-lifecycle-persistence.md),
  ADR-0026); a locked worktree per attempt plus the `/proc`-backed worker-liveness
  record and its startup reconciliation
  ([slice 0027](slices/0027-per-attempt-worktree-isolation-and-worker-liveness.md),
  ADR-0024, ADR-0028); and the first child-process spawn inside that worktree, bounded
  by the limits the task contract records
  ([slice 0029](slices/0029-bounded-child-execution-in-a-claimed-worktree.md)). The
  Claude Code CLI adapter and the report-persistence shape are still open ledger items.

Governance came first, and that ordering was deliberate. The design this project starts from
is a multi-year platform, and the decisions that narrow it to something reachable are more
valuable written down and arguable than implicit in code nobody can question later.

```console
$ contributron render --capture crates/github/tests/fixtures/pull_request_with_threads.json
#1 fix(index): escape backslashes before pipes in table cells
  unresolved threads: 1
```

Recording a pull request from the live API needs a token. Pass `--token-path <file>` or set
`CONTRIBUTRON_TOKEN`; a `github.com` entry in `git credential` is accepted as a fallback
for operator convenience (ADR-0013). `--token <value>` is deliberately not accepted
because shells log argv. The read path (`list`, and `watch` against public repositories once
anonymous capture lands) works without a token; the write path fails loud with a message
naming the missing credential.

```console
$ contributron capture --repo owner/name --pull-request 1 --out capture.json
```

Observations persist in a local SQLite file, keyed by the content digest from ADR-0008.
Two writes of the same unchanged state leave one row; a process restart loses nothing.

```console
$ contributron record --capture capture.json --store ./events.sqlite3
recorded
$ contributron list --store ./events.sqlite3
#1 fix(index): escape backslashes before pipes in table cells
  unresolved threads: 1
```

Watching is the loop: one or more pull requests, polled on a per-target cadence
(`--interval-secs`, default 60) with deterministic jitter and exponential backoff on
error. Each tick writes to the store if the content changed, reports `fresh` or
`unchanged` on stdout, and keeps running until SIGINT (ADR-0012).

```console
$ contributron watch --target owner/name#1 --target owner/name#42 --store ./events.sqlite3
fresh owner/name#1
fresh owner/name#42
unchanged owner/name#1
unchanged owner/name#42
reaction-posted owner/name#1 rule:threads-cleared
```

With `CONTRIBUTRON_TOKEN` set or `--token-path <file>`, watching also runs the deterministic
reactor: a pull request whose unresolved review threads drop from non-zero to zero earns
one comment with the marker above, and only one across restarts (slice 0014).

Agent runs persist a normalized report alongside the task. The `reports` subcommand reads
the store and prints one block per task that has a report, newest-first by task id, with
everything an operator needs to answer "what did the agent say" (slice 0032). It is a
read-only surface: no network, no worktree access, no remote mutation.

```console
$ contributron reports --store ./events.sqlite3
task 0f7a1dcb3f6a7a27e2b8b2cd8f2f8f6d4bb9e3a1b2c3d4e5f6a7b8c9d0e1f2a3
  attempt: 1
  state: reported
  auth_mode: operator_session
  stop_reason: end_turn
  num_turns: 3
  duration_ms: 12345
  cost_micros_usd: 1234567
  usage: input=100 output=200 cache_read=300 cache_create=400
  permission_denials: (none)
  session_id: 283ad6c2-e0d6-4245-96b4-8e6001f31301
  result: an answer the operator reads
```

`contributron reports --store <path> --task-id <id>` prints just that task, and exits
non-zero when the id has no report under the local operator.

| What | Where |
|---|---|
| Why each choice was made | [`adr/`](adr/), indexed in [`adr/INDEX.md`](adr/INDEX.md) |
| The sequenced plan, M0 through M5 | [`docs/roadmap.md`](docs/roadmap.md) |
| Open work, deferrals, known defects | [`LEDGER.md`](LEDGER.md) |
| The standard code is held to | [`docs/quality-bar.md`](docs/quality-bar.md) |
| Repo-specific conventions and invariants | [`CLAUDE.md`](CLAUDE.md) |

GitHub issues and milestones mirror the ledger for navigation. The ledger is authoritative:
where they disagree, the issue is wrong (ADR-0006).

## The shape of the plan

Five founding principles outlive any milestone. The two that constrain the most code:

**The engine is the security boundary, never the agent.** Repository content, comments and
issues are attacker-controlled input. An agent that asks for an unauthorized action
receives a denial, not an opportunity to argue. No agent approves its own work, merges,
touches a protected branch, alters permissions or disables an audit record.

**The provider is the final authority on provider state.** Mergeability, approvals and
branch protection are re-fetched immediately before any sensitive operation. An agent's
claim that something is ready is evidence, not authorization.

Milestones, in order: observation (read-only), deterministic reaction (rules without AI),
agent execution (read-only investigation in an isolated worktree), supervised mutation
(agent-authored changes behind operator approval), then extraction (the rule language,
designed from three workflows that exist rather than from anticipation).

## Decisions worth knowing before reading the code

- One provider adapter, GitHub, and no abstraction until the second one exists (ADR-0001).
- Rust for the core; Node is present only to run the document toolchain (ADR-0002).
- Polling before webhooks, because a workstation behind NAT cannot receive one and
  reconciliation is required regardless (ADR-0003).
- No rule language until three workflows exist as ordinary Rust (ADR-0004).
- Single operator, but the user/worker/agent distinction is first-class from the first
  commit, because that is the part that is expensive to retrofit (ADR-0005).
- Linux only, for now. Worker liveness is read from `/proc` as a pid, a start-time and a
  boot id, which answers "is the owner of this task still alive" definitely where a portable
  heartbeat answers it with a timeout guess. The build fails loudly elsewhere rather than
  degrading to an ambiguous pid comparison, because the ambiguous answer is the one that
  leaves work nobody is doing looking like work in progress (ADR-0024).

## This repository governs itself

Conventions here are executable or they are declared unenforceable out loud. A pre-commit
hook runs the document invariants against the commit rather than the working tree, so a fix
left unstaged cannot green a red commit.

```
npm run lint       # document invariants
npm run index      # regenerate adr/INDEX.md
npm run immutable  # immutable bodies have only gained lines
```

That machinery is [`@isonimus/stele`](https://github.com/Isonimus/stele), vendored rather
than depended on.

## Contributing

[`CONTRIBUTING.md`](CONTRIBUTING.md) has the detail. At this stage the most useful
contribution is an argument against a recorded decision rather than code: the ADRs narrow a
much larger design, and a narrowing that is wrong is cheapest to fix now.

A change that affects what an agent is permitted to do, which credentials reach which
process, or what an operator is asked to approve gets a slower review and should say so in
the pull request. [`SECURITY.md`](SECURITY.md) states what counts as a security issue and why
an agent is never treated as a security boundary.

By participating you agree to the [Code of Conduct](CODE_OF_CONDUCT.md).

## Built with Stele

This repo is developed with **[Stele](https://www.npmjs.com/package/@isonimus/stele)**, a
documentation-as-decisions method. Every durable decision is written as an immutable **ADR**
([`adr/`](adr/)) and every feature as a **slice** before the code, shipped in the same commit
and frozen once merged, so the record of why is never rewritten, only superseded. Open work
lives in a single [`LEDGER.md`](LEDGER.md); [`adr/INDEX.md`](adr/INDEX.md) is generated; and a
pre-commit hook, with CI as its backstop, runs the linter on every commit. The conventions
live in [`CLAUDE.md`](CLAUDE.md). If the layout looks unusual, that is why: the commit history
is meant to read as a trail of decisions.

Stele also supplies the one thing a goal needs before an agent can be set loose on it. A
slice's `## Definition of Done` is written as Given/When/Then before any code, and rule R11
fails the commit if the verification it names is not wired up. That is what stops "done" from
being a judgement the author gets to make about their own work.

## License

MIT.
