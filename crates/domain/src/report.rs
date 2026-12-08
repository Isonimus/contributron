//! The normalized agent report persisted alongside a `Reported` task (slice 0031).
//!
//! The report is the agent's answer in a shape an operator can read and an aggregator can
//! sum. It is deliberately not inside the [`crate::task::Task`] type: ADR-0023 left "where
//! and in what shape" open, and slice 0031 settles it in its own table rather than growing
//! the `tasks` row (standing invariant 11's "every row knows its state kind" holds that
//! way).
//!
//! Nothing here names a provider concept. The field set is what a reader needs to know
//! about any agent run: what the agent said, how many turns it took, what it cost, what
//! tokens it moved, what it tried that was refused. The raw envelope is kept as a string
//! for debugging and for future fields a later adapter version may surface; the engine
//! does not parse it.
//!
//! Auth mode travels with the report because [`AgentReport::cost_micros_usd`] is billed
//! under [`AuthMode::ApiKey`] and notional (list-price for a plan-billed operator) under
//! [`AuthMode::OperatorSession`]. A later aggregator can sum like with like by filtering
//! on the mode tag; a single `cost_micros_usd` column without the tag would silently mix
//! the two.

use serde::{Deserialize, Serialize};

use crate::task::{Attempt, TaskId};

/// How the agent was authenticated to its provider.
///
/// Stored alongside every report so a later aggregator can tell billed cost from
/// notional cost without re-reading the raw envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// A per-request API key (`ANTHROPIC_API_KEY`). Costs are billed per call.
    ApiKey,
    /// The operator's existing session (OAuth or keychain credentials). Costs are
    /// notional: the operator pays a flat plan fee rather than per call.
    OperatorSession,
}

impl AuthMode {
    /// A stable string form for the `auth_mode` column.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::OperatorSession => "operator_session",
        }
    }

    /// Rebuilds an `AuthMode` read back from storage.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownAuthMode`] for a value this build does not know. The store
    /// refuses the decode rather than silently mapping it to a default: the mode is what
    /// an aggregator keys on, and a wrong default would double-count cost.
    pub fn from_stored(value: &str) -> Result<Self, UnknownAuthMode> {
        match value {
            "api_key" => Ok(Self::ApiKey),
            "operator_session" => Ok(Self::OperatorSession),
            other => Err(UnknownAuthMode {
                value: other.to_owned(),
            }),
        }
    }
}

/// A stored `auth_mode` value was not one this build knows.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown auth_mode in stored row: {value:?}")]
pub struct UnknownAuthMode {
    /// The unrecognised column value.
    pub value: String,
}

/// Per-attempt token movement, in the four buckets the Claude CLI's envelope reports.
///
/// A plain struct rather than an enum: every field is always present in the envelope the
/// CLI produces, including zeros, and a default of zero is correct for a provider that
/// genuinely does not report a bucket. This is not speculative generality: the cache
/// buckets dominate the cost of a session that would otherwise look small (measured
/// 2026-12-07: a 6-input/6-output turn carried 41,859 `cache_creation_input_tokens`,
/// which accounted for $0.42 of a $0.42 session), so dropping them would make a later
/// cost-cap slice work from a truncated picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Prompt tokens that were neither cached nor cache-creating.
    pub input: u64,
    /// Tokens the agent generated.
    pub output: u64,
    /// Tokens served from a prior cache entry (cheap).
    pub cache_read: u64,
    /// Tokens that created a new cache entry (expensive on this turn, cheap on retrieval).
    pub cache_creation: u64,
}

/// The normalized report a `Reported` task carries.
///
/// Field choices are documented in the slice's `## Design`; the short version is: every
/// field is either provider-neutral (text, turns, tokens, denials) or stored with a
/// disambiguating tag ([`auth_mode`] alongside [`cost_micros_usd`]), and the raw
/// envelope is retained because a report that only holds the fields we thought to
/// extract is one that dates the day we wrote this module.
///
/// `cost_micros_usd` is a `u64` of micros USD, not an `f64` of dollars. A floating-point
/// column in a row that an operator may later sum or cap trades a measurable answer for
/// a drifting one; the CLI's `0.41877000000000003` becomes `418_770` and stays that way.
///
/// [`auth_mode`]: Self::auth_mode
/// [`cost_micros_usd`]: Self::cost_micros_usd
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReport {
    /// The task this report is for.
    pub task_id: TaskId,
    /// The attempt within that task.
    pub attempt: Attempt,
    /// Which auth mode the adapter ran under (billed or notional cost).
    pub auth_mode: AuthMode,
    /// The agent's final text answer.
    pub result_text: String,
    /// The provider's session identifier. Vendor-opaque: this module does not try to
    /// parse it, so a change in the CLI's session-id format does not break the store.
    pub session_id: String,
    /// How many turns the agent took.
    pub num_turns: u32,
    /// How long the whole run took, in whole milliseconds.
    pub duration_ms: u64,
    /// Cost in micros USD (1e-6 USD). See [`auth_mode`] for billed vs notional.
    ///
    /// [`auth_mode`]: Self::auth_mode
    pub cost_micros_usd: u64,
    /// Token movement, in four buckets.
    pub usage: TokenUsage,
    /// Tools the agent tried to call that were refused. A flat list of names rather than
    /// the richer shape the CLI emits: the operator's question at this slice is "did the
    /// agent try something it was not granted", and a yes/no with a list of names
    /// answers it. A later slice that acts on denials can parse the richer shape out of
    /// [`raw_envelope`].
    ///
    /// [`raw_envelope`]: Self::raw_envelope
    pub permission_denials: Vec<String>,
    /// The agent's stop reason (`end_turn`, `max_tokens`, etc). Opaque to the engine.
    pub stop_reason: String,
    /// The full JSON envelope as received. Kept for debugging and so a later adapter
    /// version can surface a field this struct does not yet have without a schema bump.
    pub raw_envelope: String,
}

/// How many bytes of a parse failure's raw stdout are previewed on the failure reason.
///
/// Small enough to keep a row row-sized; big enough to tell "it returned HTML" from "it
/// returned JSON with a missing field".
pub const PARSE_FAILURE_PREVIEW_BYTES: usize = 256;

/// Trims `raw` for the [`crate::task::FailureReason::ReportParseFailed::raw_preview`]
/// column.
///
/// Works on UTF-8 character boundaries so a slice through a multi-byte sequence does not
/// produce an invalid string.
#[must_use]
pub fn preview_raw(raw: &str) -> String {
    if raw.len() <= PARSE_FAILURE_PREVIEW_BYTES {
        return raw.to_owned();
    }
    let mut end = PARSE_FAILURE_PREVIEW_BYTES;
    while end > 0 && !raw.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    raw[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_mode_round_trips_through_its_stored_string() {
        for mode in [AuthMode::ApiKey, AuthMode::OperatorSession] {
            assert_eq!(AuthMode::from_stored(mode.as_str()), Ok(mode));
        }
    }

    #[test]
    fn an_unknown_stored_auth_mode_is_refused() {
        let result = AuthMode::from_stored("session_token");
        assert!(matches!(result, Err(UnknownAuthMode { value }) if value == "session_token"));
    }

    #[test]
    fn preview_respects_utf8_boundaries() {
        // A long run of a multi-byte character whose encoding straddles the cap.
        let text = "é".repeat(PARSE_FAILURE_PREVIEW_BYTES);
        let preview = preview_raw(&text);
        assert!(preview.is_char_boundary(preview.len()));
        assert!(preview.len() <= PARSE_FAILURE_PREVIEW_BYTES);
    }

    #[test]
    fn preview_passes_short_input_through() {
        let text = "hello";
        assert_eq!(preview_raw(text), text);
    }
}
