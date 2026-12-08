//! Rendering observed state as text.
//!
//! A library rather than code inside `main`, so the render is assertable as a string. That
//! is the whole reason the roadmap puts a CLI before any GUI: standard output is a value a
//! test can compare, and a window is not.

pub mod investigate;
pub mod secret;
pub mod token;

use contributron_domain::event::PullRequestObservation;
use contributron_domain::report::AgentReport;
use contributron_domain::task::Task;
use std::fmt::Write as _;

/// How many bytes of `result_text` the operator sees before an ellipsis. Larger than
/// [`contributron_domain::report::PARSE_FAILURE_PREVIEW_BYTES`] (256) because the terminal
/// renderer tolerates more than a persisted column.
pub const RESULT_TEXT_PREVIEW_BYTES: usize = 2048;

/// Renders the observed pull requests as the operator sees them.
///
/// Deterministic for a given input: no timestamp, no elapsed time, no iteration over an
/// unordered collection. Two runs over the same observations produce the same bytes, which
/// is what scenario five of slice 0007 asserts.
#[must_use]
pub fn render_state(observations: &[PullRequestObservation]) -> String {
    if observations.is_empty() {
        return "No open pull requests observed.\n".to_owned();
    }

    let mut out = String::new();
    for observation in observations {
        let pull_request = &observation.pull_request;
        // Writing into a String cannot fail, and `write!` returns a Result that must not be
        // discarded; `let _ =` is forbidden here, so the result is folded into the output
        // instead of being dropped.
        if write!(
            out,
            "#{number} {title}\n  unresolved threads: {unresolved}\n",
            number = pull_request.number.get(),
            title = as_one_inert_line(&pull_request.title),
            unresolved = pull_request.unresolved_thread_count(),
        )
        .is_err()
        {
            return String::new();
        }
    }
    out
}

/// Renders zero or more `(task, report)` pairs for `contributron reports` (slice 0032).
///
/// Deterministic: one block per pair, fields in a fixed order, no timestamp. An empty
/// input yields `no reports yet\n` so an operator polling the command distinguishes
/// "nothing yet" from "command failed" by exit code alone.
#[must_use]
pub fn render_reports(reports: &[(Task, AgentReport)]) -> String {
    if reports.is_empty() {
        return "no reports yet\n".to_owned();
    }
    let mut out = String::new();
    for (task, report) in reports {
        out.push_str(&render_report_block(task, report));
    }
    out
}

/// Renders a single `(task, report)` block.
///
/// Public so the `--task-id` branch can print the same shape as the list branch.
#[must_use]
pub fn render_report_block(task: &Task, report: &AgentReport) -> String {
    let mut out = String::new();
    let denials = if report.permission_denials.is_empty() {
        "(none)".to_owned()
    } else {
        report
            .permission_denials
            .iter()
            .map(|name| as_one_inert_line(name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let preview = preview_result_text(&report.result_text);
    // Writes into a String cannot fail, and `write!` returns a Result that must not be
    // discarded; `let _ =` is forbidden here, so the result is folded into the output.
    if write!(
        out,
        "task {task_id}\n  \
         attempt: {attempt}\n  \
         state: {state}\n  \
         auth_mode: {auth_mode}\n  \
         stop_reason: {stop_reason}\n  \
         num_turns: {num_turns}\n  \
         duration_ms: {duration_ms}\n  \
         cost_micros_usd: {cost}\n  \
         usage: input={input} output={output} cache_read={cache_read} \
         cache_create={cache_create}\n  \
         permission_denials: {denials}\n  \
         session_id: {session_id}\n  \
         result: {preview}\n",
        task_id = task.id().as_str(),
        attempt = report.attempt.get(),
        state = task.state().kind().as_str(),
        auth_mode = report.auth_mode.as_str(),
        stop_reason = as_one_inert_line(&report.stop_reason),
        num_turns = report.num_turns,
        duration_ms = report.duration_ms,
        cost = report.cost_micros_usd,
        input = report.usage.input,
        output = report.usage.output,
        cache_read = report.usage.cache_read,
        cache_create = report.usage.cache_creation,
        denials = denials,
        session_id = as_one_inert_line(&report.session_id),
        preview = preview,
    )
    .is_err()
    {
        return String::new();
    }
    out
}

/// Trims `result_text` for terminal output. Preserves newlines so a multi-line agent
/// answer is readable, indents continuation lines two spaces so the block structure is
/// obvious, neutralizes dangerous non-newline characters (control, bidi override,
/// zero-width, line/paragraph separator) with `\u{fffd}`, caps the total at
/// [`RESULT_TEXT_PREVIEW_BYTES`] on a UTF-8 boundary, and appends `(+N more bytes)` on
/// a trim so the operator knows the preview is partial.
///
/// The 2026-12-08 adversarial review of slice 0032 flagged two bugs this covers:
/// `as_one_inert_line` was replacing every newline in `result_text` with `\u{fffd}`,
/// and `char::is_control` alone lets bidi-override and zero-width characters through to
/// the terminal from untrusted agent output.
fn preview_result_text(text: &str) -> String {
    let sanitized: String = text.chars().map(sanitize_result_char).collect();
    let (body, remaining) = if sanitized.len() <= RESULT_TEXT_PREVIEW_BYTES {
        (sanitized.as_str(), 0usize)
    } else {
        let mut end = RESULT_TEXT_PREVIEW_BYTES;
        while end > 0 && !sanitized.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        (&sanitized[..end], sanitized.len().saturating_sub(end))
    };
    let indented = body.replace('\n', "\n    ");
    if remaining == 0 {
        indented
    } else {
        format!("{indented} (+{remaining} more bytes)")
    }
}

/// Keeps `\n` (the renderer handles it), replaces other control characters, bidi
/// overrides, zero-width codepoints and the Unicode line/paragraph separators with the
/// replacement character.
fn sanitize_result_char(c: char) -> char {
    if c == '\n' {
        return c;
    }
    if c.is_control() || is_dangerous_format(c) {
        return '\u{fffd}';
    }
    c
}

/// Replaces every control character with the Unicode replacement character.
///
/// A pull request title is written by whoever opened the pull request, and SECURITY.md states
/// that repository content is untrusted input. This view is line-oriented, so a title holding
/// a newline would write what the operator reads as a second pull request, and an escape
/// sequence would reach their terminal. Neutralized at the render rather than at
/// normalization, because the title *is* what the provider reported: it is this presentation
/// that cannot carry it verbatim.
fn as_one_inert_line(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() || is_dangerous_format(character) {
                '\u{fffd}'
            } else {
                character
            }
        })
        .collect()
}

/// Bidi-override, zero-width and separator codepoints the terminal interprets even
/// when `char::is_control` says they are not control characters. The 2026-12-08
/// adversarial review of slice 0032 flagged this: agent output and provider titles are
/// untrusted, and U+202E alone can reorder the terminal line the operator reads.
const fn is_dangerous_format(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{2029}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_preserves_newlines_and_indents_continuation_lines() {
        let out = preview_result_text("Summary:\n\n- fixed A\n- fixed B");
        assert_eq!(out, "Summary:\n    \n    - fixed A\n    - fixed B");
    }

    #[test]
    fn preview_neutralizes_bidi_and_zero_width_characters() {
        let text = "safe\u{202E}evil\u{200B}tail";
        let out = preview_result_text(text);
        assert_eq!(out, "safe\u{fffd}evil\u{fffd}tail");
    }

    #[test]
    fn as_one_inert_line_strips_bidi_overrides_and_zero_width_marks() {
        let out = as_one_inert_line("stop\u{202E}reason\u{200B}");
        assert_eq!(out, "stop\u{fffd}reason\u{fffd}");
    }

    #[test]
    fn preview_caps_at_the_byte_budget_and_names_the_remaining_bytes() {
        let big = "a".repeat(RESULT_TEXT_PREVIEW_BYTES + 10);
        let out = preview_result_text(&big);
        assert!(out.ends_with("(+10 more bytes)"), "got: {out:?}");
    }
}
