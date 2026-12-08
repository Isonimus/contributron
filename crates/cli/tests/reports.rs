//! Slice 0032: the `reports` subcommand surfaces persisted agent reports.
//!
//! Integration test: seeds a store via the library, then invokes the real binary with
//! `CARGO_BIN_EXE_contributron` and asserts over stdout and exit code.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::event::{EventId, PullRequestObservation};
use contributron_domain::pull_request::{
    AuthorLogin, Mergeable, ObservedPullRequest, PullRequestAuthor, PullRequestNumber,
};
use contributron_domain::report::{AgentReport, AuthMode, TokenUsage};
use contributron_domain::task::{
    Capability, CapabilitySet, RepositoryContext, Task, TaskDescription, TaskLimits, TaskState,
    WorkerLiveness,
};
use contributron_store::EventStore;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const BOOT_ID: &str = "f1f7cb0e-5a21-4d1b-9c0a-2d8e6b3f4a11";
const OWNER: &str = "local-operator";

fn event_id_for(author: &str, number: u64) -> EventId {
    PullRequestObservation::new(
        Attribution::local_operator(
            UserId::new(OWNER).expect("static"),
            WorkerId::new("cli").expect("static"),
        ),
        ObservedPullRequest::new(
            PullRequestNumber::new(number).expect("non-zero"),
            "hello",
            false,
            PullRequestAuthor::Account {
                login: AuthorLogin::new(author).expect("nonempty login"),
            },
            Mergeable::Unknown,
            vec![],
        ),
    )
    .event_id()
    .expect("event id")
}

fn task_for(agent: &str, author: &str, number: u64) -> Task {
    Task::queued(
        &event_id_for(author, number),
        Attribution {
            user: UserId::new(OWNER).expect("static"),
            worker: WorkerId::new("cli").expect("static"),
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

fn seed_reported(path: &Path, agent: &str, author: &str, number: u64, report: AgentReport) -> Task {
    let store = EventStore::open(path, UserId::new(OWNER).expect("static")).expect("open");
    let mut task = task_for(agent, author, number);
    store.write_task(&task).expect("write task");
    store
        .transition_task(&mut task, TaskState::Running { worker: liveness() })
        .expect("Queued -> Running");
    let report = AgentReport {
        task_id: task.id().clone(),
        attempt: task.attempt(),
        ..report
    };
    store
        .write_report_and_transition_to_reported(&mut task, &report)
        .expect("write report");
    task
}

fn sample_report() -> AgentReport {
    AgentReport {
        task_id: contributron_domain::task::TaskId::from_stored(
            "0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
        )
        .expect("digest shape"),
        attempt: contributron_domain::task::Attempt::from_stored(1).expect("nonzero"),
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
    }
}

#[test]
fn reports_lists_every_reported_task_with_its_report() {
    let tmp = TempDir::new().expect("tmp");
    let store_path = tmp.path().join("events.sqlite3");
    let task = seed_reported(&store_path, "agent:a", "alice", 1, sample_report());

    let out = Command::new(env!("CARGO_BIN_EXE_contributron"))
        .arg("reports")
        .arg("--store")
        .arg(&store_path)
        .output()
        .expect("the binary runs");
    assert!(
        out.status.success(),
        "reports failed: {}",
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8(out.stdout).expect("utf-8 stdout");

    // The task id, attempt, every column header and the specific values are present.
    assert!(stdout.contains(&format!("task {}", task.id().as_str())));
    assert!(stdout.contains("attempt: 1"));
    assert!(stdout.contains("state: reported"));
    assert!(stdout.contains("auth_mode: operator_session"));
    assert!(stdout.contains("stop_reason: end_turn"));
    assert!(stdout.contains("num_turns: 3"));
    assert!(stdout.contains("duration_ms: 12345"));
    assert!(stdout.contains("cost_micros_usd: 1234567"));
    assert!(
        stdout.contains("usage: input=100 output=200 cache_read=300 cache_create=400"),
        "stdout was: {stdout}",
    );
    assert!(stdout.contains("permission_denials: Bash, WebFetch(https://evil)"));
    assert!(stdout.contains("session_id: 283ad6c2-e0d6-4245-96b4-8e6001f31301"));
    assert!(stdout.contains("result: an answer the operator reads"));
}

#[test]
fn reports_with_task_id_prints_only_that_task_or_exits_nonzero() {
    let tmp = TempDir::new().expect("tmp");
    let store_path = tmp.path().join("events.sqlite3");
    let task_a = seed_reported(&store_path, "agent:a", "alice", 1, sample_report());
    let mut r_b = sample_report();
    r_b.session_id = "session-bob".to_owned();
    r_b.result_text = "bob's answer".to_owned();
    let task_b = seed_reported(&store_path, "agent:b", "bob", 2, r_b);

    // Known id: just that one.
    let out = Command::new(env!("CARGO_BIN_EXE_contributron"))
        .arg("reports")
        .arg("--store")
        .arg(&store_path)
        .arg("--task-id")
        .arg(task_a.id().as_str())
        .output()
        .expect("runs");
    assert!(
        out.status.success(),
        "a-run failed: {}",
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout_a = String::from_utf8(out.stdout).expect("utf-8");
    assert!(stdout_a.contains(&format!("task {}", task_a.id().as_str())));
    assert!(
        !stdout_a.contains(task_b.id().as_str()),
        "b's id leaked into a's output: {stdout_a}",
    );
    assert!(stdout_a.contains("result: an answer the operator reads"));

    // Unknown but well-formed id: non-zero exit, message names the id.
    let missing = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
    let out = Command::new(env!("CARGO_BIN_EXE_contributron"))
        .arg("reports")
        .arg("--store")
        .arg(&store_path)
        .arg("--task-id")
        .arg(missing)
        .output()
        .expect("runs");
    assert!(
        !out.status.success(),
        "an unknown task id must fail; stdout was: {}",
        String::from_utf8_lossy(&out.stdout),
    );
    let stderr = String::from_utf8(out.stderr).expect("utf-8");
    assert!(
        stderr.contains(missing),
        "stderr must name the id: {stderr}",
    );
}

#[test]
fn reports_preserve_newlines_and_sanitize_untrusted_characters() {
    let tmp = TempDir::new().expect("tmp");
    let store_path = tmp.path().join("events.sqlite3");
    let mut report = sample_report();
    report.result_text = "Summary:\n\n- fixed A\u{202E}evil\n- fixed B".to_owned();
    report.permission_denials = vec!["Bash\u{200B}".to_owned()];
    seed_reported(&store_path, "agent:a", "alice", 1, report);

    let out = Command::new(env!("CARGO_BIN_EXE_contributron"))
        .arg("reports")
        .arg("--store")
        .arg(&store_path)
        .output()
        .expect("runs");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    // The continuation lines are indented under `result:`, each separated by a real newline.
    assert!(
        stdout.contains("result: Summary:\n    \n    - fixed A\u{fffd}evil\n    - fixed B"),
        "preview did not preserve newlines: {stdout:?}",
    );
    // The denial name's zero-width space is neutralized.
    assert!(
        stdout.contains("permission_denials: Bash\u{fffd}"),
        "zero-width not sanitized in denial: {stdout:?}",
    );
}

#[test]
fn reports_prints_no_reports_yet_when_none_exist() {
    let tmp = TempDir::new().expect("tmp");
    let store_path = tmp.path().join("events.sqlite3");
    // Open the store once so the file exists with the schema, then close.
    drop(EventStore::open(&store_path, UserId::new(OWNER).expect("static")).expect("open"));

    let out = Command::new(env!("CARGO_BIN_EXE_contributron"))
        .arg("reports")
        .arg("--store")
        .arg(&store_path)
        .output()
        .expect("runs");
    assert!(
        out.status.success(),
        "reports failed on an empty store: {}",
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.stdout, b"no reports yet\n");
}
