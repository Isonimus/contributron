//! The Claude Code CLI adapter (slice 0031).
//!
//! Turns a [`Task`] into a bounded subprocess invocation and the subprocess's JSON envelope
//! into a provider-neutral [`AgentReport`]. The adapter holds no HTTP code: the CLI does
//! the talking. The crate depends on `contributron-worker` only on its types; the
//! dependency arrow goes worker -> adapter -> domain, not the other way (slice 0031).
//!
//! Two auth modes are supported, by two distinct invocations rather than one with a
//! swapped env variable (the CLI's own `--bare` flag is incompatible with OAuth):
//!
//! - [`AuthMode::ApiKey`] adds `--bare` to the argv and passes `ANTHROPIC_API_KEY` through
//!   a controlled env, with a scratch `HOME` under the worktree the adapter was configured
//!   for.
//! - [`AuthMode::OperatorSession`] drops `--bare`, points `HOME` at the operator's real
//!   home, and passes `--settings <inline-json>` whose contents re-assert the hardening
//!   `--bare` would have given for free. The operator's `~/.claude/settings.json` cannot
//!   override an inline `--settings` passed on the argv (scenario 11).
//!
//! Standing invariant 10 is enforced at configure time against the credential source in
//! each mode: a `token_path` (`ApiKey`) or `operator_home` (`OperatorSession`) whose
//! canonical path lies under the worktree root is refused, because a secret a child
//! about to run in the worktree can read is a secret the child has.
//!
//! The `ApiKey` mode's `home_scratch` directory is deliberately *not* subject to that
//! refusal: slice 0031's design places it inside the worktree so it is swept with the
//! worktree on release. The CLI runs under `--bare` in this mode, which the vendor
//! documents as not writing credentials or cached tokens to `$HOME`; the adapter trusts
//! that contract and does not re-validate it. If a future CLI release relaxed `--bare`
//! to write anything derived from `ANTHROPIC_API_KEY` under `$HOME`, the guarantee
//! this comment makes would break and the LEDGER item "verify `home_scratch` stays
//! empty of secrets" picks that up.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use contributron_domain::report::{AgentReport, AuthMode, TokenUsage, preview_raw};
use contributron_domain::task::{Attempt, Task, TaskId};
use contributron_worker::execute::{ParseFailure, ParseOutcome};
use serde::Deserialize;

/// A redacted wrapper around an Anthropic API key.
///
/// [`Debug`] prints `AnthropicKey(<redacted>)` so a stray log line cannot leak the key.
/// There is deliberately no [`std::fmt::Display`]: a user of this type that wants the raw
/// bytes must pass the value to [`ClaudeAdapter`], which is the one place the bytes are
/// read (slice 0031).
pub struct AnthropicKey(String);

impl AnthropicKey {
    /// Wraps a key value.
    ///
    /// # Errors
    ///
    /// Returns [`BlankKey`] if `value` is empty or whitespace. An empty `ANTHROPIC_API_KEY`
    /// is a configuration bug the CLI would surface late (as an auth failure deep into a
    /// dispatch); surfacing it at configure time keeps the diagnosis near the mistake.
    pub fn new(value: impl Into<String>) -> Result<Self, BlankKey> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(BlankKey);
        }
        Ok(Self(value))
    }

    /// The raw key bytes. Visible only inside this crate so a stray call-site cannot leak.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AnthropicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AnthropicKey(<redacted>)")
    }
}

/// An Anthropic key value was blank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the Anthropic API key must not be empty")]
pub struct BlankKey;

/// The adapter configuration a caller hands to [`ClaudeAdapter::configure`].
///
/// A plain struct rather than a builder: the three fields are the three things a
/// configuration must name, and a builder here would be scaffolding without a user.
#[derive(Debug)]
pub struct ClaudeConfig {
    /// Absolute path to the `claude` binary. The adapter does not consult `PATH`.
    pub claude_path: PathBuf,
    /// The worktree root this adapter will dispatch under. Invariant 10 is checked
    /// against this root at configure time.
    pub worktree_root: PathBuf,
    /// Which auth path to use.
    pub auth: AuthConfig,
}

/// Auth-mode-specific configuration.
#[derive(Debug)]
pub enum AuthConfig {
    /// Read `ANTHROPIC_API_KEY` from `token_path` at configure time, and point `HOME` at
    /// `home_scratch` for the child (a per-dispatch scratch directory).
    ApiKey {
        /// Absolute path to the file whose first line is the API key.
        token_path: PathBuf,
        /// Absolute path to the scratch directory to use as `HOME`.
        home_scratch: PathBuf,
    },
    /// Read credentials from `operator_home/.claude/` by pointing `HOME` at
    /// `operator_home` and dropping `--bare`.
    OperatorSession {
        /// Absolute path to the operator's home directory.
        operator_home: PathBuf,
    },
}

/// Why a configuration was refused.
#[derive(Debug, thiserror::Error)]
pub enum ConfigureError {
    /// The `claude` binary path was not absolute.
    #[error("claude path must be absolute, found `{}`", .0.display())]
    ClaudePathNotAbsolute(PathBuf),
    /// The worktree root path was not absolute.
    #[error("worktree root must be absolute, found `{}`", .0.display())]
    WorktreeRootNotAbsolute(PathBuf),
    /// The `home_scratch` path was not absolute.
    #[error("home_scratch must be absolute, found `{}`", .0.display())]
    HomeScratchNotAbsolute(PathBuf),
    /// The token-path file could not be read.
    #[error("reading token file `{}` failed: {source}", path.display())]
    TokenRead {
        /// The path that could not be read.
        path: PathBuf,
        /// The underlying io error.
        #[source]
        source: io::Error,
    },
    /// The wrapped key value was blank.
    #[error("token file `{}` held a blank key", path.display())]
    BlankToken {
        /// The token file.
        path: PathBuf,
    },
    /// The token file's canonical path lies under the worktree root (invariant 10).
    #[error(
        "token path `{}` resolves inside the worktree `{}`; a secret must live outside the agent's worktree",
        token_path.display(), worktree_root.display()
    )]
    TokenInWorktree {
        /// The canonical token path.
        token_path: PathBuf,
        /// The canonical worktree root.
        worktree_root: PathBuf,
    },
    /// The operator-home directory's canonical path lies under the worktree root.
    #[error(
        "operator home `{}` resolves inside the worktree `{}`; the credential store must live outside the agent's worktree",
        operator_home.display(), worktree_root.display()
    )]
    OperatorHomeInWorktree {
        /// The canonical operator-home path.
        operator_home: PathBuf,
        /// The canonical worktree root.
        worktree_root: PathBuf,
    },
    /// A path could not be canonicalized (missing, permission error, etc).
    #[error("canonicalizing `{}` failed: {source}", path.display())]
    CanonicalizeFailed {
        /// The path.
        path: PathBuf,
        /// The underlying io error.
        #[source]
        source: io::Error,
    },
}

/// The configured adapter.
///
/// Holds the resolved paths and the credential bytes (for [`AuthMode::ApiKey`]); the
/// file-IO happens in [`ClaudeAdapter::configure`] so it is not on the hot path. Build
/// once, call [`ClaudeAdapter::invocation`] per task.
#[derive(Debug)]
pub struct ClaudeAdapter {
    claude_path: PathBuf,
    auth: ClaudeAuth,
}

/// The resolved auth state the adapter carries. Package-visible shape of [`AuthConfig`].
#[derive(Debug)]
pub(crate) enum ClaudeAuth {
    ApiKey {
        token: AnthropicKey,
        home_scratch: PathBuf,
    },
    OperatorSession {
        operator_home: PathBuf,
    },
}

/// What [`ClaudeAdapter::invocation`] produces, consumed by
/// [`contributron_worker::execute::dispatch_with_config`].
#[derive(Debug, Clone)]
pub struct Invocation {
    /// Absolute program path.
    pub program: PathBuf,
    /// Arguments on the child's argv.
    pub args: Vec<OsString>,
    /// Allow-list environment variables for the child.
    pub env: BTreeMap<OsString, OsString>,
    /// Payload written to the child's stdin and then EOF.
    pub stdin: Vec<u8>,
}

impl ClaudeAdapter {
    /// Configure the adapter, reading credentials and checking invariant 10.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigureError`] if a path is not absolute, cannot be canonicalized,
    /// the token file cannot be read, the token is blank, or a secret-bearing path lies
    /// under the worktree root.
    pub fn configure(config: ClaudeConfig) -> Result<Self, ConfigureError> {
        let ClaudeConfig {
            claude_path,
            worktree_root,
            auth,
        } = config;
        if !claude_path.is_absolute() {
            return Err(ConfigureError::ClaudePathNotAbsolute(claude_path));
        }
        if !worktree_root.is_absolute() {
            return Err(ConfigureError::WorktreeRootNotAbsolute(worktree_root));
        }
        let worktree_canonical = canonicalize(&worktree_root)?;
        let auth = match auth {
            AuthConfig::ApiKey {
                token_path,
                home_scratch,
            } => {
                if !home_scratch.is_absolute() {
                    return Err(ConfigureError::HomeScratchNotAbsolute(home_scratch));
                }
                let token_canonical = canonicalize(&token_path)?;
                if path_is_under(&token_canonical, &worktree_canonical) {
                    return Err(ConfigureError::TokenInWorktree {
                        token_path: token_canonical,
                        worktree_root: worktree_canonical,
                    });
                }
                let bytes = fs::read_to_string(&token_path).map_err(|source| {
                    ConfigureError::TokenRead {
                        path: token_path.clone(),
                        source,
                    }
                })?;
                let trimmed = bytes.trim().to_owned();
                let token = AnthropicKey::new(trimmed)
                    .map_err(|_| ConfigureError::BlankToken { path: token_path })?;
                ClaudeAuth::ApiKey {
                    token,
                    home_scratch,
                }
            }
            AuthConfig::OperatorSession { operator_home } => {
                let home_canonical = canonicalize(&operator_home)?;
                if path_is_under(&home_canonical, &worktree_canonical) {
                    return Err(ConfigureError::OperatorHomeInWorktree {
                        operator_home: home_canonical,
                        worktree_root: worktree_canonical,
                    });
                }
                ClaudeAuth::OperatorSession {
                    operator_home: home_canonical,
                }
            }
        };
        Ok(Self { claude_path, auth })
    }

    /// Which auth mode this adapter is configured for.
    #[must_use]
    pub fn auth_mode(&self) -> AuthMode {
        match &self.auth {
            ClaudeAuth::ApiKey { .. } => AuthMode::ApiKey,
            ClaudeAuth::OperatorSession { .. } => AuthMode::OperatorSession,
        }
    }

    /// Build the invocation for `task`.
    ///
    /// The description is delivered on stdin, so an `ARG_MAX`-sized description does not
    /// make the dispatch fail with `E2BIG` (scenario 7).
    #[must_use]
    pub fn invocation(&self, task: &Task) -> Invocation {
        let mut args: Vec<OsString> = vec![
            "-p".into(),
            "--output-format".into(),
            "json".into(),
            "--input-format".into(),
            "text".into(),
            "--permission-mode".into(),
            "plan".into(),
            "--disallowed-tools".into(),
            "Bash,Edit,Write,NotebookEdit,WebFetch".into(),
        ];
        let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
        let path_dir = self
            .claude_path
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        env.insert("PATH".into(), path_dir.into_os_string());
        match &self.auth {
            ClaudeAuth::ApiKey {
                token,
                home_scratch,
            } => {
                args.push("--bare".into());
                env.insert("ANTHROPIC_API_KEY".into(), token.as_str().into());
                env.insert("HOME".into(), home_scratch.clone().into_os_string());
            }
            ClaudeAuth::OperatorSession { operator_home } => {
                args.push("--settings".into());
                args.push(inline_hardening_settings().into());
                env.insert("HOME".into(), operator_home.clone().into_os_string());
            }
        }
        Invocation {
            program: self.claude_path.clone(),
            args,
            env,
            stdin: task.description().as_str().as_bytes().to_vec(),
        }
    }

    /// Parse the CLI's JSON envelope into a report, or classify the failure.
    ///
    /// Total, not fallible: both branches of [`ParseOutcome`] are expected shapes the
    /// dispatch records.
    #[must_use]
    pub fn parse_envelope(
        &self,
        stdout: &[u8],
        task_id: &TaskId,
        attempt: Attempt,
    ) -> ParseOutcome {
        let text = match std::str::from_utf8(stdout) {
            Ok(text) => text,
            Err(error) => {
                return ParseOutcome::ParseFailure(ParseFailure {
                    message: format!("stdout is not valid UTF-8: {error}"),
                    raw_preview: preview_raw(&String::from_utf8_lossy(stdout)),
                });
            }
        };
        let envelope: RawEnvelope = match serde_json::from_str(text) {
            Ok(envelope) => envelope,
            Err(error) => {
                return ParseOutcome::ParseFailure(ParseFailure {
                    message: format!("envelope JSON did not parse: {error}"),
                    raw_preview: preview_raw(text),
                });
            }
        };
        let auth_mode = self.auth_mode();
        let report = AgentReport {
            task_id: task_id.clone(),
            attempt,
            auth_mode,
            result_text: envelope.result,
            session_id: envelope.session_id,
            num_turns: envelope.num_turns,
            duration_ms: envelope.duration_ms,
            cost_micros_usd: cost_to_micros(envelope.total_cost_usd),
            usage: TokenUsage {
                input: envelope.usage.input_tokens,
                output: envelope.usage.output_tokens,
                cache_read: envelope.usage.cache_read_input_tokens,
                cache_creation: envelope.usage.cache_creation_input_tokens,
            },
            permission_denials: envelope
                .permission_denials
                .iter()
                .map(permission_denial_name)
                .collect(),
            stop_reason: envelope.stop_reason,
            raw_envelope: text.to_owned(),
        };
        ParseOutcome::Reported(report)
    }
}

/// The inline `--settings` payload used in [`AuthMode::OperatorSession`] to re-assert the
/// hardening `--bare` would have given for free. The operator's own settings cannot
/// override an inline `--settings` value passed on the argv (scenario 11).
///
/// Kept as a compile-time constant string rather than built from a `serde_json::Value`:
/// the shape is tiny, the keys are stable, and a round-trip through `Value` would risk
/// a key-ordering change later making the test-equality in scenario 11 fragile.
fn inline_hardening_settings() -> String {
    r#"{"hooks":{},"mcpServers":{},"autoUpdates":false,"cleanupPeriodDays":0}"#.to_owned()
}

/// A floating-point dollar cost from the CLI, rounded to `u64` micros USD.
///
/// A float column in a row that an operator may later sum or cap trades a measurable
/// answer for a drifting one; micros round once at ingest and never again.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "clamped against u64 range and non-finite before cast; see body"
)]
fn cost_to_micros(dollars: f64) -> u64 {
    if !dollars.is_finite() || dollars <= 0.0 {
        return 0;
    }
    let micros = (dollars * 1_000_000.0).round();
    // 2^63 is well below u64::MAX but is the largest f64 that casts to u64 losslessly;
    // any cost beyond that is already a bug upstream, so clamping is a backstop rather
    // than a meaningful case.
    if micros >= 9_223_372_036_854_775_808.0_f64 {
        return u64::MAX;
    }
    micros as u64
}

/// The CLI's `permission_denials` entries carry a richer shape than the engine needs
/// here; a flat name is enough to tell the operator "the agent tried something it was
/// not granted" (slice 0031's `## Design`). A later slice that acts on the richer shape
/// reads the raw envelope.
fn permission_denial_name(entry: &serde_json::Value) -> String {
    match entry {
        serde_json::Value::String(name) => name.clone(),
        serde_json::Value::Object(map) => map
            .get("tool_name")
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| entry.to_string(), ToOwned::to_owned),
        _ => entry.to_string(),
    }
}

fn canonicalize(path: &Path) -> Result<PathBuf, ConfigureError> {
    fs::canonicalize(path).map_err(|source| ConfigureError::CanonicalizeFailed {
        path: path.to_path_buf(),
        source,
    })
}

/// Whether `candidate` is equal to or inside `root`.
fn path_is_under(candidate: &Path, root: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

/// The envelope shape the CLI's `--output-format json` produces. The adapter keeps a
/// private parser rather than reusing [`AgentReport`]'s serde derivation, because the
/// envelope's field names (`total_cost_usd`, `cache_creation_input_tokens`) are the
/// CLI's vocabulary and [`AgentReport`]'s are normalized. The raw bytes of the full
/// envelope are preserved on the report for a future adapter version that surfaces a
/// field this struct does not yet have.
#[derive(Debug, Deserialize)]
struct RawEnvelope {
    #[serde(default)]
    result: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    num_turns: u32,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    total_cost_usd: f64,
    #[serde(default)]
    usage: RawUsage,
    #[serde(default)]
    permission_denials: Vec<serde_json::Value>,
    #[serde(default)]
    stop_reason: String,
}

#[derive(Debug, Default, Deserialize)]
#[allow(
    clippy::struct_field_names,
    reason = "field names mirror the CLI's envelope keys verbatim (slice 0031 ## Design)"
)]
struct RawUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_key_debug_is_redacted() {
        let key = AnthropicKey::new("sk-ant-secret-value").expect("non-blank");
        let printed = format!("{key:?}");
        assert!(
            !printed.contains("secret"),
            "debug leaked the secret: {printed}"
        );
        assert!(printed.contains("redacted"));
    }

    #[test]
    fn a_blank_key_is_refused() {
        assert!(matches!(AnthropicKey::new("   "), Err(BlankKey)));
        assert!(matches!(AnthropicKey::new(""), Err(BlankKey)));
    }

    #[test]
    fn cost_to_micros_rounds_the_probe() {
        // The probe's measured cost on 2026-12-07.
        assert_eq!(cost_to_micros(0.418_770_0), 418_770);
    }

    #[test]
    fn cost_to_micros_handles_edge_cases() {
        assert_eq!(cost_to_micros(0.0), 0);
        assert_eq!(cost_to_micros(-1.0), 0);
        assert_eq!(cost_to_micros(f64::NAN), 0);
        // Non-finite is treated as missing, not as a clamped huge cost: a NaN or Infinity
        // from the CLI is more likely a parse glitch than a real bill, and silently
        // reporting u64::MAX would poison a later sum.
        assert_eq!(cost_to_micros(f64::INFINITY), 0);
    }

    #[test]
    fn permission_denial_name_handles_both_shapes() {
        assert_eq!(permission_denial_name(&serde_json::json!("Bash")), "Bash");
        assert_eq!(
            permission_denial_name(&serde_json::json!({"tool_name": "Write", "reason": "no cap"})),
            "Write"
        );
    }
}
