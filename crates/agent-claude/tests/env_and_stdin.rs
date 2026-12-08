//! Scenarios 6 and 7 of slice 0031: the controlled env is an allow-list, and the prompt
//! is delivered on stdin rather than argv.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeSet;

use contributron_agent_claude::{AuthConfig, ClaudeAdapter, ClaudeConfig};
use contributron_domain::task::{Task, TaskDescription, TaskState};
use contributron_worker::execute::{DispatchConfig, dispatch_with_config};
use contributron_worker::liveness::ProcFs;

use common::{fake_cli_path, merge_env, prepare, task};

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
fn the_controlled_env_is_an_allow_list_not_an_inheritance() {
    let fixture = prepare();
    let adapter = configure_api_key(&fixture);
    // Cargo always sets `CARGO_PKG_NAME` in a test process's environment; it is not in
    // the adapter's allow-list, so if the child reports it the env has leaked. Using a
    // cargo-provided variable avoids a `std::env::set_var` call, which edition 2024
    // marks `unsafe` and the workspace's `unsafe_code = forbid` refuses.
    assert!(
        std::env::var_os("CARGO_PKG_NAME").is_some(),
        "cargo sets this"
    );

    let mut task_row = task(&fixture.repo, "env", "report env");
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(&invocation.env, &[("FAKE_CLAUDE_MODE", "echo-env")]);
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
    let names_in_child: BTreeSet<String> = report
        .result_text
        .lines()
        .filter_map(|line| line.split_once('=').map(|(k, _)| k.to_owned()))
        .collect();
    // The child must see exactly the names the adapter put in `env`, plus the test's
    // own FAKE_CLAUDE_* additions. CONTRIBUTRON_LEAK_TEST is the invariant: it is set on
    // the parent and must not have crossed into the child.
    assert!(
        !names_in_child.contains("CARGO_PKG_NAME"),
        "the parent env leaked into the child: {names_in_child:?}"
    );
    assert!(names_in_child.contains("ANTHROPIC_API_KEY"));
    assert!(names_in_child.contains("HOME"));
    assert!(names_in_child.contains("PATH"));
}

#[test]
fn the_prompt_is_delivered_on_stdin_not_on_argv() {
    let fixture = prepare();
    let adapter = configure_api_key(&fixture);
    // A description well past any plausible ARG_MAX. The adapter must still succeed:
    // the description goes on stdin, so argv stays under ARG_MAX regardless of size.
    let huge: String = "payload-chunk-".repeat(100_000);
    let description = TaskDescription::new(huge.clone()).expect("non-blank");
    // Reuse the fixture builder's helper surface via `task`, then overwrite the
    // description by rebuilding the task with a larger body. The test only needs the
    // invocation builder to honour the description, which it reads from `task.description()`.
    let mut task_row = Task::queued(
        &common::event_id("huge-prompt"),
        contributron_domain::actor::Attribution {
            user: contributron_domain::actor::UserId::new("owner").expect("user"),
            worker: contributron_domain::actor::WorkerId::new("cli").expect("worker"),
            agent: contributron_domain::actor::ExecutingAgent::Agent {
                id: contributron_domain::actor::AgentId::new("claude-code").expect("agent"),
            },
        },
        description,
        contributron_domain::task::RepositoryContext::new(
            "octo-org",
            "project",
            contributron_domain::pull_request::PullRequestNumber::new(7).expect("seven"),
            fixture.repo.head_sha(),
        )
        .expect("ctx"),
        contributron_domain::task::CapabilitySet::new([
            contributron_domain::task::Capability::ReadWorktree,
        ]),
        contributron_domain::task::TaskLimits::new(60, 10_000_000).expect("limits"),
    )
    .expect("task");
    fixture.store.write_task(&task_row).expect("row");

    let invocation = adapter.invocation(&task_row);
    let env = merge_env(&invocation.env, &[("FAKE_CLAUDE_MODE", "echo-stdin")]);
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
    assert_eq!(report.result_text, huge, "stdin did not round-trip");
}
