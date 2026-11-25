//! Derived identities: the one hasher shape this workspace uses, and its hex rendering.
//!
//! Three identities are now digests of observed content: an event's
//! ([`crate::event::PullRequestObservation::event_id`]), a reaction's (`reaction_id` in the
//! store crate), and a task's ([`crate::task::TaskId`]). The first two each carried a private
//! copy of the hex renderer, and the last two derive from the same `"{left}:{right}"` shape.
//! The third instance is where the rule of three says the duplication has earned extraction,
//! so both live here and every caller goes through them.
//!
//! This matters beyond tidiness: a stored row is keyed on one of these digests, so two copies
//! of the derivation that drift apart orphan every row written before the drift. One
//! implementation cannot drift from itself.

use sha2::{Digest, Sha256};

/// Lowercase hexadecimal, written by hand rather than with `format!` per byte.
///
/// The idiom clippy suggests for the latter folds a `write!` whose `Result` is discarded with
/// `let _ =`, which this repo forbids (docs/quality-bar.md, "fail loud"). A nibble table needs
/// no error path at all.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: [char; 16] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
    ];

    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        let (high, low) = (usize::from(byte / 16), usize::from(byte % 16));
        out.push(DIGITS[high]);
        out.push(DIGITS[low]);
    }
    out
}

/// The SHA-256 of `bytes`, as lowercase hex.
///
/// Used for an identity derived from a canonical encoding of observed content, where the
/// encoding itself already escapes its fields.
#[must_use]
pub fn of_bytes(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The SHA-256 of `"{left}:{right}"`, as lowercase hex.
///
/// The separator is a colon. Every current caller passes a lowercase-hex digest as `left`,
/// which cannot contain a colon, so the two halves cannot be re-split ambiguously whatever
/// `right` holds. A caller whose `left` could contain a colon would need a length-prefixed
/// encoding instead, and would be wrong to reuse this function.
#[must_use]
pub fn of_pair(left: &str, right: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(left.as_bytes());
    hasher.update(b":");
    hasher.update(right.as_bytes());
    hex(&hasher.finalize())
}
