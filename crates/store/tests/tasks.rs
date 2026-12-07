//! Slice 0025: a task survives a restart, its transitions are recorded, and the state column
//! moves only by compare-and-swap so a stale caller cannot overwrite a newer state.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty
)]

mod common;

use common::{observation, user};
use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::event::EventId;
use contributron_domain::pull_request::PullRequestNumber;
use contributron_domain::task::{
    BreachedLimit, Capability, CapabilitySet, FailureReason, RepositoryContext, Task,
    TaskDescription, TaskLimits, TaskState, TaskStateKind, WorkerLiveness,
};
use contributron_store::{EventStore, StoreError, TaskWriteOutcome};
use rusqlite::Connection;
use std::path::Path;
use tempfile::TempDir;

const BOOT_ID: &str = "f1f7cb0e-5a21-4d1b-9c0a-2d8e6b3f4a11";

fn event_id() -> EventId {
    observation("owner", "alice", 7, "hello")
        .event_id()
        .expect("event id")
}

fn liveness() -> WorkerLiveness {
    WorkerLiveness::new(4_321, 760_852, BOOT_ID).expect("a live-looking worker")
}

fn task(owner: &str, agent: &str) -> Task {
    Task::queued(
        &event_id(),
        Attribution {
            user: UserId::new(owner).expect("test user"),
            worker: WorkerId::new("cli").expect("static test id"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new(agent).expect("test agent"),
            },
        },
        TaskDescription::new("Explain why thread T1 is unresolved").expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            PullRequestNumber::new(7).expect("seven"),
            "0f7a1dcb3f6a7a27e2b8b2cd8f2f8f6d4bb9e3a1",
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree, Capability::ReadReviewThreads]),
        TaskLimits::new(600, 65_536).expect("both non-zero"),
    )
    .expect("the attribution names an agent")
}

fn open(path: &Path) -> EventStore {
    EventStore::open(path, user("owner")).expect("open")
}

#[test]
fn write_then_read_round_trips_every_field() {
    let tmp = TempDir::new().expect("tmp");
    let store = open(&tmp.path().join("events.sqlite3"));
    let written = task("owner", "agent:investigator");

    assert_eq!(
        store.write_task(&written).expect("write"),
        TaskWriteOutcome::Fresh
    );
    let read = store
        .read_task(written.id())
        .expect("read")
        .expect("the row is there");

    // Field by field rather than one equality assertion, so a failure names the column.
    assert_eq!(read.id(), written.id());
    assert_eq!(read.attempt(), written.attempt());
    assert_eq!(read.description().as_str(), written.description().as_str());
    assert_eq!(read.repository_context(), written.repository_context());
    assert_eq!(read.capabilities(), written.capabilities());
    assert_eq!(read.limits(), written.limits());
    assert_eq!(read.attribution(), written.attribution());
    assert_eq!(read.state(), written.state());
    // And then the whole value, which catches a field this test forgot to list.
    assert_eq!(read, written);
}

#[test]
fn rewriting_the_same_task_is_a_duplicate_not_a_second_row() {
    // Identity is derived from the observation and the agent, so a parked-and-retried tick
    // re-finds its own row instead of dispatching a second agent (ADR-0023 force 2).
    let tmp = TempDir::new().expect("tmp");
    let store = open(&tmp.path().join("events.sqlite3"));
    let first = task("owner", "agent:investigator");

    assert_eq!(
        store.write_task(&first).expect("write"),
        TaskWriteOutcome::Fresh
    );
    assert_eq!(
        store
            .write_task(&task("owner", "agent:investigator"))
            .expect("rewrite"),
        TaskWriteOutcome::Duplicate
    );
    assert_eq!(store.list_tasks().expect("list").len(), 1);
}

#[test]
fn rewriting_the_same_identity_with_a_different_contract_is_a_mismatch_not_a_rewrite() {
    // The 2026-11-25 adversarial review of slice 0025: `write_task` returned `Duplicate` on
    // any primary-key hit without comparing the stored contract, so re-dispatching the same
    // `(event_id, agent_id)` with a different description, capability set or limits silently
    // kept the first contract and discarded the second. First-write-wins is still the
    // semantics, but the caller is now told when their contract was the one dropped.
    let tmp = TempDir::new().expect("tmp");
    let store = open(&tmp.path().join("events.sqlite3"));
    let first = task("owner", "agent:investigator");
    assert_eq!(
        store.write_task(&first).expect("write"),
        TaskWriteOutcome::Fresh
    );

    // Same event_id and agent_id so the task identity matches, but limits differ (an
    // operator edited the rule's wall clock between a park and its retry).
    let second = Task::queued(
        &event_id(),
        Attribution {
            user: UserId::new("owner").expect("test user"),
            worker: WorkerId::new("cli").expect("static test id"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new("agent:investigator").expect("test agent"),
            },
        },
        TaskDescription::new("Explain why thread T1 is unresolved").expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            PullRequestNumber::new(7).expect("seven"),
            "0f7a1dcb3f6a7a27e2b8b2cd8f2f8f6d4bb9e3a1",
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree, Capability::ReadReviewThreads]),
        TaskLimits::new(1_200, 65_536).expect("both non-zero"),
    )
    .expect("the attribution names an agent");
    assert_eq!(first.id(), second.id(), "identity must match for this test");

    assert_eq!(
        store.write_task(&second).expect("second write"),
        TaskWriteOutcome::ContractMismatch
    );

    // The stored row is untouched: the first contract still stands.
    let stored = store
        .read_task(first.id())
        .expect("read")
        .expect("row still there");
    assert_eq!(stored.limits().wall_clock_secs(), 600);
    assert_eq!(store.list_tasks().expect("list").len(), 1);
}

#[test]
fn rewriting_the_same_identity_with_a_different_description_is_a_mismatch() {
    // Same shape as the limits case, for the second field of the contract.
    let tmp = TempDir::new().expect("tmp");
    let store = open(&tmp.path().join("events.sqlite3"));
    let first = task("owner", "agent:investigator");
    assert_eq!(
        store.write_task(&first).expect("write"),
        TaskWriteOutcome::Fresh
    );
    let second = Task::queued(
        &event_id(),
        Attribution {
            user: UserId::new("owner").expect("test user"),
            worker: WorkerId::new("cli").expect("static test id"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new("agent:investigator").expect("test agent"),
            },
        },
        TaskDescription::new("A different question").expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            PullRequestNumber::new(7).expect("seven"),
            "0f7a1dcb3f6a7a27e2b8b2cd8f2f8f6d4bb9e3a1",
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree, Capability::ReadReviewThreads]),
        TaskLimits::new(600, 65_536).expect("both non-zero"),
    )
    .expect("the attribution names an agent");
    assert_eq!(first.id(), second.id());
    assert_eq!(
        store.write_task(&second).expect("second write"),
        TaskWriteOutcome::ContractMismatch
    );
    let stored = store
        .read_task(first.id())
        .expect("read")
        .expect("row still there");
    assert_eq!(
        stored.description().as_str(),
        "Explain why thread T1 is unresolved"
    );
}

#[test]
fn rewriting_the_same_identity_with_a_different_capability_set_is_a_mismatch() {
    // The third field of the contract. A narrower set is written the second time; the first
    // row still stands with its broader set, and the caller is told so.
    let tmp = TempDir::new().expect("tmp");
    let store = open(&tmp.path().join("events.sqlite3"));
    let first = task("owner", "agent:investigator");
    assert_eq!(
        store.write_task(&first).expect("write"),
        TaskWriteOutcome::Fresh
    );
    let second = Task::queued(
        &event_id(),
        Attribution {
            user: UserId::new("owner").expect("test user"),
            worker: WorkerId::new("cli").expect("static test id"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new("agent:investigator").expect("test agent"),
            },
        },
        TaskDescription::new("Explain why thread T1 is unresolved").expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            PullRequestNumber::new(7).expect("seven"),
            "0f7a1dcb3f6a7a27e2b8b2cd8f2f8f6d4bb9e3a1",
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree]),
        TaskLimits::new(600, 65_536).expect("both non-zero"),
    )
    .expect("the attribution names an agent");
    assert_eq!(first.id(), second.id());
    assert_eq!(
        store.write_task(&second).expect("second write"),
        TaskWriteOutcome::ContractMismatch
    );
}

#[test]
fn a_task_whose_attribution_names_another_owner_is_refused() {
    // Invariant 7, checked on the submitted row rather than on a wrapper, the same way
    // `write` and `write_reaction` check it.
    let tmp = TempDir::new().expect("tmp");
    let store = open(&tmp.path().join("events.sqlite3"));

    match store.write_task(&task("someone-else", "agent:investigator")) {
        Err(StoreError::OwnerMismatch { expected, actual }) => {
            assert_eq!(expected, "owner");
            assert_eq!(actual, "someone-else");
        }
        other => panic!("expected OwnerMismatch, got {other:?}"),
    }
    assert!(store.list_tasks().expect("list").is_empty());
}

#[test]
fn a_transition_clears_the_liveness_columns_on_leaving_running() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let mut task = task("owner", "agent:investigator");
    store.write_task(&task).expect("write");

    store
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("queued -> running");
    assert_eq!(
        columns_of(&path),
        (Some(4_321), Some(760_852), Some(BOOT_ID.to_owned()), None)
    );

    store
        .transition_task(&mut task, TaskState::Reported)
        .expect("running -> reported");
    assert_eq!(
        columns_of(&path),
        (None, None, None, None),
        "a terminal row must not carry a pid that outlived its meaning"
    );
    assert_eq!(task.state().kind(), TaskStateKind::Reported);
}

#[test]
fn a_failed_transition_records_why_and_still_clears_the_worker() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let mut task = task("owner", "agent:investigator");
    store.write_task(&task).expect("write");
    store
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("queued -> running");

    store
        .transition_task(
            &mut task,
            TaskState::Failed {
                reason: FailureReason::LimitBreached {
                    limit: BreachedLimit::WallClock,
                },
            },
        )
        .expect("running -> failed");

    let (pid, start, boot, reason) = columns_of(&path);
    assert_eq!((pid, start, boot), (None, None, None));
    assert!(reason.is_some(), "a failed row records why");

    let read = store.read_task(task.id()).expect("read").expect("present");
    assert_eq!(
        read.state().failure_reason(),
        Some(&FailureReason::LimitBreached {
            limit: BreachedLimit::WallClock
        })
    );
}

#[test]
fn an_illegal_transition_is_refused_before_the_store_is_touched() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let mut task = task("owner", "agent:investigator");
    store.write_task(&task).expect("write");

    match store.transition_task(&mut task, TaskState::Reported) {
        Err(StoreError::Transition(_)) => {}
        other => panic!("expected a refused transition, got {other:?}"),
    }
    assert_eq!(task.state().kind(), TaskStateKind::Queued);
    let read = store.read_task(task.id()).expect("read").expect("present");
    assert_eq!(read.state().kind(), TaskStateKind::Queued);
    assert!(
        store.task_transitions(task.id()).expect("log").is_empty(),
        "a refused transition records nothing"
    );
}

#[test]
fn a_stale_expected_state_is_refused_and_leaves_the_row_unchanged() {
    // The M3 execution slice creates this race: startup reconciliation classifies `Running`
    // rows while a live worker may be transitioning one of them to `Reported`. A read-then-
    // write would let the stale caller win, which is how a finished task gets marked lost.
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let mut live = task("owner", "agent:investigator");
    store.write_task(&live).expect("write");
    // A second handle on the same row, still believing it is queued.
    let mut stale = live.clone();

    store
        .transition_task(&mut live, TaskState::Running { worker: liveness() })
        .expect("the live worker claims it");

    match store.transition_task(&mut stale, TaskState::Running { worker: liveness() }) {
        Err(StoreError::StaleTaskState {
            task_id,
            expected,
            expected_attempt,
        }) => {
            assert_eq!(task_id, live.id().as_str());
            assert_eq!(expected, "queued");
            assert_eq!(expected_attempt, 1);
        }
        other => panic!("expected StaleTaskState, got {other:?}"),
    }

    assert_eq!(
        stale.state().kind(),
        TaskStateKind::Queued,
        "a refused transition must not mutate the caller's copy either"
    );
    let read = store.read_task(live.id()).expect("read").expect("present");
    assert_eq!(read.state().kind(), TaskStateKind::Running);
    assert_eq!(
        store.task_transitions(live.id()).expect("log").len(),
        1,
        "the refusal rolled back, so only the live worker's transition is recorded"
    );
}

#[test]
fn transitioning_a_task_the_store_does_not_hold_is_refused() {
    let tmp = TempDir::new().expect("tmp");
    let store = open(&tmp.path().join("events.sqlite3"));
    let mut never_written = task("owner", "agent:investigator");

    match store.transition_task(
        &mut never_written,
        TaskState::Running { worker: liveness() },
    ) {
        Err(StoreError::NoSuchTask { task_id }) => {
            assert_eq!(task_id, never_written.id().as_str());
        }
        other => panic!("expected NoSuchTask, got {other:?}"),
    }
}

#[test]
fn transitions_are_recorded_in_order_and_the_lost_attempt_survives_the_retry() {
    // The `tasks` row carries the current state; this is the half that keeps the evidence.
    // Without it, `Lost -> Queued` overwrites the only record that attempt 1 was lost.
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let mut task = task("owner", "agent:investigator");
    store.write_task(&task).expect("write");

    store
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("queued -> running");
    store
        .transition_task(&mut task, TaskState::Lost)
        .expect("running -> lost");
    store
        .transition_task(&mut task, TaskState::Queued)
        .expect("lost -> queued");
    store
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("queued -> running, second attempt");
    store
        .transition_task(&mut task, TaskState::Reported)
        .expect("running -> reported");

    let log = store.task_transitions(task.id()).expect("log");
    let shape: Vec<(u32, TaskStateKind, TaskStateKind)> = log
        .iter()
        .map(|entry| (entry.attempt.get(), entry.from, entry.to))
        .collect();
    assert_eq!(
        shape,
        vec![
            (1, TaskStateKind::Queued, TaskStateKind::Running),
            (1, TaskStateKind::Running, TaskStateKind::Lost),
            (2, TaskStateKind::Lost, TaskStateKind::Queued),
            (2, TaskStateKind::Queued, TaskStateKind::Running),
            (2, TaskStateKind::Running, TaskStateKind::Reported),
        ],
        "the first attempt's loss is still on the record after the retry"
    );
    assert!(
        log.iter().all(|entry| !entry.occurred_at.is_empty()),
        "every transition is stamped"
    );
    assert_eq!(task.attempt().get(), 2);
}

#[test]
fn a_task_and_its_log_survive_a_process_lifetime() {
    // Definition of Done scenario 9: the point of persisting a task at all.
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let identity;
    {
        let store = open(&path);
        let mut task = task("owner", "agent:investigator");
        identity = task.id().clone();
        store.write_task(&task).expect("write");
        store
            .transition_task(&mut task, TaskState::Running { worker: liveness() })
            .expect("queued -> running");
    }

    let reopened = open(&path);
    let read = reopened
        .read_task(&identity)
        .expect("read")
        .expect("the row survived");
    assert_eq!(read.state().kind(), TaskStateKind::Running);
    assert_eq!(
        read.state()
            .worker()
            .expect("a running row names its worker")
            .pid(),
        4_321
    );
    assert_eq!(reopened.task_transitions(&identity).expect("log").len(), 1);
}

#[test]
fn opening_a_v3_file_migrates_to_v4_without_touching_events_or_reactions() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");

    // A v3 file: the two slice-0019 tables, one row in each, version 3.
    {
        let store = open(&path);
        store
            .write(&observation("owner", "alice", 7, "hello"))
            .expect("event");
    }
    {
        let c = Connection::open(&path).expect("open raw");
        c.execute_batch(
            "DROP TABLE tasks;
             DROP TABLE task_transitions;
             INSERT INTO reactions (
                 reaction_id, owner_user, worker, agent_id, pr_owner, pr_repo,
                 pr_number, outcome, observed_at
             ) VALUES ('r1', 'owner', 'cli', 'rule:x', 'octo-org', 'project', 7,
                       'posted', '2026-01-01T00:00:00Z');
             PRAGMA user_version = 3;",
        )
        .expect("rewind to v3");
    }

    let store = open(&path);
    assert!(store.list_tasks().expect("tasks").is_empty());

    let c = Connection::open(&path).expect("open raw");
    let version: i32 = c
        .query_row("SELECT user_version FROM pragma_user_version", [], |r| {
            r.get(0)
        })
        .expect("version");
    assert_eq!(version, 4);
    for table in ["events", "reactions"] {
        let n: i64 = c
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .expect("count");
        assert_eq!(n, 1, "the v3 {table} row survived the migration");
    }
}

#[test]
fn a_running_row_missing_a_liveness_column_is_a_decode_error() {
    // The round trip is total in both directions: a `running` row without all three worker
    // columns is a corrupted row, and reading it as the nearest valid state would mean acting
    // on a task whose owner is unknown.
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let mut task = task("owner", "agent:investigator");
    store.write_task(&task).expect("write");
    store
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("queued -> running");
    drop(store);

    {
        let c = Connection::open(&path).expect("open raw");
        c.execute("UPDATE tasks SET worker_boot_id = NULL", [])
            .expect("corrupt the row");
    }

    let store = open(&path);
    match store.read_task(task.id()) {
        Err(StoreError::TaskDecode(error)) => {
            let rendered = error.to_string();
            assert!(
                rendered.contains("running") && rendered.contains("worker columns"),
                "the error must name the problem, got {rendered:?}"
            );
        }
        other => panic!("expected a decode error, got {other:?}"),
    }
}

#[test]
fn a_terminal_row_still_carrying_a_worker_is_a_decode_error() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let task = task("owner", "agent:investigator");
    store.write_task(&task).expect("write");
    drop(store);

    {
        let c = Connection::open(&path).expect("open raw");
        c.execute("UPDATE tasks SET worker_pid = 4321", [])
            .expect("corrupt the row");
    }

    let store = open(&path);
    assert!(
        matches!(store.read_task(task.id()), Err(StoreError::TaskDecode(_))),
        "a queued row carrying a pid is not a state any task can hold"
    );
}

#[test]
fn tasks_are_listed_in_identity_order_and_scoped_to_their_owner() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let first = task("owner", "agent:investigator");
    let second = task("owner", "agent:auditor");
    store.write_task(&first).expect("write");
    store.write_task(&second).expect("write");

    let listed = store.list_tasks().expect("list");
    assert_eq!(listed.len(), 2);
    let mut expected = vec![
        first.id().as_str().to_owned(),
        second.id().as_str().to_owned(),
    ];
    expected.sort();
    assert_eq!(
        listed
            .iter()
            .map(|t| t.id().as_str().to_owned())
            .collect::<Vec<_>>(),
        expected
    );

    // A store opened for another owner sees none of them: the scope is in the query clause,
    // not a filter in Rust (invariant 7).
    let other = EventStore::open(&path, user("someone-else")).expect("open");
    assert!(other.list_tasks().expect("list").is_empty());
}

/// The four state-dependent columns of the single task row, read with raw SQL so the
/// assertion is about what is on disk rather than about what the decoder reconstructs.
fn columns_of(path: &Path) -> (Option<i64>, Option<i64>, Option<String>, Option<String>) {
    let c = Connection::open(path).expect("open raw");
    c.query_row(
        "SELECT worker_pid, worker_start_time, worker_boot_id, failure_reason FROM tasks",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .expect("one task row")
}

#[test]
fn a_stale_caller_cannot_overwrite_a_newer_attempt_of_the_same_state() {
    // Found by the 2026-11-25 adversarial review of this slice. Matching on the state kind
    // alone is ABA-vulnerable: the retry loop returns a task to `Running`, so a handle holding
    // an older attempt of `Running` finds the state it expects and overwrites the attempt that
    // replaced it. The update therefore names the attempt as well as the state.
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");
    let store = open(&path);
    let mut live = task("owner", "agent:investigator");
    store.write_task(&live).expect("write");

    store
        .transition_task(&mut live, TaskState::Running { worker: liveness() })
        .expect("queued -> running, attempt 1");
    // A handle captured while attempt 1 was running: a reconciler that read the row, or a
    // supervisor whose child has just exited.
    let mut stale = live.clone();

    store
        .transition_task(&mut live, TaskState::Lost)
        .expect("running -> lost");
    store
        .transition_task(&mut live, TaskState::Queued)
        .expect("lost -> queued, attempt 2");
    let second_worker = WorkerLiveness::new(9_999, 760_900, BOOT_ID).expect("a second worker");
    store
        .transition_task(
            &mut live,
            TaskState::Running {
                worker: second_worker,
            },
        )
        .expect("queued -> running, attempt 2");

    // The stale handle still believes it owns a running attempt 1.
    match store.transition_task(&mut stale, TaskState::Reported) {
        Err(StoreError::StaleTaskState { expected, .. }) => assert_eq!(expected, "running"),
        other => panic!("expected StaleTaskState, got {other:?}"),
    }

    let read = store.read_task(live.id()).expect("read").expect("present");
    assert_eq!(read.state().kind(), TaskStateKind::Running);
    assert_eq!(
        read.attempt().get(),
        2,
        "the attempt counter must not rewind"
    );
    assert_eq!(
        read.state()
            .worker()
            .expect("attempt 2 still owns it")
            .pid(),
        9_999,
        "the live worker must not lose ownership to a stale caller"
    );
}
