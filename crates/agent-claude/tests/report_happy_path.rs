//! Scenario 1 of slice 0031: a successful invocation produces a report the operator can
//! read.
//!
//! The adapter is configured in `ApiKey` mode. The fake CLI reads the canned envelope the
//! test copies out of `tests/corpus/envelope_2026-12-07.json`: that envelope is the shape
//! the real CLI emitted on 2026-12-07, so a future CLI release whose envelope drops a
//! field or renames one fails this test rather than silently producing a wrong report.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty
)]

mod common;

use contributron_agent_claude::{AuthConfig, ClaudeAdapter, ClaudeConfig};
use contributron_domain::report::AuthMode;
use contributron_domain::task::TaskState;
use contributron_worker::execute::{DispatchConfig, dispatch_with_config};
use contributron_worker::liveness::ProcFs;

use common::{fake_cli_path, merge_env, prepare, task, write_canned_envelope};

#[test]
fn a_successful_invocation_produces_a_report_the_operator_can_read() {
    let fixture = prepare();
    let envelope =
        std::fs::read_to_string("tests/corpus/envelope_2026-12-07.json").expect("corpus envelope");
    let envelope_path = write_canned_envelope(&fixture.tmp, &envelope);

    // Token file lives outside the worktree: the fixture's worktree root is a sibling
    // directory, and the token sits directly in `tmp`.
    let token_path = fixture.tmp.path().join("token.txt");
    std::fs::write(&token_path, "sk-ant-test-key\n").expect("token persists");
    let home_scratch = fixture.tmp.path().join("home-scratch");
    std::fs::create_dir_all(&home_scratch).expect("home scratch");

    let adapter = ClaudeAdapter::configure(ClaudeConfig {
        claude_path: fake_cli_path(),
        worktree_root: fixture.repo.path().to_path_buf(),
        auth: AuthConfig::ApiKey {
            token_path,
            home_scratch,
        },
    })
    .expect("configure succeeds outside the worktree");
    assert_eq!(adapter.auth_mode(), AuthMode::ApiKey);

    let mut task_row = task(&fixture.repo, "happy", "reply with ok");
    fixture.store.write_task(&task_row).expect("row persisted");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(
        &invocation.env,
        &[
            ("FAKE_CLAUDE_MODE", "canned-envelope"),
            (
                "FAKE_CLAUDE_ENVELOPE_PATH",
                envelope_path.to_str().expect("path is utf8"),
            ),
        ],
    );
    let parser =
        |stdout: &[u8], id: &_, attempt| adapter.parse_envelope(stdout, id, attempt);
    let config = DispatchConfig {
        program: &invocation.program,
        args: &invocation.args,
        env: &env,
        stdin: Some(&invocation.stdin),
        parser: Some(&parser),
    };

    let proc_fs = ProcFs::host();
    let dispatched = dispatch_with_config(
        &fixture.store,
        &fixture.worktrees,
        &proc_fs,
        &mut task_row,
        &config,
    )
    .expect("dispatch returns");

    assert_eq!(dispatched.terminal_state, TaskState::Reported);

    let stored = fixture
        .store
        .latest_report_for_task(task_row.id())
        .expect("store read")
        .expect("one report row is present");
    assert_eq!(stored.task_id, *task_row.id());
    assert_eq!(stored.attempt, task_row.attempt());
    assert_eq!(stored.auth_mode, AuthMode::ApiKey);
    assert_eq!(stored.result_text, "ok");
    assert_eq!(
        stored.session_id,
        "a3b7f0e2-1c4d-4e8f-9a2b-5c7d8e9f0a1b"
    );
    assert_eq!(stored.num_turns, 1);
    assert_eq!(stored.duration_ms, 2847);
    assert_eq!(stored.cost_micros_usd, 418_770);
    assert_eq!(stored.usage.input, 6);
    assert_eq!(stored.usage.output, 6);
    assert_eq!(stored.usage.cache_read, 0);
    assert_eq!(stored.usage.cache_creation, 41_859);
    assert!(stored.permission_denials.is_empty());
    assert_eq!(stored.stop_reason, "end_turn");
    assert!(!stored.raw_envelope.is_empty());
}
