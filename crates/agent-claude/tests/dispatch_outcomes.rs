//! Failure-path scenarios 3, 4, 5, 9 of slice 0031: parse failure, non-zero exit, limit
//! breaches, and permission denials surfacing on the report row.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::time::Duration;

use contributron_agent_claude::{AuthConfig, ClaudeAdapter, ClaudeConfig};
use contributron_domain::report::AuthMode;
use contributron_domain::task::{BreachedLimit, FailureReason, TaskLimits, TaskState};
use contributron_worker::execute::{DispatchConfig, dispatch_with_config};
use contributron_worker::liveness::ProcFs;

use common::{fake_cli_path, merge_env, prepare, task, task_with_limits, write_canned_envelope};

fn configure_api_key(fixture: &common::Fixture) -> ClaudeAdapter {
    let token_path = fixture.tmp.path().join("token.txt");
    std::fs::write(&token_path, "sk-ant-test\n").expect("token");
    let home_scratch = fixture.tmp.path().join("home-scratch");
    std::fs::create_dir_all(&home_scratch).expect("home");
    ClaudeAdapter::configure(ClaudeConfig {
        claude_path: fake_cli_path(),
        worktree_root: fixture.repo.path().to_path_buf(),
        auth: AuthConfig::ApiKey {
            token_path,
            home_scratch,
        },
    })
    .expect("configure outside the worktree")
}

#[test]
fn a_parse_failure_is_failed_naming_the_parse_step() {
    let fixture = prepare();
    let adapter = configure_api_key(&fixture);
    let mut task_row = task(&fixture.repo, "parse-fail", "echo garbage");
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(&invocation.env, &[("FAKE_CLAUDE_MODE", "not-json")]);
    let parser = |stdout: &[u8], id: &_, attempt| adapter.parse_envelope(stdout, id, attempt);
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

    match dispatched.terminal_state {
        TaskState::Failed {
            reason:
                FailureReason::ReportParseFailed {
                    message,
                    raw_preview,
                },
        } => {
            assert!(
                message.contains("JSON") || message.contains("expected"),
                "{message}"
            );
            assert!(raw_preview.contains("not json"));
        }
        other => panic!("expected ReportParseFailed, got {other:?}"),
    }
    assert_eq!(dispatched.stdout, b"not json");
    assert!(
        fixture
            .store
            .latest_report_for_task(task_row.id())
            .expect("read")
            .is_none()
    );
}

#[test]
fn a_non_zero_exit_before_the_envelope_is_failed_carrying_the_code() {
    let fixture = prepare();
    let adapter = configure_api_key(&fixture);
    let mut task_row = task(&fixture.repo, "exit-2", "boom");
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(
        &invocation.env,
        &[
            ("FAKE_CLAUDE_MODE", "exit-nonzero"),
            ("FAKE_CLAUDE_EXIT_CODE", "2"),
        ],
    );
    let parser = |stdout: &[u8], id: &_, attempt| adapter.parse_envelope(stdout, id, attempt);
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

    assert_eq!(
        dispatched.terminal_state,
        TaskState::Failed {
            reason: FailureReason::ExitCode { code: 2 }
        }
    );
    assert!(
        fixture
            .store
            .latest_report_for_task(task_row.id())
            .expect("read")
            .is_none()
    );
}

#[test]
fn a_wall_clock_breach_still_binds_when_the_agent_is_claude() {
    let fixture = prepare();
    let adapter = configure_api_key(&fixture);
    let limits = TaskLimits::new(1, 65_536).expect("limits");
    let mut task_row = task_with_limits(&fixture.repo, "sleep", "wait", limits);
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(
        &invocation.env,
        &[
            ("FAKE_CLAUDE_MODE", "sleep"),
            ("FAKE_CLAUDE_SLEEP_MS", "5000"),
        ],
    );
    let parser = |stdout: &[u8], id: &_, attempt| adapter.parse_envelope(stdout, id, attempt);
    let config = DispatchConfig {
        program: &invocation.program,
        args: &invocation.args,
        env: &env,
        stdin: Some(&invocation.stdin),
        parser: Some(&parser),
    };
    let proc_fs = ProcFs::host();
    let start = std::time::Instant::now();
    let dispatched = dispatch_with_config(
        &fixture.store,
        &fixture.worktrees,
        &proc_fs,
        &mut task_row,
        &config,
    )
    .expect("dispatch returns");
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "the wall-clock limit did not bind"
    );
    assert_eq!(
        dispatched.terminal_state,
        TaskState::Failed {
            reason: FailureReason::LimitBreached {
                limit: BreachedLimit::WallClock
            }
        }
    );
    assert!(
        fixture
            .store
            .latest_report_for_task(task_row.id())
            .expect("read")
            .is_none()
    );
}

#[test]
fn an_output_cap_breach_takes_precedence_over_the_wall_clock() {
    let fixture = prepare();
    let adapter = configure_api_key(&fixture);
    let limits = TaskLimits::new(10, 256).expect("limits");
    let mut task_row = task_with_limits(&fixture.repo, "spam", "noise", limits);
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(&invocation.env, &[("FAKE_CLAUDE_MODE", "spam")]);
    let parser = |stdout: &[u8], id: &_, attempt| adapter.parse_envelope(stdout, id, attempt);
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
    assert_eq!(
        dispatched.terminal_state,
        TaskState::Failed {
            reason: FailureReason::LimitBreached {
                limit: BreachedLimit::OutputBytes
            }
        }
    );
}

#[test]
fn a_permission_denial_reaches_the_report_row() {
    let fixture = prepare();
    let adapter = configure_api_key(&fixture);
    let envelope_path = write_canned_envelope(
        &fixture.tmp,
        r#"{"result":"ok","session_id":"s","num_turns":1,"duration_ms":10,"total_cost_usd":0.0,"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},"permission_denials":[{"tool_name":"Bash","reason":"not granted"}],"stop_reason":"end_turn"}"#,
    );
    let mut task_row = task(&fixture.repo, "denial", "try bash");
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(
        &invocation.env,
        &[
            ("FAKE_CLAUDE_MODE", "canned-envelope"),
            (
                "FAKE_CLAUDE_ENVELOPE_PATH",
                envelope_path.to_str().expect("utf8"),
            ),
        ],
    );
    let parser = |stdout: &[u8], id: &_, attempt| adapter.parse_envelope(stdout, id, attempt);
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

    let report = fixture
        .store
        .latest_report_for_task(task_row.id())
        .expect("read")
        .expect("one row");
    assert_eq!(report.auth_mode, AuthMode::ApiKey);
    assert_eq!(report.permission_denials, vec!["Bash".to_owned()]);
}
