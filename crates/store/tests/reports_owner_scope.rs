//! Scenario 2 of slice 0031: the reports table is owner-scoped like every other table.
//!
//! Two owners open the same SQLite file through two [`EventStore`] handles; the first
//! writes a report for a task it owns, the second reads for that same `task_id` and gets
//! `None`. This is invariant 7 moving from review-only to a wired check for `reports`.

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

fn event_id() -> EventId {
    observation("first-owner", "alice", 7, "hello")
        .event_id()
        .expect("event id")
}

fn task_for(owner: &str, agent: &str) -> Task {
    Task::queued(
        &event_id(),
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
            PullRequestNumber::new(7).expect("non-zero"),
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

#[test]
fn one_owners_report_is_invisible_to_a_different_owner_reading_the_same_task_id() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");

    // Owner A writes a queued task, moves it to Running, then writes the report and
    // transitions to Reported.
    let store_a = EventStore::open(&path, user("first-owner")).expect("store A opens");
    let mut task = task_for("first-owner", "agent:investigator");
    store_a.write_task(&task).expect("write task");
    store_a
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("Queued -> Running");

    let report = AgentReport {
        task_id: task.id().clone(),
        attempt: task.attempt(),
        auth_mode: AuthMode::ApiKey,
        result_text: "ok".to_owned(),
        session_id: "session-A".to_owned(),
        num_turns: 1,
        duration_ms: 1_892,
        cost_micros_usd: 418_770,
        usage: TokenUsage {
            input: 6,
            output: 6,
            cache_read: 0,
            cache_creation: 41_859,
        },
        permission_denials: vec![],
        stop_reason: "end_turn".to_owned(),
        raw_envelope: r#"{"is_error":false,"result":"ok"}"#.to_owned(),
    };
    store_a
        .write_report_and_transition_to_reported(&mut task, &report)
        .expect("write report and transition");

    // Owner A reads its own report back for the sanity of the write.
    let read_a = store_a
        .latest_report_for_task(task.id())
        .expect("read A")
        .expect("A's report is there");
    assert_eq!(read_a.session_id, "session-A");
    assert_eq!(read_a.auth_mode, AuthMode::ApiKey);
    assert_eq!(read_a.cost_micros_usd, 418_770);
    assert_eq!(read_a.usage.cache_creation, 41_859);

    // Owner B opens the same file and reads for the same task id. Owner-scoped: nothing.
    let store_b = EventStore::open(&path, user("second-owner")).expect("store B opens");
    let read_b = store_b
        .latest_report_for_task(task.id())
        .expect("read B is not an error");
    assert!(
        read_b.is_none(),
        "owner B must not see owner A's report for the same task id, got {read_b:?}",
    );
}

#[test]
fn a_report_round_trips_every_field_through_the_store() {
    let tmp = TempDir::new().expect("tmp");
    let store =
        EventStore::open(&tmp.path().join("events.sqlite3"), user("first-owner")).expect("open");
    let mut task = task_for("first-owner", "agent:investigator");
    store.write_task(&task).expect("write task");
    store
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("Queued -> Running");

    let original = AgentReport {
        task_id: task.id().clone(),
        attempt: task.attempt(),
        auth_mode: AuthMode::OperatorSession,
        result_text: "an answer the operator reads".to_owned(),
        session_id: "283ad6c2-e0d6-4245-96b4-8e6001f31301".to_owned(),
        num_turns: 3,
        duration_ms: 12_345,
        cost_micros_usd: 1_234_567,
        usage: TokenUsage {
            input: 100,
            output: 200,
            cache_read: 300,
            cache_creation: 400,
        },
        permission_denials: vec!["Bash".to_owned(), "WebFetch(https://evil)".to_owned()],
        stop_reason: "end_turn".to_owned(),
        raw_envelope: "{\"result\":\"an answer the operator reads\"}".to_owned(),
    };
    store
        .write_report_and_transition_to_reported(&mut task, &original)
        .expect("write");

    let round = store
        .latest_report_for_task(task.id())
        .expect("read")
        .expect("present");

    // Field by field so a failure names the column.
    assert_eq!(round.task_id, original.task_id);
    assert_eq!(round.attempt, original.attempt);
    assert_eq!(round.auth_mode, original.auth_mode);
    assert_eq!(round.result_text, original.result_text);
    assert_eq!(round.session_id, original.session_id);
    assert_eq!(round.num_turns, original.num_turns);
    assert_eq!(round.duration_ms, original.duration_ms);
    assert_eq!(round.cost_micros_usd, original.cost_micros_usd);
    assert_eq!(round.usage, original.usage);
    assert_eq!(round.permission_denials, original.permission_denials);
    assert_eq!(round.stop_reason, original.stop_reason);
    assert_eq!(round.raw_envelope, original.raw_envelope);
}
