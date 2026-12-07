---
id: '0030'
title: "Anonymous capture client for public-repo read paths"
type: slice
status: accepted
date: 2026-12-07
supersedes: []
superseded_by: []
---

## Goal

Close the ADR-0013 consequence-3 gap that slice 0014 scenario 5 declared but could not
honour end-to-end: a `watch` against a public repository should run without a credential.
The CLI half (`list`, token resolution via `resolve_optional`) already keeps working; the
network half fails loud with "no GitHub token available" from inside the fetch closure,
because `capture_pull_request` builds its `octocrab::Octocrab` with `personal_token` and
that constructor is not an `Option`.

This slice closes the ledgered `[feature]` *"Anonymous capture client for public-repo
read paths"* (ADR-0013). It is the read-path half of invariant 3's fail-loud contract
meeting ADR-0013's "token optional on the read path" clause: both hold once a public
read truly needs no credential to reach the network.

Nothing changes on the write path. The reactor's `MissingTokenClient` still refuses every
mutating call with a message naming the missing credential, so a token-less watch keeps
reporting ticks while `react()` errors loud the first time a qualifying transition would
mutate.

## Definition of Done

- **Given** no `--token-path` and no `CONTRIBUTRON_TOKEN`
- **When** `contributron_github::capture_pull_request(None, &locator)` is called
- **Then** the `octocrab::Octocrab` is built without a `personal_token` call and the
  function reaches its GraphQL request. The absence of a credential is no longer a
  construction-time refusal; whatever error the live API returns on an anonymous request
  (rate limit, 404, success) surfaces through `CaptureError` unchanged.

- **Given** a `watch` invocation with neither `--token-path` nor `CONTRIBUTRON_TOKEN` set
- **When** the per-target fetch closure runs
- **Then** it no longer short-circuits with the "no GitHub token available" `FetchError`:
  the closure passes `None` into `capture_pull_request` and the fetch proceeds. A public
  repository returns an observation; a private repository returns the provider's own
  anonymous-404, which flows through `TickOutcome::FetchFailed` the same way any other
  API error does.

- **Given** a `watch` invocation with a token present (flag, env or git credential)
- **When** the per-target fetch closure runs
- **Then** the token is still forwarded to the client via `personal_token` and the
  authenticated request path is unchanged. No credentialed watch regresses on this slice.

## Design

Smallest change that makes the construction match the intent.

- `crates/github/src/capture.rs`: `capture_pull_request` takes `Option<String>` for its
  token. The `octocrab` builder calls `.personal_token(t)` only when `Some`; `None`
  builds an anonymous client. The internal `capture_pull_request_with` is unchanged
  because it already takes a built `&Octocrab`.
- `crates/cli/src/main.rs`: `watch_loop`'s fetch closure drops the `token.ok_or_else(...)`
  guard and the trailing `FetchError` branch. The resolved `Option<SecretString>` becomes
  `Option<String>` via `token.map(|t| t.expose().to_owned())` and goes through to the
  capture call unchanged. The `capture` subcommand stays on `token::resolve` (required)
  because fixture recording is a deliberate credentialed workflow and relaxing it is a
  separate decision; this slice is scoped to the read path the ledger line names.
- `crates/cli/tests/read_path_without_token.rs`: the module comment's "known gap" caveat
  is removed, since the gap it describes is this slice.

Existing code considered and reused:
- `octocrab::Octocrab::builder().build()` with no `personal_token` call is the anonymous
  constructor; no new abstraction is introduced, because the shape already exists and the
  rule of three does not fire on one call site.
- `contributron_cli::token::resolve_optional` already exists for the read path (slice
  0014); nothing new is added on the CLI side beyond removing a branch.
- `MissingTokenClient` (slice 0014) keeps the fail-loud write-path shape. It is not
  touched: a token-less `watch` can now read but still cannot mutate, and that remains
  the right contract.

Not reused and why: no HTTP-mocking harness exists in the workspace (`wiremock`,
`httpmock`, `mockito` are absent), so the live-anonymous-request half is not asserted
in a unit test. The split between a testable builder and the opaque network step is the
same split slice 0022 made for `list_labels`.

## Verification

- `crates/github/tests/capture_builds_anonymously.rs` (new): drives
  `contributron_github::capture::build_graphql_client` (crate-visible helper split out of
  `capture_pull_request`) with `None` and with `Some("ghp_dummy")`, asserting both return
  `Ok(Octocrab)`. This guards against an accidental refactor that puts `personal_token`
  outside a conditional and silently restores the construction-time refusal.
- `crates/github/tests/capture_paginates_review_threads.rs`: already covers the
  pagination assembler and is unaffected; a run keeps asserting the shape the normalizer
  reads, so the shape contract is still green after the signature change.
- `crates/cli/tests/read_path_without_token.rs`: the two existing cases keep passing with
  the stale caveat text removed from the module comment, and the token-resolution case
  continues to assert the `Ok(None)` outcome on which this slice relies.
- The live-anonymous network step is covered by read-through of the three-line change in
  `capture.rs` and the one-branch removal in `main.rs`, following the slice-0022 pattern
  for provider calls that the workspace has no HTTP mock to assert against.
- Workspace clippy `-D warnings` and the full `cargo test` suite are the regression wall.

## As built

Shipped on 2026-12-07.

- `crates/github/src/capture.rs`: `capture_pull_request` now takes `Option<String>` for
  its token. A new crate-private `build_graphql_client` builds the `octocrab::Octocrab`
  from the option, calling `.personal_token(t)` only when `Some`; `capture_pull_request`
  delegates its builder call to it.
- `crates/cli/src/main.rs`: the `watch_loop` fetch closure drops the `ok_or_else`
  short-circuit and forwards `token.map(|t| t.expose().to_owned())` through. The
  `capture` subcommand continues to call `token::resolve` and passes `Some(token.expose())`.
- `crates/github/tests/capture_builds_anonymously.rs` (new): two tests assert the
  anonymous and credentialed builders both return `Ok`.
- `crates/cli/tests/read_path_without_token.rs`: the module comment's "known gap"
  paragraph is removed; the test bodies are unchanged.
- Verified green: `cargo clippy --all-targets -D warnings`, `cargo test`, `npm run lint`,
  `npm run lint:secrets`.
