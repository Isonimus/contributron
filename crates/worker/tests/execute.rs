//! Slice 0029: dispatch spawns a child inside a per-attempt worktree, enforces both
//! declared limits against a real child process, and records every transition through the
//! single writer invariant 13 points at.
//!
//! The tests drive real `/bin/sh`, `/bin/pwd`, `/bin/sleep` and `/usr/bin/env`. All four
//! are present on every Linux distribution the worker crate's platform guard already
//! requires (ADR-0024), so a missing one would mean an environment this crate declines to
//! build on in the first place.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty,
    clippy::doc_markdown
)]

mod common;

use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::{GitRepo, event_id, observation, open_store, task};
use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::task::{
    Attempt, BreachedLimit, Capability, CapabilitySet, FailureReason, RepositoryContext, Task,
    TaskDescription, TaskLimits, TaskState, TaskStateKind,
};
use contributron_store::EventStore;
use contributron_worker::execute::{DispatchError, dispatch};
use contributron_worker::liveness::ProcFs;
use contributron_worker::worktree::AttemptWorktrees;

const PWD: &str = "/bin/pwd";
const ENV: &str = "/usr/bin/env";
const SH: &str = "/bin/sh";

/// Builds a worktree root alongside the store, so one TempDir covers both. Returns the
/// store and the worktrees, in that order; keep the `TempDir` alive for the whole test.
fn prepare(tmp: &tempfile::TempDir) -> (EventStore, AttemptWorktrees, GitRepo) {
    let repo = GitRepo::with_one_commit();
    let store_path = tmp.path().join("events.sqlite3");
    let store = open_store(&store_path);
    let worktrees = AttemptWorktrees::new(repo.path(), tmp.path().join("worktrees"))
        .expect("the worktrees directory canonicalizes");
    store
        .write(&observation(&format!("fixture-{}", unique_tag())))
        .expect("the fixture observation persists");
    (store, worktrees, repo)
}

/// A deterministic suffix per-test-binary call. Several tests build a fresh fixture inside
/// the same process, and observation identity is derived from title, so a shared literal
/// title would make two observations collide as one event id (which is correct, but
/// confuses a reader).
fn unique_tag() -> u32 {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    COUNTER.fetch_add(1, Ordering::SeqCst)
}

fn queued(repo: &GitRepo, title: &str) -> Task {
    // Reuse the shared fixture builder, which puts ReadWorktree in the capability set and
    // picks a usable TaskLimits. Tests overriding either build their own below.
    task(title, "claude-code", repo.head_sha())
}

/// Builds a task whose capability set the caller chooses, so a test can leave
/// ReadWorktree out.
fn queued_with_capabilities(repo: &GitRepo, title: &str, capabilities: CapabilitySet) -> Task {
    let title = format!("{title}-{}", unique_tag());
    Task::queued(
        &event_id(&title),
        Attribution {
            user: UserId::new("owner").expect("test user"),
            worker: WorkerId::new("cli").expect("static worker"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new("claude-code").expect("agent id"),
            },
        },
        TaskDescription::new("exercise the capability check").expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            contributron_domain::pull_request::PullRequestNumber::new(7).expect("seven"),
            repo.head_sha(),
        )
        .expect("every field present"),
        capabilities,
        TaskLimits::new(60, 65_536).expect("both non-zero"),
    )
    .expect("attribution carries an agent")
}

/// A task whose limits the caller chooses, with ReadWorktree present.
fn queued_with_limits(repo: &GitRepo, title: &str, limits: TaskLimits) -> Task {
    let title = format!("{title}-{}", unique_tag());
    Task::queued(
        &event_id(&title),
        Attribution {
            user: UserId::new("owner").expect("test user"),
            worker: WorkerId::new("cli").expect("static worker"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new("claude-code").expect("agent id"),
            },
        },
        TaskDescription::new("exercise a limit").expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            contributron_domain::pull_request::PullRequestNumber::new(7).expect("seven"),
            repo.head_sha(),
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree]),
        limits,
    )
    .expect("attribution carries an agent")
}

#[test]
fn the_child_runs_with_the_claimed_worktree_as_its_working_directory() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued(&repo, "pwd-test");
    store.write_task(&task).expect("write queued");

    let dispatched = dispatch(&store, &worktrees, &proc_fs, &mut task, Path::new(PWD), &[])
        .expect("dispatch runs");

    assert_eq!(dispatched.terminal_state.kind(), TaskStateKind::Reported);
    let printed = String::from_utf8(dispatched.stdout).expect("utf-8");
    let claim_path = worktrees
        .path_for(task.id(), Attempt::FIRST)
        .expect("short id");
    // `/bin/pwd` prints the logical current directory, then a newline.
    assert_eq!(printed.trim_end_matches('\n'), claim_path.to_string_lossy());
}

#[test]
fn the_child_inherits_no_environment_from_the_parent() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued(&repo, "env-test");
    store.write_task(&task).expect("write queued");

    // The test process has PATH, HOME, USER and friends in its environment. If we did not
    // clear the spawned command's environment, those would reach the child.
    let dispatched = dispatch(&store, &worktrees, &proc_fs, &mut task, Path::new(ENV), &[])
        .expect("dispatch runs");

    assert_eq!(dispatched.terminal_state.kind(), TaskStateKind::Reported);
    assert_eq!(dispatched.stdout, b"", "the child inherited some variables");
}

#[test]
fn a_task_without_the_worktree_capability_is_refused_before_any_claim() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued_with_capabilities(&repo, "no-cap", CapabilitySet::new([]));
    store.write_task(&task).expect("write queued");

    let error = dispatch(&store, &worktrees, &proc_fs, &mut task, Path::new(PWD), &[])
        .expect_err("refused");
    assert!(
        matches!(
            error,
            DispatchError::MissingCapability {
                capability: Capability::ReadWorktree
            }
        ),
        "expected MissingCapability, got {error:?}"
    );
    assert_eq!(task.state().kind(), TaskStateKind::Queued);
    assert!(
        store
            .task_transitions(task.id())
            .expect("transitions")
            .is_empty()
    );
    let entries = worktrees.entries().expect("list");
    assert!(
        entries.iter().all(|entry| entry.path
            != worktrees
                .path_for(task.id(), Attempt::FIRST)
                .expect("short id")),
        "no worktree should have been claimed"
    );
}

#[test]
fn a_program_that_is_not_an_absolute_path_is_refused() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued(&repo, "relative-program");
    store.write_task(&task).expect("write queued");

    let error = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new("pwd"),
        &[],
    )
    .expect_err("refused");
    assert!(
        matches!(error, DispatchError::ProgramNotAbsolute { ref program } if program == Path::new("pwd")),
        "expected ProgramNotAbsolute, got {error:?}"
    );
    assert_eq!(task.state().kind(), TaskStateKind::Queued);
}

#[test]
fn a_clean_exit_is_reported_and_the_claim_is_gone() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued(&repo, "clean-exit");
    store.write_task(&task).expect("write queued");

    let dispatched = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new(SH),
        &[OsString::from("-c"), OsString::from("printf hello")],
    )
    .expect("dispatch runs");

    assert_eq!(dispatched.terminal_state, TaskState::Reported);
    assert_eq!(dispatched.stdout, b"hello");

    let transitions = store.task_transitions(task.id()).expect("transitions");
    let kinds: Vec<_> = transitions
        .iter()
        .map(|t| (t.from.as_str(), t.to.as_str()))
        .collect();
    assert_eq!(
        kinds,
        vec![("queued", "running"), ("running", "reported")],
        "unexpected transition log: {transitions:?}"
    );

    // Worktree entry gone and branch gone (ADR-0028's cleanup-first order on success).
    assert!(
        !worktrees
            .is_locked(task.id(), Attempt::FIRST)
            .expect("is_locked")
    );
    let claim_path = worktrees
        .path_for(task.id(), Attempt::FIRST)
        .expect("short id");
    assert!(
        worktrees
            .entries()
            .expect("list")
            .iter()
            .all(|entry| entry.path != claim_path),
        "the worktree should have been released"
    );
    let branch =
        contributron_worker::worktree::branch_name(task.id(), Attempt::FIRST).expect("branch name");
    assert!(
        !repo.has_branch(&branch),
        "the attempt's branch should be gone"
    );
}

#[test]
fn a_non_zero_exit_is_failed_carrying_the_code() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued(&repo, "exit-3");
    store.write_task(&task).expect("write queued");

    let dispatched = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new(SH),
        &[OsString::from("-c"), OsString::from("exit 3")],
    )
    .expect("dispatch runs");

    assert_eq!(
        dispatched.terminal_state,
        TaskState::Failed {
            reason: FailureReason::ExitCode { code: 3 }
        }
    );
    // The reason is readable from the stored task row, not only the return value, so a
    // crash between the dispatch and the caller reading the value does not lose it. The
    // transition log records the state pair; the failure reason lives on the task row
    // itself as columns the store re-decodes on read (slice 0025's schema).
    let log = store.task_transitions(task.id()).expect("log");
    let terminal = log.last().expect("at least one transition");
    assert_eq!(terminal.to.as_str(), "failed");
    let stored = store
        .read_task(task.id())
        .expect("read")
        .expect("task exists");
    assert_eq!(
        stored.state(),
        &TaskState::Failed {
            reason: FailureReason::ExitCode { code: 3 }
        }
    );
}

#[test]
fn a_child_that_signals_itself_is_failed_carrying_the_signal() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued(&repo, "self-signal");
    store.write_task(&task).expect("write queued");

    // The child signals itself with SIGTERM (15). This is not a limit breach: nothing in
    // this dispatch sent a signal, so the terminal state must be `Signal`, not
    // `LimitBreached`.
    let dispatched = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new(SH),
        &[OsString::from("-c"), OsString::from("kill -TERM $$")],
    )
    .expect("dispatch runs");

    assert_eq!(
        dispatched.terminal_state,
        TaskState::Failed {
            reason: FailureReason::Signal { signal: 15 }
        }
    );
}

#[test]
fn a_child_that_outruns_its_wall_clock_limit_is_killed_and_failed() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let limits = TaskLimits::new(1, 65_536).expect("one second, some bytes");
    let mut task = queued_with_limits(&repo, "wall-clock", limits);
    store.write_task(&task).expect("write queued");

    let started = Instant::now();
    let dispatched = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new(SH),
        &[OsString::from("-c"), OsString::from("sleep 30")],
    )
    .expect("dispatch runs");
    let elapsed = started.elapsed();

    assert_eq!(
        dispatched.terminal_state,
        TaskState::Failed {
            reason: FailureReason::LimitBreached {
                limit: BreachedLimit::WallClock
            }
        }
    );
    // The margin is the poll interval plus a generous allowance for process shutdown. One
    // second plus one second of slack is the shape of the assertion, so a slow CI host
    // does not flake it.
    assert!(
        elapsed < Duration::from_secs(5),
        "dispatch should have returned near the limit, took {elapsed:?}"
    );
}

#[test]
fn a_child_that_outruns_its_output_limit_is_killed_and_its_capture_is_bounded() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let limits = TaskLimits::new(30, 64).expect("thirty seconds, 64 bytes");
    let mut task = queued_with_limits(&repo, "output-cap", limits);
    store.write_task(&task).expect("write queued");

    // An infinite producer: a shell loop that writes well above 64 bytes per iteration.
    let dispatched = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new(SH),
        &[
            OsString::from("-c"),
            OsString::from("while true; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; done"),
        ],
    )
    .expect("dispatch runs");

    assert_eq!(
        dispatched.terminal_state,
        TaskState::Failed {
            reason: FailureReason::LimitBreached {
                limit: BreachedLimit::OutputBytes
            }
        }
    );
    assert!(
        dispatched.stdout.len() <= 64,
        "captured stdout was {} bytes, must not exceed the limit",
        dispatched.stdout.len()
    );
}

#[test]
fn a_claim_left_by_an_interrupted_dispatch_does_not_block_its_own_retry() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued(&repo, "retry-after-interrupt");
    store.write_task(&task).expect("write queued");

    // Simulate a previous dispatch dying between the claim and the `Running` write: the
    // worktree exists on disk at the attempt's path and is locked, but the row is still
    // `Queued`.
    let stale = worktrees
        .claim(task.id(), task.attempt(), repo.head_sha())
        .expect("stale claim");
    assert!(stale.path().exists(), "the stale claim is on disk");
    assert!(
        worktrees
            .is_locked(task.id(), Attempt::FIRST)
            .expect("is_locked"),
        "the stale claim is locked"
    );
    // The attempt number did not change, because `Queued -> Queued` is not one of
    // ADR-0023's five legal edges (only `Lost -> Queued` increments it).
    assert_eq!(task.attempt(), Attempt::FIRST);

    let dispatched = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new(SH),
        &[OsString::from("-c"), OsString::from("printf resumed")],
    )
    .expect("dispatch runs through the stale claim");

    assert_eq!(dispatched.terminal_state, TaskState::Reported);
    assert_eq!(dispatched.stdout, b"resumed");
    assert_eq!(task.attempt(), Attempt::FIRST);
}

#[test]
fn a_fast_child_with_an_orphan_grandchild_does_not_strand_the_dispatch() {
    // Review finding 3 (2026-11-26): a child that exits cleanly after forking a
    // background grandchild which inherits stdout blocks `reader.join()` until that
    // grandchild closes the pipe. A one-second limit must not stretch into three seconds
    // just because sh backgrounded a sleep.
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let limits = TaskLimits::new(2, 65_536).expect("limits");
    let mut task = queued_with_limits(&repo, "orphan-grandchild", limits);
    store.write_task(&task).expect("write queued");

    let started = Instant::now();
    let dispatched = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new(SH),
        &[OsString::from("-c"), OsString::from("sleep 3 & exit 0")],
    )
    .expect("dispatch runs");
    let elapsed = started.elapsed();

    // The leader exited 0, so the natural terminal is `Reported`.
    assert_eq!(dispatched.terminal_state, TaskState::Reported);
    // The dispatch must return near the leader's exit, well before the grandchild would
    // have finished naturally.
    assert!(
        elapsed < Duration::from_millis(1500),
        "dispatch stranded for {elapsed:?}, grandchild kept the pipe open"
    );
}

#[test]
fn a_second_dispatch_for_the_same_event_and_agent_does_not_destroy_the_live_claim() {
    // Review finding 1 (2026-11-26): if two dispatches target the same (event_id, agent)
    // and the first is still Running with a live worker, `write_task` on the second
    // returns Duplicate and the caller carries on with a stale local `Queued` value.
    // `dispatch` then releases the live worker's worktree before any CAS can refuse the
    // caller, destroying A's claim out from under it. This test asserts the second
    // dispatch refuses rather than destroying the live worktree.
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();

    // Build and write task A, claim its worktree, and transition the row to Running
    // with the host's own (live) worker record.
    let mut task_a = queued(&repo, "same-identity");
    store.write_task(&task_a).expect("write queued A");
    let claim_a = worktrees
        .claim(task_a.id(), task_a.attempt(), repo.head_sha())
        .expect("claim A");
    let worker = proc_fs.current().expect("current worker");
    store
        .transition_task(&mut task_a, TaskState::Running { worker })
        .expect("A to Running");
    let claim_path = claim_a.path().to_path_buf();
    let branch =
        contributron_worker::worktree::branch_name(task_a.id(), Attempt::FIRST).expect("branch");
    assert!(claim_path.exists(), "A's claim is on disk");
    assert!(repo.has_branch(&branch), "A's branch exists");

    // A second caller builds the same task identity, locally Queued. `write_task`
    // returns Duplicate (first-write-wins). The caller then tries `dispatch`.
    let mut task_b = queued(&repo, "same-identity");
    assert_eq!(
        task_a.id(),
        task_b.id(),
        "same event+agent means same task id"
    );

    let outcome = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task_b,
        Path::new(SH),
        &[OsString::from("-c"), OsString::from("exit 0")],
    );

    // The dispatch must refuse. The exact error type is a secondary concern; what matters
    // is that A's claim and branch are both intact after.
    assert!(
        outcome.is_err(),
        "second dispatch must refuse the stale handle"
    );
    assert!(
        claim_path.exists(),
        "A's claimed worktree was destroyed by B's dispatch"
    );
    assert!(
        repo.has_branch(&branch),
        "A's branch was deleted by B's dispatch"
    );
}

#[test]
fn a_spawn_failure_does_not_strand_the_row_as_running() {
    // Review finding 2 (2026-11-26): `run_child(...)?` can return `Spawn` after the
    // `Running` write (nonexistent program, absolute path that is not executable). The
    // original code returned the error without releasing the claim or transitioning the
    // state, so the row stayed `Running` with THIS live worker named on it, which means
    // reconciliation would classify the owner `Live` forever. The dispatch must not
    // leave the task in a state no reconciliation pass will ever revisit.
    let tmp = tempfile::TempDir::new().expect("tmp");
    let (store, worktrees, repo) = prepare(&tmp);
    let proc_fs = ProcFs::host();
    let mut task = queued(&repo, "nonexistent-program");
    store.write_task(&task).expect("write queued");

    let error = dispatch(
        &store,
        &worktrees,
        &proc_fs,
        &mut task,
        Path::new("/nonexistent/binary"),
        &[],
    )
    .expect_err("spawn should fail");
    assert!(matches!(error, DispatchError::Spawn { .. }));

    // The row must not be left `Running`: any terminal state is acceptable, but
    // `Running` strands it on a live worker.
    let stored = store
        .read_task(task.id())
        .expect("read")
        .expect("task exists");
    assert_ne!(
        stored.state().kind(),
        TaskStateKind::Running,
        "spawn failure left the row Running with this live worker on it"
    );

    // And the worktree the dispatch claimed must be gone.
    let claim_path = worktrees.path_for(task.id(), Attempt::FIRST).expect("path");
    assert!(
        worktrees
            .entries()
            .expect("list")
            .iter()
            .all(|entry| entry.path != claim_path),
        "spawn failure left a locked worktree on disk"
    );
}
