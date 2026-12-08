//! Slice 0032: `list_latest_reports` returns one row per task that has a report, taking
//! the latest attempt, owner-scoped, ordered by task id.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{observation, user};
use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::event::EventId;
use contributron_domain::pull_request::PullRequestNumber;
use contributron_domain::report::{AgentReport, AuthMode, TokenUsage};
use contributron_domain::task::{
    Capability, CapabilitySet, RepositoryContext, Task, TaskDescription, TaskLimits, TaskState,
    WorkerLiveness,
};
use contributron_store::EventStore;
use tempfile::TempDir;

const BOOT_ID: &str = "f1f7cb0e-5a21-4d1b-9c0a-2d8e6b3f4a11";

fn event_id_for(author: &str, number: u64) -> EventId {
    observation("first-owner", author, number, "hello")
        .event_id()
        .expect("event id")
}

fn task_for(owner: &str, agent: &str, author: &str, number: u64) -> Task {
    Task::queued(
        &event_id_for(author, number),
        Attribution {
            user: UserId::new(owner).expect("test user"),
            worker: WorkerId::new("cli").expect("static test id"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new(agent).expect("test agent"),
            },
        },
        TaskDescription::new("investigate").expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            PullRequestNumber::new(number).expect("non-zero"),
            "0f7a1dcb3f6a7a27e2b8b2cd8f2f8f6d4bb9e3a1",
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree]),
        TaskLimits::new(60, 4_096).expect("both non-zero"),
    )
    .expect("the attribution names an agent")
}

fn liveness() -> WorkerLiveness {
    WorkerLiveness::new(4_321, 760_852, BOOT_ID).expect("a live-looking worker")
}

fn report_for(task: &Task, session: &str, cost: u64) -> AgentReport {
    AgentReport {
        task_id: task.id().clone(),
        attempt: task.attempt(),
        auth_mode: AuthMode::ApiKey,
        result_text: "ok".to_owned(),
        session_id: session.to_owned(),
        num_turns: 1,
        duration_ms: 1_892,
        cost_micros_usd: cost,
        usage: TokenUsage {
            input: 6,
            output: 6,
            cache_read: 0,
            cache_creation: 41_859,
        },
        permission_denials: vec![],
        stop_reason: "end_turn".to_owned(),
        raw_envelope: r#"{"is_error":false,"result":"ok"}"#.to_owned(),
    }
}

#[test]
fn list_latest_reports_returns_one_row_per_task_with_a_report_in_task_id_order() {
    let tmp = TempDir::new().expect("tmp");
    let store =
        EventStore::open(&tmp.path().join("events.sqlite3"), user("first-owner")).expect("open");

    // Two Reported tasks under the same owner, from two distinct events so their task
    // ids differ. `Reported` is terminal (ADR-0023), so the single-attempt row is what
    // the public API can produce; the `MAX(attempt)` subquery still selects it.
    let mut task_a = task_for("first-owner", "agent:a", "alice", 1);
    store.write_task(&task_a).expect("write A");
    store
        .transition_task(&mut task_a, TaskState::Running { worker: liveness() })
        .expect("A Queued -> Running");
    let report_a = report_for(&task_a, "session-A", 100);
    store
        .write_report_and_transition_to_reported(&mut task_a, &report_a)
        .expect("write A report");

    let mut task_b = task_for("first-owner", "agent:b", "bob", 2);
    store.write_task(&task_b).expect("write B");
    store
        .transition_task(&mut task_b, TaskState::Running { worker: liveness() })
        .expect("B Queued -> Running");
    let report_b = report_for(&task_b, "session-B", 500);
    store
        .write_report_and_transition_to_reported(&mut task_b, &report_b)
        .expect("write B report");

    let rows = store.list_latest_reports().expect("list");
    assert_eq!(rows.len(), 2, "one row per task with a report");

    // Ordered by task id ascending; assert the ordering without pinning the exact digests.
    let (first_task, first_report) = &rows[0];
    let (second_task, second_report) = &rows[1];
    assert!(
        first_task.id().as_str() < second_task.id().as_str(),
        "ascending task id order, got {} then {}",
        first_task.id().as_str(),
        second_task.id().as_str(),
    );
    assert_eq!(first_report.task_id, *first_task.id());
    assert_eq!(second_report.task_id, *second_task.id());

    // Each report round-trips its `session_id` so the join lined up each task with its
    // own report, not the other's.
    let (_, from_task_a) = rows
        .iter()
        .find(|(t, _)| t.id() == task_a.id())
        .expect("task A row");
    assert_eq!(from_task_a.session_id, "session-A");
    let (_, from_task_b) = rows
        .iter()
        .find(|(t, _)| t.id() == task_b.id())
        .expect("task B row");
    assert_eq!(from_task_b.session_id, "session-B");
    assert_eq!(from_task_b.cost_micros_usd, 500);
}

#[test]
fn list_latest_reports_omits_tasks_with_no_report() {
    let tmp = TempDir::new().expect("tmp");
    let store =
        EventStore::open(&tmp.path().join("events.sqlite3"), user("first-owner")).expect("open");

    // One Queued task.
    let queued = task_for("first-owner", "agent:q", "alice", 1);
    store.write_task(&queued).expect("write queued");

    // One Running task.
    let mut running = task_for("first-owner", "agent:r", "bob", 2);
    store.write_task(&running).expect("write running");
    store
        .transition_task(&mut running, TaskState::Running { worker: liveness() })
        .expect("Queued -> Running");

    // One Reported task with a report.
    let mut reported = task_for("first-owner", "agent:rep", "carol", 3);
    store.write_task(&reported).expect("write reported");
    store
        .transition_task(&mut reported, TaskState::Running { worker: liveness() })
        .expect("rep Queued -> Running");
    let report = report_for(&reported, "session-rep", 10);
    store
        .write_report_and_transition_to_reported(&mut reported, &report)
        .expect("write rep report");

    let rows = store.list_latest_reports().expect("list");
    assert_eq!(rows.len(), 1, "only the task with a report");
    assert_eq!(rows[0].0.id(), reported.id());
    assert_eq!(rows[0].1.session_id, "session-rep");
}

#[test]
fn latest_report_with_task_returns_matched_pair_or_none() {
    let tmp = TempDir::new().expect("tmp");
    let store =
        EventStore::open(&tmp.path().join("events.sqlite3"), user("first-owner")).expect("open");

    let mut task = task_for("first-owner", "agent:a", "alice", 1);
    store.write_task(&task).expect("write task");
    store
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("Queued -> Running");
    let report = report_for(&task, "session-A", 100);
    store
        .write_report_and_transition_to_reported(&mut task, &report)
        .expect("write report");

    let (got_task, got_report) = store
        .latest_report_with_task(task.id())
        .expect("ok")
        .expect("present");
    assert_eq!(got_task.id(), task.id());
    assert_eq!(got_report.session_id, "session-A");
    assert_eq!(got_report.task_id, *task.id());

    // Well-formed id with no report returns None, not an error.
    let missing = contributron_domain::task::TaskId::from_stored(
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_owned(),
    )
    .expect("digest shape");
    assert!(
        store
            .latest_report_with_task(&missing)
            .expect("ok")
            .is_none()
    );
}

#[test]
fn list_latest_reports_is_owner_scoped() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");

    // Owner A writes a reported task with a report.
    let store_a = EventStore::open(&path, user("first-owner")).expect("open A");
    let mut task = task_for("first-owner", "agent:a", "alice", 1);
    store_a.write_task(&task).expect("write A");
    store_a
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("Queued -> Running");
    let report = report_for(&task, "session-A", 100);
    store_a
        .write_report_and_transition_to_reported(&mut task, &report)
        .expect("write A report");

    // Owner B opens the same file and lists. Owner-scoped: nothing.
    let store_b = EventStore::open(&path, user("second-owner")).expect("open B");
    let rows = store_b.list_latest_reports().expect("list B");
    assert!(
        rows.is_empty(),
        "owner B must not see owner A's reports, got {rows:?}",
    );
}
