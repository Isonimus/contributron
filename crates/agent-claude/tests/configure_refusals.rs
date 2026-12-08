//! Scenario 8 of slice 0031: configure refuses a secret-bearing path whose canonical
//! location lies under the worktree root, symmetrically across both auth modes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use contributron_agent_claude::{AuthConfig, ClaudeAdapter, ClaudeConfig, ConfigureError};

use common::{fake_cli_path, prepare};

#[test]
fn an_api_key_token_inside_the_worktree_is_refused() {
    let fixture = prepare();
    // The token file sits inside the worktree root: a child running in the worktree
    // could read it. Invariant 10 forbids this.
    let token_path = fixture.repo.path().join("token.txt");
    std::fs::write(&token_path, "sk-ant-leak").expect("token");
    let home_scratch = fixture.tmp.path().join("home-scratch");
    std::fs::create_dir_all(&home_scratch).expect("home");

    let result = ClaudeAdapter::configure(ClaudeConfig {
        claude_path: fake_cli_path(),
        worktree_root: fixture.repo.path().to_path_buf(),
        auth: AuthConfig::ApiKey {
            token_path: token_path.clone(),
            home_scratch,
        },
    });
    match result {
        Err(ConfigureError::TokenInWorktree { .. }) => {}
        other => panic!("expected TokenInWorktree, got {other:?}"),
    }
}

#[test]
fn an_operator_session_home_inside_the_worktree_is_refused() {
    let fixture = prepare();
    let operator_home = fixture.repo.path().join("op-home");
    std::fs::create_dir_all(operator_home.join(".claude")).expect("op home");

    let result = ClaudeAdapter::configure(ClaudeConfig {
        claude_path: fake_cli_path(),
        worktree_root: fixture.repo.path().to_path_buf(),
        auth: AuthConfig::OperatorSession { operator_home },
    });
    match result {
        Err(ConfigureError::OperatorHomeInWorktree { .. }) => {}
        other => panic!("expected OperatorHomeInWorktree, got {other:?}"),
    }
}

#[test]
fn a_non_absolute_claude_path_is_refused() {
    let fixture = prepare();
    let token_path = fixture.tmp.path().join("token.txt");
    std::fs::write(&token_path, "sk-ant").expect("token");
    let result = ClaudeAdapter::configure(ClaudeConfig {
        claude_path: std::path::PathBuf::from("claude"),
        worktree_root: fixture.repo.path().to_path_buf(),
        auth: AuthConfig::ApiKey {
            token_path,
            home_scratch: fixture.tmp.path().join("home"),
        },
    });
    match result {
        Err(ConfigureError::ClaudePathNotAbsolute(_)) => {}
        other => panic!("expected ClaudePathNotAbsolute, got {other:?}"),
    }
}

#[test]
fn a_blank_token_file_is_refused() {
    let fixture = prepare();
    let token_path = fixture.tmp.path().join("blank.txt");
    std::fs::write(&token_path, "   \n").expect("token");
    let result = ClaudeAdapter::configure(ClaudeConfig {
        claude_path: fake_cli_path(),
        worktree_root: fixture.repo.path().to_path_buf(),
        auth: AuthConfig::ApiKey {
            token_path: token_path.clone(),
            home_scratch: fixture.tmp.path().join("home"),
        },
    });
    match result {
        Err(ConfigureError::BlankToken { .. }) => {}
        other => panic!("expected BlankToken, got {other:?}"),
    }
}
