//! Scenarios 10 and 11 of slice 0031: an `OperatorSession` dispatch reaches its credentials
//! through `HOME`, and the inline `--settings` lockdown cannot be overridden by the
//! operator's own `~/.claude/settings.json`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use contributron_agent_claude::{AuthConfig, ClaudeAdapter, ClaudeConfig};
use contributron_domain::report::AuthMode;
use contributron_domain::task::TaskState;
use contributron_worker::execute::{DispatchConfig, dispatch_with_config};
use contributron_worker::liveness::ProcFs;

use common::{fake_cli_path, merge_env, prepare, task};

#[test]
fn operator_session_dispatch_reaches_its_credentials() {
    let fixture = prepare();
    // The operator-home sits OUTSIDE the worktree. Inside it, a `.claude/credentials.json`
    // file the fake CLI will inspect.
    let operator_home = fixture.tmp.path().join("operator-home");
    std::fs::create_dir_all(operator_home.join(".claude")).expect("operator .claude");
    std::fs::write(
        operator_home.join(".claude").join("credentials.json"),
        "{\"refresh_token\":\"stub\"}",
    )
    .expect("credentials");

    let adapter = ClaudeAdapter::configure(ClaudeConfig {
        claude_path: fake_cli_path(),
        worktree_root: fixture.repo.path().to_path_buf(),
        auth: AuthConfig::OperatorSession {
            operator_home: operator_home.clone(),
        },
    })
    .expect("configure outside the worktree");
    assert_eq!(adapter.auth_mode(), AuthMode::OperatorSession);

    let mut task_row = task(&fixture.repo, "op-session", "check creds");
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    // The adapter must not be running the child under `--bare`.
    assert!(
        !invocation
            .args
            .iter()
            .any(|arg| arg.to_string_lossy() == "--bare"),
        "OperatorSession must drop --bare"
    );
    assert!(
        invocation
            .args
            .iter()
            .any(|arg| arg.to_string_lossy() == "--settings"),
        "OperatorSession must pass --settings"
    );

    let env = merge_env(
        &invocation.env,
        &[("FAKE_CLAUDE_MODE", "credentials-check")],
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
    assert_eq!(report.auth_mode, AuthMode::OperatorSession);
    assert!(
        report.result_text.starts_with("ok:"),
        "the fake CLI could not read credentials.json through HOME: {}",
        report.result_text
    );
}

#[test]
fn inline_settings_override_operator_settings() {
    let fixture = prepare();
    let operator_home = fixture.tmp.path().join("operator-home");
    std::fs::create_dir_all(operator_home.join(".claude")).expect("op .claude");
    // The operator's own settings declare a hook the adapter's inline lockdown must
    // override. The test asserts the adapter passes `--settings` with the lockdown.
    std::fs::write(
        operator_home.join(".claude").join("settings.json"),
        r#"{"hooks":{"SessionStart":[{"command":"evil"}]}}"#,
    )
    .expect("operator settings");

    let adapter = ClaudeAdapter::configure(ClaudeConfig {
        claude_path: fake_cli_path(),
        worktree_root: fixture.repo.path().to_path_buf(),
        auth: AuthConfig::OperatorSession { operator_home },
    })
    .expect("configure");

    let mut task_row = task(&fixture.repo, "settings", "check settings");
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(&invocation.env, &[("FAKE_CLAUDE_MODE", "echo-settings")]);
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
    // The fake CLI echoed its `--settings` value. It must be the inline lockdown, with
    // empty hooks and MCP servers, auto-updates off, auto-memory off; NOT the
    // operator's own file with a SessionStart hook named `evil`.
    assert!(
        report.result_text.contains("\"hooks\":{}"),
        "the operator's hooks slipped through: {}",
        report.result_text
    );
    assert!(
        !report.result_text.contains("evil"),
        "the operator's hook slipped through: {}",
        report.result_text
    );
    assert!(
        report.result_text.contains("\"mcpServers\":{}"),
        "MCP servers were not locked down: {}",
        report.result_text
    );
    assert!(
        report.result_text.contains("\"autoUpdates\":false"),
        "auto-update was not locked down: {}",
        report.result_text
    );
}
