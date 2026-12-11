//! Slice 0034: `record_approval_request` inserts a pending row, `latest_approval_for_task`
//! reads it back, writes are idempotent by content hash, owner scoping holds, and a fresh
//! file lands at `user_version = 6` that survives a reopen.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{observation, user};
use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::approval::{ApprovalRequest, ApprovalState, Proposal};
use contributron_domain::event::EventId;
use contributron_domain::pull_request::PullRequestNumber;
use contributron_domain::task::{
    Capability, CapabilitySet, RepositoryContext, Task, TaskDescription, TaskId, TaskLimits,
};
use contributron_store::EventStore;
use rusqlite::Connection;
use tempfile::TempDir;

fn event_id_for(owner: &str, author: &str, number: u64) -> EventId {
    observation(owner, author, number, "title")
        .event_id()
        .expect("event id")
}

fn attribution_for(owner: &str, agent: &str) -> Attribution {
    Attribution {
        user: UserId::new(owner).expect("test user"),
        worker: WorkerId::new("cli").expect("static test id"),
        agent: ExecutingAgent::Agent {
            id: AgentId::new(agent).expect("test agent"),
        },
    }
}

fn task_for(owner: &str, agent: &str, author: &str, number: u64) -> Task {
    Task::queued(
        &event_id_for(owner, author, number),
        attribution_for(owner, agent),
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

fn pending_approval(task: &Task, owner: &str, agent: &str, payload: &[u8]) -> ApprovalRequest {
    let proposal = Proposal::new(payload.to_vec()).expect("non-empty");
    ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        proposal,
        "2026-12-08T10:00:00Z".to_owned(),
        attribution_for(owner, agent),
    )
}

#[test]
fn records_and_reads_back_pending() {
    let tmp = TempDir::new().expect("tmp");
    let store =
        EventStore::open(&tmp.path().join("events.sqlite3"), user("first-owner")).expect("open");

    let task = task_for("first-owner", "agent:a", "alice", 1);
    let approval = pending_approval(&task, "first-owner", "agent:a", b"prepared commit");

    let written = store
        .record_approval_request(&approval)
        .expect("write pending");
    assert_eq!(written.id(), approval.id());

    let read_back = store
        .latest_approval_for_task(task.id())
        .expect("ok")
        .expect("one row present");
    assert_eq!(read_back.id(), approval.id());
    assert_eq!(read_back.task_id(), task.id());
    assert_eq!(read_back.attempt(), task.attempt());
    assert_eq!(read_back.state(), &ApprovalState::Pending);
    assert_eq!(read_back.created_at(), "2026-12-08T10:00:00Z");
    // Invariant 6: the three identities are all named.
    assert_eq!(read_back.attribution().user.as_str(), "first-owner");
    assert_eq!(read_back.attribution().worker.as_str(), "cli");
    match &read_back.attribution().agent {
        ExecutingAgent::Agent { id } => assert_eq!(id.as_str(), "agent:a"),
        ExecutingAgent::NoAgent => panic!("invariant 6: approval must name an agent"),
    }
    assert_eq!(read_back.proposal().bytes(), b"prepared commit");
}

#[test]
fn second_write_is_idempotent_and_preserves_created_at() {
    let tmp = TempDir::new().expect("tmp");
    let store =
        EventStore::open(&tmp.path().join("events.sqlite3"), user("first-owner")).expect("open");

    let task = task_for("first-owner", "agent:a", "alice", 1);
    let first = pending_approval(&task, "first-owner", "agent:a", b"same bytes");
    store.record_approval_request(&first).expect("first write");

    // A second ApprovalRequest with the same proposal under the same task attempt; its
    // id matches `first.id()`, and its `created_at` is later. The write must return the
    // existing row, whose `created_at` is still the original.
    let second = ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        Proposal::new(b"same bytes".to_vec()).expect("non-empty"),
        "2026-12-08T11:00:00Z".to_owned(),
        attribution_for("first-owner", "agent:a"),
    );
    assert_eq!(second.id(), first.id());

    let returned = store
        .record_approval_request(&second)
        .expect("second write");
    assert_eq!(
        returned.created_at(),
        "2026-12-08T10:00:00Z",
        "the first write's created_at must be preserved",
    );

    // And still exactly one row.
    let latest = store
        .latest_approval_for_task(task.id())
        .expect("ok")
        .expect("present");
    assert_eq!(latest.created_at(), "2026-12-08T10:00:00Z");
}

#[test]
fn owner_scoped() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");

    // Owner A writes an approval.
    let store_a = EventStore::open(&path, user("first-owner")).expect("open A");
    let task = task_for("first-owner", "agent:a", "alice", 1);
    let approval = pending_approval(&task, "first-owner", "agent:a", b"prepared");
    store_a.record_approval_request(&approval).expect("write A");

    // Owner B opens the same file. Owner-scoped: nothing visible.
    let store_b = EventStore::open(&path, user("second-owner")).expect("open B");
    let missing = store_b.latest_approval_for_task(task.id()).expect("ok");
    assert!(
        missing.is_none(),
        "owner B must not see owner A's approval, got {missing:?}",
    );
}

#[test]
fn migration_lands_at_user_version_six() {
    let tmp = TempDir::new().expect("tmp");
    let path = tmp.path().join("events.sqlite3");

    // First open creates the schema.
    {
        let _store = EventStore::open(&path, user("first-owner")).expect("open");
    }

    // Read user_version directly and verify the approval tables exist.
    let raw = Connection::open(&path).expect("open raw");
    let version: i32 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read version");
    assert_eq!(version, 6, "fresh schema lands at user_version = 6");

    let approvals_count: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='approvals'",
            [],
            |row| row.get(0),
        )
        .expect("count approvals table");
    assert_eq!(approvals_count, 1, "approvals table exists");

    let transitions_count: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type='table' AND name='approval_transitions'",
            [],
            |row| row.get(0),
        )
        .expect("count approval_transitions table");
    assert_eq!(transitions_count, 1, "approval_transitions table exists");

    // Reopening must succeed without re-running migrations; user_version stays at 6.
    drop(raw);
    {
        let _store = EventStore::open(&path, user("first-owner")).expect("reopen");
    }
    let raw = Connection::open(&path).expect("open raw");
    let version_after: i32 = raw
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read version after reopen");
    assert_eq!(version_after, 6);
}

#[test]
fn latest_approval_for_task_returns_none_for_a_task_with_no_approval() {
    let tmp = TempDir::new().expect("tmp");
    let store =
        EventStore::open(&tmp.path().join("events.sqlite3"), user("first-owner")).expect("open");
    let missing = TaskId::from_stored(
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_owned(),
    )
    .expect("digest shape");
    assert!(
        store
            .latest_approval_for_task(&missing)
            .expect("ok")
            .is_none()
    );
}

/// Finding 2 of the 2026-12-09 adversarial review: `ApprovalSnapshot` is public, so a
/// caller can rehydrate an approval already in a terminal state and hand it to the
/// Pending-only writer. Standing invariant 15's single-writer rule is `pending (LEDGER)`
/// until the first decide slice, so the store boundary refuses rather than silently
/// landing a terminal row with no matching `approval_transitions` entry.
#[test]
fn record_refuses_an_approval_already_in_a_terminal_state() {
    use contributron_domain::approval::ApprovalSnapshot;
    use contributron_store::StoreError;

    let tmp = TempDir::new().expect("tmp");
    let store =
        EventStore::open(&tmp.path().join("events.sqlite3"), user("first-owner")).expect("open");
    let task = task_for("first-owner", "agent:a", "alice", 1);
    let pending = pending_approval(&task, "first-owner", "agent:a", b"prepared");

    let snapshot = ApprovalSnapshot {
        state: ApprovalState::Approved {
            operator: UserId::new("first-owner").expect("test user"),
            decided_at: "2026-12-09T10:00:00Z".to_owned(),
        },
        ..pending.snapshot()
    };
    let approved = ApprovalRequest::rehydrate(snapshot).expect("identity and digest match");

    let refused = store.record_approval_request(&approved);
    match refused {
        Err(StoreError::ApprovalNotPending { state }) => assert_eq!(state, "approved"),
        other => panic!("expected ApprovalNotPending, got {other:?}"),
    }
    assert!(
        store
            .latest_approval_for_task(task.id())
            .expect("ok")
            .is_none(),
        "the refused write must not land a row"
    );
}
