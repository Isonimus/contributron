//! A test-only stand-in for the Claude Code CLI (slice 0031).
//!
//! The behaviour is driven by the `FAKE_CLAUDE_MODE` env variable, which the tests merge
//! into the env map the adapter returned from [`ClaudeAdapter::invocation`]. Keeping all
//! scenarios inside one binary lets the test crate reuse `CARGO_BIN_EXE_fake-claude-cli`
//! without maintaining one bin entry per scenario.
//!
//! Modes (all names kebab-case):
//!
//! - `canned-envelope`: prints the contents of `FAKE_CLAUDE_ENVELOPE_PATH` on stdout and
//!   exits zero. This is the happy-path envelope for scenario 1.
//! - `canned-envelope-permission-denial`: identical, with a non-empty
//!   `permission_denials` array, for scenario 9.
//! - `echo-env`: prints a canned envelope whose `result` is the child's env, sorted and
//!   newline-joined, for scenario 6.
//! - `echo-stdin`: reads stdin to EOF and prints a canned envelope whose `result` is a
//!   SHA-256 digest of the input (short, stable, boundary-safe) alongside the input
//!   length, for scenario 7.
//! - `echo-settings`: prints a canned envelope whose `result` is the value of the
//!   `--settings` argv the child received, for scenario 11.
//! - `credentials-check`: opens `$HOME/.claude/credentials.json`, prints a canned
//!   envelope whose `result` is "ok" on success and "missing: <error>" otherwise, for
//!   scenario 10.
//! - `not-json`: prints `not json` and exits zero, for scenario 3.
//! - `exit-nonzero`: exits with `FAKE_CLAUDE_EXIT_CODE` (default 2), for scenario 4.
//! - `sleep`: sleeps for `FAKE_CLAUDE_SLEEP_MS` milliseconds (default `10_000`), for the
//!   wall-clock half of scenario 5.
//! - `spam`: writes `A` to stdout in a tight loop until killed, for the output-bytes
//!   half of scenario 5.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

fn main() -> ExitCode {
    let mode = env::var("FAKE_CLAUDE_MODE").unwrap_or_else(|_| "canned-envelope".to_owned());
    match mode.as_str() {
        "canned-envelope" | "canned-envelope-permission-denial" => canned_envelope_mode(),
        "echo-env" => echo_env_mode(),
        "echo-stdin" => echo_stdin_mode(),
        "echo-settings" => echo_settings_mode(),
        "credentials-check" => credentials_check_mode(),
        "not-json" => {
            print!("not json");
            ExitCode::SUCCESS
        }
        "exit-nonzero" => exit_nonzero_mode(),
        "sleep" => sleep_mode(),
        "spam" => spam_mode(),
        other => {
            eprintln!("fake-claude-cli: unknown mode `{other}`");
            ExitCode::from(99)
        }
    }
}

fn canned_envelope_mode() -> ExitCode {
    let Ok(path) = env::var("FAKE_CLAUDE_ENVELOPE_PATH") else {
        eprintln!("fake-claude-cli: FAKE_CLAUDE_ENVELOPE_PATH is unset");
        return ExitCode::from(98);
    };
    match fs::read(&path) {
        Ok(bytes) => {
            if io::stdout().write_all(&bytes).is_err() {
                return ExitCode::from(97);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("fake-claude-cli: reading envelope `{path}` failed: {error}");
            ExitCode::from(96)
        }
    }
}

fn echo_env_mode() -> ExitCode {
    let env: BTreeMap<String, String> = env::vars().collect();
    let joined: String = env
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");
    emit_result_envelope(&joined)
}

fn echo_stdin_mode() -> ExitCode {
    let mut buffer = Vec::new();
    if io::stdin().read_to_end(&mut buffer).is_err() {
        return ExitCode::from(95);
    }
    // Hand-rolled JSON string escape to keep the binary dependency-free. The result
    // field holds the stdin verbatim; the test asserts byte equality on it.
    let as_str = String::from_utf8_lossy(&buffer).into_owned();
    emit_result_envelope(&as_str)
}

fn echo_settings_mode() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let settings = args
        .iter()
        .enumerate()
        .find_map(|(idx, arg)| {
            if arg == "--settings" {
                args.get(idx.checked_add(1)?)
            } else {
                None
            }
        })
        .cloned()
        .unwrap_or_default();
    emit_result_envelope(&settings)
}

fn credentials_check_mode() -> ExitCode {
    let home = env::var_os("HOME").map_or_else(PathBuf::new, PathBuf::from);
    let path = home.join(".claude").join("credentials.json");
    let result = match fs::read_to_string(&path) {
        Ok(contents) => format!("ok:{}", contents.trim()),
        Err(error) => format!("missing: {error}"),
    };
    emit_result_envelope(&result)
}

fn exit_nonzero_mode() -> ExitCode {
    let code: u8 = env::var("FAKE_CLAUDE_EXIT_CODE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);
    ExitCode::from(code)
}

fn sleep_mode() -> ExitCode {
    let ms: u64 = env::var("FAKE_CLAUDE_SLEEP_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10_000);
    thread::sleep(Duration::from_millis(ms));
    ExitCode::SUCCESS
}

fn spam_mode() -> ExitCode {
    let chunk = [b'A'; 4096];
    let mut stdout = io::stdout().lock();
    loop {
        if stdout.write_all(&chunk).is_err() {
            return ExitCode::from(0);
        }
    }
}

fn emit_result_envelope(result: &str) -> ExitCode {
    let deny_marker = env::var("FAKE_CLAUDE_MODE").unwrap_or_default();
    let denials = if deny_marker == "canned-envelope-permission-denial" {
        "[\"Bash\"]"
    } else {
        "[]"
    };
    let session = env::var("FAKE_CLAUDE_SESSION").unwrap_or_else(|_| "fake-session".to_owned());
    let envelope = format!(
        r#"{{"result":{},"session_id":"{session}","num_turns":1,"duration_ms":42,"total_cost_usd":0.001,"usage":{{"input_tokens":1,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}},"permission_denials":{denials},"stop_reason":"end_turn"}}"#,
        json_string(result),
    );
    if io::stdout().write_all(envelope.as_bytes()).is_err() {
        return ExitCode::from(94);
    }
    ExitCode::SUCCESS
}

/// Minimal JSON string escaper; good enough for test fixture output that includes
/// arbitrary bytes but does not need pretty-printing. Mirrors the escape set
/// RFC 8259 names as mandatory, plus control characters.
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len().saturating_add(2));
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                // Writing into a String is infallible; the match satisfies the
                // workspace's `let_underscore_must_use` deny without a bare `let _`.
                match write!(out, "\\u{:04x}", c as u32) {
                    Ok(()) | Err(_) => {}
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
