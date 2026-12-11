# Contributron — Project Conventions

An event-driven automation layer for Git repositories. An operator declares rules that
observe repository activity and dispatch work on event: a deterministic action, or an AI
agent given a bounded task and an explicit set of permitted capabilities.

The sequenced plan, its milestones and the deliberately deferred scope live in
[`docs/roadmap.md`](docs/roadmap.md), which is a live doc and carries no open items. Open
work is in [`LEDGER.md`](LEDGER.md).

Stack: Rust (Cargo workspace) for all application code. Node is present only to run the
stele document toolchain; it never carries application logic.

General working practices — quality bar, testing standard, commit hygiene, delegation,
correction, language — live in [`docs/quality-bar.md`](docs/quality-bar.md) and apply here
without being restated. It ships with the method and is vendored into this repo, so it is
yours to adapt; an update keeps what you changed (stele:ADR-0024).

This file carries only what is specific to **this** repo. Restating a rule from the bar here
would create a second copy with no sync path, which is the failure stele:ADR-0005 exists to
prevent.

## 1. Document taxonomy — four kinds

Every document is exactly one of four things.

| Kind | Files | Rule |
|---|---|---|
| **Immutable** | `adr/*.md`, `slices/*.md` | Written once. Body prose is never edited. Only status/supersession fields may change. |
| **Generated** | `adr/INDEX.md` | Built by script from frontmatter. Never hand-edited. |
| **Ledger** | `LEDGER.md` | Exactly one per repo. The only hand-maintained tracker. |
| **Live doc** | `README.md`, `CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md`, `docs/*.md` | Describes how something behaves *now*. Updated **in the same change** as the thing it describes, and cited from this file so it is never orphaned (stele:ADR-0010). |

- **ADR** — a decision later work must obey (a mechanism, data format, or boundary).
  Asserts *"on date X we chose Y because Z"*: a historical claim, true forever.
- **Slice** — one feature work-unit. Written before implementation, **frozen at merge**
  and rewritten to past tense: *"this is what shipped."* Freezing converts it from a
  current-state claim (always going stale) into a historical one (never stale).
- **README.md** — live document; update it in the same change that alters any
  user/dev-facing feature or API.

**Single writer, one direction.** An ADR records a deferral *once*, as a fact about that
decision. `LEDGER.md` cites the ADR. **Never reach back into an ADR to close a ledger
item.** Closing an item means deleting its line from the ledger.

Changing our minds means writing a **new** ADR that supersedes the old one, never editing
it. The superseding note must say *why the old reasoning was wrong* — that record is the
most valuable thing this workflow produces, and an in-place edit destroys it.

A committed document's body may **gain** lines — an appended `## Amendment — <date>: …`, or a
correction marker placed at the claim it corrects — and may never lose or rewrite one. The
hook enforces this (stele:ADR-0019); frontmatter is exempt, because status and supersession
fields are how a record announces it was superseded.

This is also how a justified rule-violation gets recorded. `~/.claude/CLAUDE.md` §2 says a
justified violation is written down as a decision rather than taken as a silent exception;
in this repo, that decision is a new or superseding ADR.

## 2. Enforcement — invariants are executable

`node scripts/lint-docs.mjs` runs from a pre-commit hook and in CI. The hook checks the
**commit**, not the working tree, so a fix you forgot to stage cannot green a red commit
(stele:ADR-0018); alongside the linter it verifies that `adr/INDEX.md` matches the corpus and
that immutable bodies have only gained lines (stele:ADR-0019).

A citation is bare (`ADR-NNNN`) only when it means *this* repo, and qualified
(`<repo>:ADR-NNNN`) otherwise (stele:ADR-0009). The linter resolves citations in `LEDGER.md`,
in the corpus, and in the prose that is read as instruction — this file, `README.md`,
`docs/`, `.claude/commands/` — so a citation that rots there fails the build rather than
quietly misrouting the next session (stele:ADR-0020).

A rule enforced by memory is a rule that holds until the first busy afternoon. If a
convention matters, it gets a rule; if it genuinely can't be checked, say so out loud
rather than writing it down and trusting it.

Run `/wrap-up` before finishing a task.

## 3. Verification harness — measure, don't assume

Some changes cannot be asserted in a unit test: rendering, world generation, physics,
timing, anything whose correctness is "does it look and behave right at runtime". The
answer is **not** to skip verification and eyeball it once by hand.

**Any slice whose behaviour a unit test cannot assert ships a verification script.**

`scripts/<slice>-verify.mjs` — drives the real system headlessly, exercises the specific
behaviour the slice claims, and:

- **fails on any console error or page error** — this half is pass/fail and machine-checkable;
- **writes artifacts** (screenshots, dumps, measured numbers) for human review — this half
  needs eyes, and that is fine, as long as the first half still runs unattended;
- **is named in the slice's `## Verification` section**, so the claim and its evidence are
  linked;
- **is wired into `package.json`**, and its error-check half runs in CI.

That last point is the one that gets skipped, so it is **rule-checked** (R11): the linter
fails if any `scripts/*-verify.mjs` is absent from `package.json`. A verify script that is
not wired runs exactly once, on the day it was written, and is dead thereafter — it
documents that the slice worked once, which is not what a regression check is for. Probes
are exempt: a probe answers its question once and the number lands in an ADR.

Every slice carries two required sections, both rule-checked: `## Verification` names the
proof (R12), and `## Definition of Done` states the acceptance criteria as Given/When/Then
scenarios written before the code (R13, stele:ADR-0011). Each scenario names its proof in
`## Verification`; the linter checks the sections exist and that the Definition of Done
holds a full triad — it cannot check that a scenario is *right*, which is what `/wrap-up`
is for.

Probes are the same tool used before the fact: when a design question has a measurable
answer (how many caves per chunk, what the frame cost is), write `scripts/<topic>-probe.mjs`
and put the **measured numbers** in the ADR. Design decisions cite data, not estimates.

## 4. Standing invariants

Repo-specific definition-of-done rules. A slice is not complete until it satisfies every
one that applies. Each cites the ADR that created it; exceptions are listed with the
reason, so nobody "fixes" a deliberate choice.

These live **here, in the repo** — not in assistant memory. A rule that governs the
codebase must be greppable, diffable, reviewable, and survive a change of machine
(stele:ADR-0005).

Each row declares how it is **enforced**, so an aspiration is never mistaken for a
guarantee:

- `verified_by: <script>` — a wired verify script or lint rule checks it;
- `pending (LEDGER)` — enforceable but not yet enforced; a ledger item carries the debt;
- `review-only` — enforceable only by human judgement, so `/wrap-up` is the enforcement.

The declaration is a convention checked at review, not by the linter — the linter does not
read this file (stele:ADR-0004). What it *does* enforce is that every `verified_by` script is
actually wired (R11), so a row cannot claim a check that runs nowhere.

| # | Invariant | Source | Enforced by |
|---|---|---|---|
| 1 | No domain type names a provider concept. Provider payloads are normalized inside the adapter crate and GitHub field names never cross that boundary. | ADR-0001 | `verified_by:` `crates/domain/tests/boundary.rs`, which asserts over the resolved dependency graph |
| 2 | `package.json` carries no application dependency and no build step for `src`. It exists for the stele document toolchain alone. | ADR-0002 | review-only |
| 3 | No `unwrap` or `expect` outside tests and process startup, and no discarded `Result`. Errors propagate or stop the operation; none is swallowed. | ADR-0002 | `verified_by:` workspace `[lints.clippy]` plus CI's `-D warnings` |
| 4 | Provider state is re-fetched from the provider immediately before any sensitive operation. An event payload is never the authority for mergeability, approval or branch protection. | ADR-0003 | review-only |
| 5 | No DSL, parser, intermediate representation or visual editor until three workflows exist as ordinary Rust. | ADR-0004 | review-only |
| 6 | Every recorded operation names all three identities: the user who owns or approved it, the worker that ran it, the agent that executed it. | ADR-0005 | review-only |
| 7 | Persisted rows are owner-scoped even while exactly one owner exists. | ADR-0005, ADR-0010 | `verified_by:` `crates/store/tests/owner_scope.rs` |
| 8 | `docs/roadmap.md` carries no open item, status column or checkbox. Open work is a ledger line. | ADR-0006 | review-only |
| 9 | An event's identity is a digest of observed content only. Attribution is never part of it, and any further provider adapter produces the same identity for the same observed state. | ADR-0008 | `verified_by:` `crates/domain/tests/identity.rs` for the first two clauses; the cross-adapter clause is review-only until a second adapter exists |
| 10 | No secret (token, private key, signing key) is committed to the repository or written to any file inside the working tree. Secrets are supplied by env var or by a path outside the working tree. | ADR-0013 | `verified_by:` `scripts/lint-secrets.mjs`, wired in `package.json` as `npm run lint:secrets` and run by `npm run lint`, the pre-commit hook and CI |
| 11 | A task state transition is one of the five declared legal transitions, and an illegal one returns an error rather than being ignored. A `Failed` task is never re-dispatched automatically; only `Lost` is retriable. | ADR-0023 | `verified_by:` `crates/domain/tests/task_lifecycle.rs`, which drives all twenty-five ordered state pairs against the declared table and asserts the `Failed` dead end on its own |
| 12 | No agent task executes outside a locked worktree created for that attempt at the task's recorded `head_sha`, and a `Running` row always names its owning worker by pid, start-time and boot id. | ADR-0024 | `verified_by:` `crates/worker/tests/worktree.rs` for the per-attempt worktree, its `head_sha` and the lock that refuses `remove --force`, and `crates/worker/tests/liveness.rs` plus `crates/worker/tests/reconcile.rs` for the three-signal record and the four classification cases. The "no agent task executes outside" clause is `pending (LEDGER)` until something executes: slice 0027 ships the claim, not the child process |
| 13 | A task's state changes only through an update naming both the expected state and the expected attempt, and a zero-row result is returned as a refusal rather than ignored. `task_transitions` is append-only and written in the same transaction as the state change. No other code path writes `tasks.state`, including bulk reconciliation. | ADR-0026 | `verified_by:` `crates/store/tests/tasks.rs`, whose two stale-caller tests cover the guard and the rollback, and `scripts/lint-task-state-writer.mjs` (wired as `npm run lint:task-writer`, run by `npm run lint` and the pre-commit hook) for the single-writer clause |
| 14 | Reclaiming a lost attempt clears its worktree before writing its state, clears it idempotently by querying git's reported state rather than parsing git's errors, decides only the tasks of the repository the pass names, and reports every per-task outcome instead of aborting on one. | ADR-0028 | `verified_by:` `crates/worker/tests/worktree.rs` for the idempotent clear and `crates/worker/tests/reconcile.rs` for the scope and the totality; and `crates/worker/tests/reconcile_statement_order.rs` for the statement order, which respawns the test binary as a child and aborts it between the two statements via a narrowly-scoped env-var hook in `reconcile.rs` |
| 15 | An approval's state changes only through an update naming the expected state, and a zero-row result is returned as a refusal rather than ignored. `approval_transitions` is append-only and written in the same transaction as the state change. No other code path writes `approvals.state`. | ADR-0033 | `pending (LEDGER)` until the first slice applies a decision and the `scripts/lint-task-state-writer.mjs` pattern is extended to cover `approvals.state` |

When an ADR's consequences create a rule that all *future* work must follow, add the row
in the same commit as the ADR.
