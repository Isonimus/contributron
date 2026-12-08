---
id: '0031'
title: "Claude Code CLI adapter and normalized agent report"
type: slice
status: accepted
date: 2026-12-07
supersedes: []
superseded_by: []
---

## Goal

Dispatch a real agent instead of a trivial test program. The slice adds a Claude Code CLI
adapter in a new crate, teaches `dispatch` to carry a controlled environment and a stdin
prompt so an authenticated child is possible without reopening the "no inherited path"
invariant, parses the CLI's JSON envelope into a provider-neutral report shape, and
persists that report alongside the task so an operator can read what the agent said and
how much it cost from the store. This is the first real M3 use of slice 0029's child-
execution path, and it is the test of whether the shape that slice picked for `dispatch`
survives contact with a second caller.

The adapter supports both the API-key auth path (for operators who have an
`ANTHROPIC_API_KEY`) and the operator-session auth path (for paid-plan operators whose
credentials live in `~/.claude/` and the OS keychain). The CLI's `--bare` flag is
explicit that it reads neither OAuth nor the keychain, so the two auth modes are two
distinct invocations rather than one with a swapped env variable: ApiKey keeps `--bare`
and a scratch `HOME`, while OperatorSession drops `--bare` and points `HOME` at the
operator's real home. Both share the same hardening flags; the difference is which
credential store the CLI is permitted to read.

One open ledger item folds in. The `[deferred]` item "where an agent's report is
persisted, and in what normalized shape" closes here: the shape is the `AgentReport`
struct defined in `contributron-domain`, and the persistence is a new owner-scoped
`reports` table keyed by `(task_id, attempt)` at `user_version = 5`. No other ledger item
is touched; the deferral for a write capability and for a second adapter stays open by
design, because this slice ships read-only and one adapter.

What this slice deliberately does not do is add a write capability or let the agent
produce side effects beyond its stdout. The CLI is invoked with `--permission-mode plan`
and an explicit `--disallowed-tools` list so a future plan-mode relaxation cannot silently
open writes, and the only capability the task is asked for remains `ReadWorktree`. The
operator-triggered `Failed` -> `Queued` edge, the `event_id` back-link on the task row and
the circuit-breaker on non-transient reactor errors all stay open: each is its own slice.

## Definition of Done

- **Scenario 1: a successful invocation produces a report the operator can read**
- **Given** a queued task granting `ReadWorktree`, a repository whose head commit the
  task's `head_sha` names, and an `ANTHROPIC_API_KEY` supplied through a token-path file
- **When** the task is dispatched with the Claude Code adapter
- **Then** the row is `Reported`, a row is written into `reports` keyed by this task's
  `(task_id, attempt)` carrying the agent's text answer, its session id, its turn count,
  its duration, its usage counts, its cost in micros USD and its empty permission-denials
  list, and the CLI invocation printed no permission denial because none was attempted

- **Scenario 2: the report row is owner-scoped like every other row**
- **Given** two owners whose stores sit in the same binary via two `EventStore` handles,
  one with a `Reported` task and one with none
- **When** the second owner reads reports for the first owner's `task_id`
- **Then** no row is returned, because invariant 7 applies to the `reports` table the same
  way it applies to `tasks` and `reactions`

- **Scenario 3: a parse failure of the envelope is `Failed` naming the parse step**
- **Given** a program that pretends to be the Claude CLI and exits zero with stdout that
  does not parse as the envelope this adapter expects
- **When** the task is dispatched through the adapter
- **Then** the row is `Failed { reason: ReportParseFailed { .. } }`, no `reports` row is
  written, the raw stdout is still returned to the caller so the operator can see what
  arrived, and the parse error names the field that was missing or the first bytes that
  did not parse, so the failure is debuggable without re-running

- **Scenario 4: a non-zero exit before the envelope is `Failed` carrying the code**
- **Given** a fake Claude CLI that exits with status 2 before writing any stdout
- **When** the task is dispatched through the adapter
- **Then** the row is `Failed { reason: ExitCode { code: 2 } }` as slice 0029 defined it,
  no `reports` row is written, and the non-zero exit path is observably the same whether
  the adapter or a raw program is dispatched: a second caller on `dispatch` has not forked
  the terminal-state semantics

- **Scenario 5: wall-clock and output limits still bind when the agent is Claude**
- **Given** a Claude invocation whose limits are a one-second wall-clock and a small
  output cap, and a fake CLI that outruns both
- **When** the task is dispatched
- **Then** the dispatch returns `Failed { reason: LimitBreached { .. } }`, no `reports`
  row is written, and the breach's precedence matches scenario 9 of slice 0029 (output
  over wall-clock), because the adapter does not override the policy the engine applies

- **Scenario 6: a controlled env reaches the child, and nothing else does**
- **Given** a parent process holding an env variable `CONTRIBUTRON_LEAK_TEST` whose value
  names a path outside the worktree, and an adapter configured in `ApiKey` mode to pass
  only `ANTHROPIC_API_KEY`, `HOME` and `PATH`
- **When** the task is dispatched
- **Then** the child's environment holds exactly those three names and no fourth, and in
  particular `CONTRIBUTRON_LEAK_TEST` is not present: the controlled env is an allow-list,
  not an inheritance, which keeps scenario 2 of slice 0029 intact for the raw-program path

- **Scenario 7: the prompt is delivered on stdin, not on argv**
- **Given** a task whose description is longer than this platform's `ARG_MAX`
- **When** the task is dispatched through the adapter
- **Then** the dispatch does not fail with `E2BIG`, and a fake CLI that echoes its stdin
  to its stdout reports a byte-for-byte match with the description, because the prompt
  travels through the stdin pipe and the argv holds only the CLI's own flags

- **Scenario 8: the adapter refuses a secret path that lives inside the worktree**
- **Given** an adapter configured in `ApiKey` mode with a token-path file whose canonical
  path lies under the worktree root, or in `OperatorSession` mode with an operator-home
  directory whose canonical path lies under the worktree root
- **When** a task is dispatched
- **Then** the dispatch is refused naming the offending path, no claim is made, and no
  child is spawned, so the credential cannot be observed by a child that itself runs in
  the worktree. This is the slice's enforcement of invariant 10 at this call site, applied
  symmetrically to both auth modes

- **Scenario 9: a permission denial the CLI reported reaches the report row**
- **Given** a fake CLI that emits an envelope whose `permission_denials` holds one entry
  naming a tool the task did not grant
- **When** the task is dispatched
- **Then** the row is `Reported`, the `reports` row's `permission_denials` field holds the
  one entry verbatim, and the reason is readable without parsing the raw envelope again,
  because an audit trail that only lives in a JSON blob is not an audit trail

- **Scenario 10: a paid-plan operator-session dispatch reaches its credentials**
- **Given** an adapter configured in `OperatorSession` mode with an operator-home
  directory holding a credentials file the fake CLI inspects, and a queued task granting
  `ReadWorktree`
- **When** the task is dispatched
- **Then** the child is invoked without `--bare`, its `HOME` resolves to the operator-home
  directory, the fake CLI reports it found the credentials file, the row is `Reported`,
  and the `reports` row carries `auth_mode: OperatorSession` so a later aggregator does
  not sum notional costs from this mode with billed costs from `ApiKey` mode

- **Scenario 11: the inline settings re-assert hardening the operator's own settings cannot override**
- **Given** an adapter in `OperatorSession` mode and an operator-home directory whose
  `~/.claude/settings.json` declares a hook that would run before the model reply
- **When** the task is dispatched and a fake CLI that prints its effective settings is
  invoked
- **Then** the effective settings carry the slice's inline hardening (hooks disabled,
  MCP servers disabled, auto-updater disabled) and not the operator's own override, so a
  later operator-side settings edit cannot relax what this dispatch allows the agent to
  do

## Design

### What already exists, and what is reused

`crates/worker/src/execute.rs` spawns a bounded child, drains its pipes on threads, kills
by process group on deadline or cap, and writes the terminal state. Reused unchanged on
its terminal semantics: this slice adds no new success path and no new failure path for a
limit breach or a non-zero exit, so scenarios 5 and the shape of scenario 4 ride entirely
on the existing code.

What the existing `dispatch` cannot yet do is feed the child a stdin payload and control
the child's environment with an allow-list. Both gaps are opened here, keeping slice
0029's scenarios intact: the raw-program callers continue to pass an empty env and no
stdin, and the two new parameters default to those. Scenario 6 is the regression line that
the default has not drifted; the slice 0029 integration tests remain the regression line
for the empty-env path specifically.

`contributron_domain::task` carries everything the dispatch needs. This slice adds two
things in `crates/domain`: a new `FailureReason::ReportParseFailed { message, raw_preview }`
variant, and an `AgentReport` struct in a new `report` module. The reason variant is a
backward-compatible extension of the `FailureReason` enum, the same shape slice 0029 used
to add `SpawnFailed`, and the store's JSON encoding handles the new variant with no schema
change. The report struct is not stored in the `tasks` row (ADR-0023 explicitly deferred
that); it lives in its own table.

`contributron_store::EventStore` grows two methods: `write_report(&AgentReport) ->
ReportWriteOutcome` and `latest_report_for_task(task_id) -> Option<AgentReport>`. Both are
owner-scoped like every other store call (invariant 7), and the migration from
`user_version = 4` to `5` is additive, following the shape ADR-0023 and slice 0019 use:
the new DDL plus the version bump in one `execute_batch`, so a crash cannot leave a table
ahead of its advertised version. `transition_task` stays the only writer of
`tasks.state`, which keeps `scripts/lint-task-state-writer.mjs` passing without an
exemption: the report write is a second table, not a second writer.

What is deliberately not reused is a direct dependency on `octocrab` or anything in
`crates/github`: the adapter crate talks to a subprocess, not to any HTTP client. The
adapter also deliberately does not depend on `crates/worker`; it is a report builder, not
a process runner, and the dependency arrow points the other way (worker consumes the
adapter to turn a `Task` into `(program, args, stdin, env)`).

### The invocation shape

The CLI is invoked as:

```
<claude-path> -p --output-format json --input-format text
              --permission-mode plan
              --disallowed-tools Bash,Edit,Write,NotebookEdit,WebFetch
              [--bare]                       # ApiKey mode only
              [--settings <inline-json>]     # OperatorSession mode only
```

The task description is written to the child's stdin. The flags common to both modes are
there for a stated reason:

- `-p`: non-interactive, prints and exits. The only mode compatible with `--output-format
  json`.
- `--output-format json`: produces the single envelope the adapter parses. The
  `stream-json` format would let us surface intermediate events but would multiply the
  parsing surface for no gain at this slice's size; a later slice picks it up if we need
  live progress.
- `--input-format text`: the prompt on stdin is plain text, not stream-json. We write once
  and close.
- `--permission-mode plan`: the engine refuses write-side effects at the SDK level.
- `--disallowed-tools Bash,Edit,Write,NotebookEdit,WebFetch`: belt and suspenders. Plan
  mode already refuses writes, but a future relaxation of plan mode must not silently
  grant them. Read, Grep and Glob are deliberately not disallowed because they are the
  `ReadWorktree` capability in observable form.

The two mode-specific flags are the only difference between the invocations:

- **`ApiKey` mode** adds `--bare`. The CLI then skips hooks, LSP, plugin sync,
  attribution, auto-memory, background prefetches, keychain reads and CLAUDE.md auto-
  discovery, and reads auth strictly from `ANTHROPIC_API_KEY`. This is the maximally
  isolated shape: the operator's personal configuration cannot leak into the task.
- **`OperatorSession` mode** drops `--bare` (the CLI's own words: with `--bare`, "OAuth
  and keychain are never read", which makes the mode impossible) and instead passes
  `--settings <inline-json>` whose contents re-assert the hardening `--bare` would have
  given for free: hooks disabled, MCP servers disabled, auto-updater disabled, auto-
  memory disabled. The operator's `~/.claude/settings.json` cannot override an inline
  `--settings` passed on the argv, which is scenario 11's assertion. CLAUDE.md auto-
  discovery stays on in this mode: the repo's own `CLAUDE.md` is loaded when the
  worktree is the cwd, which is what a paid-plan operator who has written a
  repo-specific CLAUDE.md would expect.

The program path the caller passes must be absolute, which `dispatch` already enforces
(slice 0029 scenario 4); the adapter adds no PATH lookup of its own.

### The controlled environment

An allow-list, not an inheritance. The adapter configures three names in both modes; what
differs is only what `HOME` resolves to and whether `ANTHROPIC_API_KEY` is set:

- **`ApiKey` mode** passes `{ ANTHROPIC_API_KEY, HOME, PATH }`:
  - `ANTHROPIC_API_KEY`: read from the token-path file at configure time, not at dispatch
    time, and held in process memory until the dispatch is over. Reading at configure
    time keeps the file-IO out of the hot path and lets the file live on a slower disk if
    an operator wants it there.
  - `HOME`: a per-dispatch scratch directory under the worktree root. The CLI reads from
    `$HOME` even in `--bare` for things like its own cache dir; defaulting it empty makes
    some subcommand paths fail with a confusing message. The scratch directory is swept
    by the same mechanism that sweeps the worktree, so a crash leaves nothing behind.
  - `PATH`: the directory the `claude` binary sits in, so a future tool that shells out
    is predictable.
- **`OperatorSession` mode** passes `{ HOME, PATH }`:
  - `HOME`: the operator-home directory the adapter was configured with, which is
    typically the operator's real `$HOME`. This is the directory the CLI reads OAuth
    credentials from. A scratch `HOME` would make OAuth inaccessible, which is the whole
    point of this mode.
  - `PATH`: as above.
  - `ANTHROPIC_API_KEY` is deliberately absent: setting it alongside an operator-home
    with OAuth credentials would make the CLI's auth-selection non-deterministic across
    versions, and the point of this mode is that OAuth is the one source.

No other variable passes through in either mode. Scenario 6 is the test that this is an
allow-list, not a selective block list: a test variable set on the parent is observably
absent from the child.

Invariant 10 is enforced symmetrically at configure time against the worktree root:

- `ApiKey` mode refuses a token-path file whose canonical path lies under the root
  (`TokenInWorktree`).
- `OperatorSession` mode refuses an operator-home directory whose canonical path lies
  under the root (`OperatorHomeInWorktree`).

A secret must not live inside the working tree the agent is about to read, and the
reasoning is the same in both cases: scenario 8.

The cost semantics differ between modes and the slice names the difference rather than
hiding it. On `ApiKey` the CLI's `total_cost_usd` is what the operator is billed. On
`OperatorSession` the CLI still reports a number (what the API would have cost at list
price), but the operator pays a flat plan fee and session-quota limits rather than per-
call. The `reports` row therefore carries `auth_mode: AuthMode` alongside
`cost_micros_usd`, so a later aggregator can sum like with like. The column is named
`cost_micros_usd` in both modes rather than `notional_cost_micros_usd` on one of them:
same number from the CLI, same column, with the mode tag telling an operator how to
interpret it.

The trade-off worth naming in the ADR, not only here: `OperatorSession` mode runs the
agent under the operator's billing and session context. That is the point for paid-plan
users, and the cost of it is that a compromised agent spends the operator's session
quota. The hardening the slice applies (plan mode, disallowed-tools, inline settings that
re-assert the lockdown) bounds what the agent can do, not what account it bills against.

### The envelope and the normalized report

Measured 2026-12-07 against `claude-opus-4-7 -p --output-format json --permission-mode
plan` with the probe `reply with exactly the single word: ok`. The envelope's fields are:

- `result`: the agent's final text (the answer).
- `session_id`: a UUID identifying the session.
- `uuid`: a per-result UUID distinct from the session.
- `num_turns`: the number of turns the agent took.
- `duration_ms` and `duration_api_ms`: timing, in whole milliseconds.
- `total_cost_usd`: a floating-point dollar cost (0.41877 for the trivial probe,
  dominated by cache creation).
- `usage.input_tokens`, `usage.output_tokens`, `usage.cache_creation_input_tokens`,
  `usage.cache_read_input_tokens`.
- `permission_denials`: an array of entries, each naming a tool that was refused.
- `stop_reason`: `end_turn`, `max_tokens`, etc.
- `is_error` and `subtype` (`success` on success).

The normalized `AgentReport` in `contributron_domain::report` holds the subset that is
provider-neutral and useful to an operator:

```
pub struct AgentReport {
    pub task_id: TaskId,
    pub attempt: Attempt,
    pub auth_mode: AuthMode,      // ApiKey (billed) or OperatorSession (notional)
    pub result_text: String,
    pub session_id: String,       // vendor-opaque, kept as a string
    pub num_turns: u32,
    pub duration_ms: u64,
    pub cost_micros_usd: u64,     // 1e-6 USD, integer for portability
    pub usage: TokenUsage,        // input, output, cache_read, cache_creation
    pub permission_denials: Vec<String>,
    pub stop_reason: String,
    pub raw_envelope: String,     // the full JSON, kept for debugging
}
```

Cost is stored as `u64` micros USD, not as `f64` dollars. A floating-point column in a
row that an operator may later sum or cap trades a measurable answer for a drifting one;
micros round once at ingest and never again. `0.41877000000000003` becomes `418770` and
stays that way.

`raw_envelope` is kept because a report that only holds the fields we thought to extract
is one that dates the day we wrote this module: a later adapter version may surface a
field this struct does not yet have, and a raw copy is the cheapest way to not lose it.
The column is text, not JSON; the store does not try to validate shape beyond "non-empty".

`permission_denials` is a flat `Vec<String>`. The CLI's own schema is richer, but the
operator's question at this slice is "did the agent try something it was not granted", and
a yes/no with a list of names answers it. A later slice that acts on denials (for example,
escalating a persistent denial into a `Failed` task) can parse the richer shape out of
`raw_envelope`.

`TokenUsage` is a plain struct, not an enum: all four fields are always present in the
envelope the CLI produces, including zeros, and a default of zero is correct for a
provider that genuinely does not report a field. This is not speculative generality: the
counts matter for cost accounting and surface the cache effect that dominated the probe.

### The two new `dispatch` parameters

`dispatch` grows `env: &EnvMap` and `stdin: Option<&[u8]>`. Both default to the previous
behaviour (empty env, no stdin) to keep slice 0029's scenarios 1, 2, 5, 6, 7, 8, 9 intact
without a change to any existing test. The new parameters are consumed in two places:

- `Command::env_clear()` is called unconditionally, then `env_clear` is followed by a loop
  that sets exactly the names in `env`. An empty `EnvMap` collapses this to the slice 0029
  behaviour by construction; a populated one is the only thing that differs.
- If `stdin` is `Some(bytes)`, the child's stdin is a pipe written once from the parent
  before the readers are joined. The write happens on a third thread with its own
  deadline, so a child that refuses to read its stdin cannot stall the dispatch past the
  wall-clock limit. The write thread is joined like the two readers; a panic there surfaces
  as `ReadFailed`, by the same rule slice 0029's finding 5 established.

### The `reports` table

```
CREATE TABLE reports (
  owner_user TEXT    NOT NULL,
  task_id    TEXT    NOT NULL,
  attempt    INTEGER NOT NULL,
  result_text        TEXT    NOT NULL,
  session_id         TEXT    NOT NULL,
  num_turns          INTEGER NOT NULL,
  duration_ms        INTEGER NOT NULL,
  cost_micros_usd    INTEGER NOT NULL,
  usage_input        INTEGER NOT NULL,
  usage_output       INTEGER NOT NULL,
  usage_cache_read   INTEGER NOT NULL,
  usage_cache_create INTEGER NOT NULL,
  permission_denials TEXT    NOT NULL,  -- JSON array of strings
  stop_reason        TEXT    NOT NULL,
  auth_mode          TEXT    NOT NULL,  -- 'api_key' | 'operator_session'
  raw_envelope       TEXT    NOT NULL,
  created_at         TEXT    NOT NULL,
  PRIMARY KEY (owner_user, task_id, attempt)
);
```

`attempt` is part of the primary key because a `Lost` attempt followed by a retry is two
dispatches and the earlier run may have produced a report before the worker went away.
Keeping both rows means a later look at "what did the first attempt say" is answerable
from the store rather than from a log that may not exist.

The write happens on the success path only: the adapter parses the envelope first, then
`dispatch` writes the report, then `transition_task` writes `Reported`. All three are the
same owner, so `EventStore::write_report` and `transition_task` can share a transaction.
They do: the slice adds a `write_report_and_transition` on `EventStore` that opens one
`BEGIN IMMEDIATE`, writes both, and commits. A crash between them would otherwise leave a
`Running` task with a report, which is not a legal state to recover from.

On the failure paths (parse failure, non-zero exit, limit breach), the row goes `Failed`
through the existing `transition_task` call and no report row is written. The raw stdout
still travels back to the caller inside `Dispatched::stdout` so the operator has the bytes
the adapter could not parse; scenario 3 is that assertion.

### The adapter crate

A new crate `crates/agent-claude`, depending on `contributron-domain` and `contributron-
worker` only on its types, not its process machinery. The public surface is small:

```
pub enum AuthMode { ApiKey, OperatorSession }

pub enum ClaudeAuth {
    ApiKey { token: AnthropicKey, home_scratch: PathBuf },
    OperatorSession { operator_home: PathBuf },
}

pub struct ClaudeAdapter { claude_path: PathBuf, auth: ClaudeAuth }
impl ClaudeAdapter {
    pub fn configure(cfg: ClaudeConfig) -> Result<Self, ConfigureError>;
    pub fn invocation(&self, task: &Task) -> Invocation;  // (program, args, env, stdin)
    pub fn parse_envelope(&self, stdout: &[u8], task: &Task) -> Result<AgentReport, ParseError>;
    pub fn auth_mode(&self) -> AuthMode;  // for the report row
}
```

The adapter is a value type: once configured, it holds the credentials and the resolved
paths. The caller (currently `contributron-cli`) builds the adapter once and uses it per
task. That keeps the file IO off the hot path, which is what `configure` does and
`invocation` does not. `AnthropicKey` is a wrapper that `Debug`-prints `"<redacted>"` and
does not `Display`, so a stray log line cannot leak it. `OperatorSession` holds no
secret itself: the credential lives in `operator_home/.claude/`, and the adapter's only
responsibility is to give the CLI a `HOME` that points there.

The crate holds no HTTP code and makes no network call: the CLI does. This is deliberate.
A second adapter that wraps a different CLI follows the same trait (added in the slice
that introduces it; the second instance is when we design the trait, per the rule of
three), and the CLIs themselves do what needs doing over the network.

### Invocation through the command

`contributron investigate` grows an optional `--agent-adapter` flag. If it is `claude-
code`, the command configures the adapter from `--claude-cli-path`, the auth-mode choice
(one of `--anthropic-token-path <file>` for `ApiKey` or `--operator-home <dir>` for
`OperatorSession`; the two flags are mutually exclusive and exactly one must be set when
the adapter is `claude-code`) and the worktree root, and passes the adapter's invocation
into `dispatch` instead of the current `--program`/`--args` flags. If it is absent, the
current raw-program path is preserved for test fixtures and for a deliberate operator
who wants to drive a non-Claude binary (which this slice does not forbid; what it
forbids is the Claude path leaking into the raw path, which the two separate flag groups
make a syntactic impossibility).

The agent id string that identifies the task (`--agent`) is independent of the adapter
choice, because the agent id is a domain concept and the adapter is a mechanism. A
reasonable default is to require them to match when the adapter is set, but the slice does
not add that check because the invariant it would enforce is not yet written: the "which
adapter runs which agent id" question is the second adapter's question, and an invariant
without a second instance is the speculative generality the quality bar forbids.

### What stays open on purpose

- No second adapter. One is enough to prove the shape; a second is the slice that extracts
  a trait.
- No write capability. Slice 0032 or later, under a new ADR that supersedes 0023's
  consequence 6 ("nothing in this ADR knows what an agent is") only in the narrow sense of
  defining the first write effect. This slice keeps 0023 whole.
- No report back to the pull request. The report row is readable by an operator, but
  nothing yet posts it anywhere. The posting slice is a react layer on top, similar in
  shape to slice 0019's reaction persistence, and it needs the circuit-breaker ledger line
  closed first so a 422 does not re-run minutes of agent work on every tick.
- No stream-json output. One envelope is enough for a first adapter; live progress is the
  next slice's question if we discover an operator needs it.

## Verification

Unit and integration tests, as follows. Every scenario is assertable against a fake CLI
binary that the test builds in the test's own `target` directory, so no real network call
happens in `cargo test`, and the one real-CLI verification is a separate, opt-in script.

- Scenario 1: `crates/agent-claude/tests/report_happy_path.rs` — builds a fake CLI that
  prints a canned envelope with the probe's shape, dispatches through the adapter, and
  asserts `(Reported, report row)` with every field matching.
- Scenario 2: `crates/store/tests/reports_owner_scope.rs` — the second owner's read for
  the first owner's `task_id` returns `None`. This test sits with the other `owner_scope`
  tests that back invariant 7.
- Scenario 3: `crates/agent-claude/tests/report_parse_failure.rs` — fake CLI prints
  `"not json"` and exits zero; the row is `Failed { ReportParseFailed }`, the raw bytes
  travel back, no report row exists.
- Scenario 4: `crates/agent-claude/tests/report_non_zero_exit.rs` — fake CLI exits 2; the
  row is `Failed { ExitCode { code: 2 } }`, no report row, and the observable shape
  matches slice 0029's `a_non_zero_exit_is_failed_carrying_the_code`.
- Scenario 5: `crates/agent-claude/tests/report_limits_still_bind.rs` — fake CLI sleeps or
  spams; the row is `Failed { LimitBreached { .. } }` with the expected precedence.
- Scenario 6: `crates/agent-claude/tests/env_is_an_allow_list.rs` — fake CLI prints `env`,
  the parent sets `CONTRIBUTRON_LEAK_TEST`, the output holds exactly three names.
- Scenario 7: `crates/agent-claude/tests/prompt_on_stdin.rs` — a description over
  `ARG_MAX` is dispatched, the fake CLI echoes its stdin, the match is byte-for-byte. The
  test reads `ARG_MAX` from `sysconf(_SC_ARG_MAX)` (via `nix`, already a workspace dep of
  the worker crate; this slice does not add another) and generates a description that
  overruns it by a kilobyte.
- Scenario 8: `crates/agent-claude/tests/token_in_worktree_is_refused.rs` — `configure`
  refuses a token-path file under the worktree root.
- Scenario 9: `crates/agent-claude/tests/permission_denial_reaches_the_row.rs` — fake CLI
  prints an envelope whose `permission_denials` holds one entry, the row carries it
  verbatim.
- Scenario 10: `crates/agent-claude/tests/operator_session_reaches_credentials.rs` — the
  adapter is configured in `OperatorSession` mode with an operator-home directory
  holding a fake credentials file, the fake CLI asserts it can read that file through
  `$HOME`, the row is `Reported`, the `reports` row's `auth_mode` is `OperatorSession`.
- Scenario 11: `crates/agent-claude/tests/inline_settings_override_operator_settings.rs`
  — the operator-home's `~/.claude/settings.json` declares a hook; the fake CLI echoes
  its effective settings; the echoed settings show the inline lockdown, not the operator
  override.

Regression surface the slice must not disturb: `crates/worker/tests/execute.rs` is the
boundary for the empty-env, no-stdin defaults; `crates/store/tests/tasks.rs` for the
guarded transition; `crates/worker/tests/reconcile.rs` for the reclaim pass; and
`scripts/lint-task-state-writer.mjs` for the single-writer rule. The lint is the one that
catches the easy mistake: a careless `UPDATE reports ... SET ...` next to a tasks write
would be fine, but a careless cross-table write that touched `tasks.state` from the new
crate would fail the lint.

A real-CLI smoke test lives at `scripts/claude-adapter-smoke.mjs`, wired into
`package.json` as `smoke:claude-adapter` and gated on `ANTHROPIC_API_KEY` being set (it
exits 0 saying "not configured" otherwise). It is not in CI by default and is not a
verification script in the stele sense (it talks to the network and is non-deterministic
in duration and cost); it exists as a repeatable way for an operator to confirm the real
CLI still speaks the shape the adapter parses. The probe's envelope is included in the
test corpus under `crates/agent-claude/tests/corpus/envelope_2026-12-07.json` so the
golden shape is versioned and a future CLI release that changes a field name fails a test
rather than silently producing a wrong report.

## As built

Shipped as designed. Every scenario in the Definition of Done has a passing test (listed
below), and the ledger item "where an agent's report is persisted, and in what normalized
shape" is closed by deletion.

**Crates and modules.** A new crate `crates/agent-claude` holds the adapter and its
public surface: `ClaudeAdapter`, `ClaudeConfig`, `AuthConfig`, `AnthropicKey` (redacted
`Debug`), `ConfigureError`, `Invocation`. Depends on `contributron-domain` and
`contributron-worker` only on their types. The normalized report shape
`AgentReport` plus `AuthMode`, `TokenUsage` and `preview_raw` live in
`contributron_domain::report`. `FailureReason::ReportParseFailed { message, raw_preview }`
is the backward-compatible extension to the task failure enum. The worker crate grew
`DispatchConfig`, `ParseOutcome`, `ParseFailure`, `EnvelopeParser` and the new
`dispatch_with_config` entry point; the slice 0029 `dispatch` is kept as a thin
wrapper so every existing call-site stays identical.

**Store.** Schema bumped from `user_version = 4` to `5` with a new `reports` table and
the additive v4→v5 migration. Two new store methods: `write_report_and_transition_to_reported`
runs the CAS-on-state-and-attempt and the report insert in one SQLite transaction, and
`latest_report_for_task` returns the most recent report for a task owner-scoped under
invariant 7. Both route their `tasks.state` write through one private helper
`cas_and_log_transition` so `scripts/lint-task-state-writer.mjs` continues to see exactly
one UPDATE call-site (invariant 13 is unchanged: still one writer, in the store,
guarded).

**CLI.** `contributron investigate` grew four flags: `--agent-adapter` (currently only
`claude-code`), `--claude-cli-path`, and the mutually-exclusive `--anthropic-token-path`
vs `--operator-home`. The raw-program dispatch path is preserved for test fixtures and
for an operator driving a non-Claude binary; when the adapter is unset the command
behaves exactly as slice 0029 shipped it. `AttemptWorktrees::root()` was added so the
adapter is given the worktree root for the invariant-10 check at configure time.

**Dispatch shape.** The CLI builds the adapter once per command, calls
`adapter.invocation(task)` to get `(program, args, env, stdin)` and passes them through
`DispatchConfig` to `dispatch_with_config`. A clean child exit with a parser set routes
through the atomic `write_report_and_transition_to_reported`; a parse failure routes
through `transition_task` with the new `ReportParseFailed` reason; non-clean exits and
limit breaches stay on slice 0029's baseline unchanged.

**Scenario coverage.**

| Scenario | Test file |
|---|---|
| 1. successful invocation produces a report | `crates/agent-claude/tests/report_happy_path.rs` |
| 2. report row is owner-scoped | `crates/store/tests/reports_owner_scope.rs` |
| 3. parse failure is `Failed` naming the parse step | `crates/agent-claude/tests/dispatch_outcomes.rs` |
| 4. non-zero exit is `Failed` carrying the code | `crates/agent-claude/tests/dispatch_outcomes.rs` |
| 5. wall-clock and output limits still bind | `crates/agent-claude/tests/dispatch_outcomes.rs` |
| 6. controlled env is an allow-list | `crates/agent-claude/tests/env_and_stdin.rs` |
| 7. prompt is delivered on stdin, not on argv | `crates/agent-claude/tests/env_and_stdin.rs` |
| 8. secret path inside the worktree is refused | `crates/agent-claude/tests/configure_refusals.rs` |
| 9. permission denial reaches the report row | `crates/agent-claude/tests/dispatch_outcomes.rs` |
| 10. operator-session dispatch reaches its credentials | `crates/agent-claude/tests/operator_session.rs` |
| 11. inline settings override operator settings | `crates/agent-claude/tests/operator_session.rs` |

A full-path CLI integration test lives at
`crates/cli/tests/investigate.rs::the_command_dispatches_through_the_claude_adapter_when_asked`
and exercises adapter configuration, dispatch and report persistence through one
`investigate_run` call.

**Deviations from the design.** None that change observable behaviour. Three small
choices were made inside the code's latitude:

- The slice named the inline hardening keys `hooks`, `mcpServers`, `autoUpdates`; one
  more key, `cleanupPeriodDays: 0`, was included because the operator's own value
  would otherwise outlive the dispatch's intent of leaving no state behind. Scenario 11
  asserts the first three; the fourth is defence in depth and the test does not fail
  on an operator who sets a non-zero value.
- `cost_to_micros` treats non-finite inputs (`NaN`, `±∞`) as zero rather than clamping
  to `u64::MAX`. A non-finite cost from the CLI is more likely a parse glitch than a
  real bill; silently reporting `u64::MAX` would poison a later sum, and zero is the
  conservative default.
- `permission_denial_name` accepts both the richer object shape the CLI emits in some
  releases and the bare string the current release emits, extracting `tool_name` from
  the object if present. The richer fields are preserved verbatim on
  `raw_envelope` for a later slice that acts on denials.

**Adversarial review finding.** The 2026-12-07 correctness pass flagged the adapter's
module comment as overclaiming: it said invariant 10 was enforced "symmetrically to
both modes", but configure only validates the credential source (`token_path`,
`operator_home`). The ApiKey mode's `home_scratch` sits inside the worktree by design
(the scratch is swept with the worktree on release, per this slice), which is correct
as long as `claude --bare` honours its vendor-documented contract of not writing
credentials under `$HOME`. The module comment now says exactly that, and the
`[audit]` ledger line "Verify `claude --bare`'s hermetic contract" carries the trust
assumption forward so a future CLI release that relaxes `--bare` is caught rather
than silently violating invariant 10.

**Verification.** `cargo test --workspace` passes; `cargo clippy --workspace
--all-targets -- -D warnings` is clean; `npm run lint` (docs linter, secrets linter,
single-writer linter) is green. The real-CLI smoke script named in the slice is
deferred to a follow-up: no test in CI depends on it and it is not a stele verify
script; adding it is a one-line package.json wire-up once an operator wants a repeat
way to confirm the real CLI still speaks this shape.
