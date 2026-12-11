//! Slice 0034 lifecycle: the four declared legal transitions, the pair-exhaustive refusal
//! of every other pair, and the no-self-transition rule (ADR-0033).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use contributron_domain::approval::{
    ApprovalStateKind, IllegalApprovalTransition, LEGAL_APPROVAL_TRANSITIONS,
};

/// Every state, so a pair can be drawn from the full product rather than from a shortlist
/// someone kept in sync by hand.
const ALL_STATES: [ApprovalStateKind; 5] = [
    ApprovalStateKind::Pending,
    ApprovalStateKind::Approved,
    ApprovalStateKind::Rejected,
    ApprovalStateKind::Expired,
    ApprovalStateKind::Cancelled,
];

/// The transition table as ADR-0033 states it, written out here independently of the
/// constant the implementation checks against. Asserting one against the other is what
/// makes the matrix below a test rather than a tautology.
const DECLARED_BY_ADR_0033: [(ApprovalStateKind, ApprovalStateKind); 4] = [
    (ApprovalStateKind::Pending, ApprovalStateKind::Approved),
    (ApprovalStateKind::Pending, ApprovalStateKind::Rejected),
    (ApprovalStateKind::Pending, ApprovalStateKind::Expired),
    (ApprovalStateKind::Pending, ApprovalStateKind::Cancelled),
];

#[test]
fn the_implementation_declares_exactly_the_transitions_the_adr_does() {
    assert_eq!(LEGAL_APPROVAL_TRANSITIONS, DECLARED_BY_ADR_0033);
}

#[test]
fn every_state_pair_matches_the_declared_transition_table() {
    let mut checked = 0_usize;
    for from in ALL_STATES {
        for to in ALL_STATES {
            let expected_legal = DECLARED_BY_ADR_0033.contains(&(from, to));
            let result = from.may_transition_to(to);
            if expected_legal {
                result.expect("a declared transition must be accepted");
            } else {
                let refused = result.expect_err("an undeclared transition must be refused");
                let IllegalApprovalTransition {
                    from: refused_from,
                    to: refused_to,
                } = refused;
                assert_eq!(refused_from, from);
                assert_eq!(refused_to, to);
            }
            checked = checked.saturating_add(1);
        }
    }
    assert_eq!(checked, 25, "every ordered pair of five states was covered");
}

#[test]
fn a_self_transition_is_refused_rather_than_treated_as_a_no_op() {
    // A caller re-applying a transition it already applied is acting on a stale read.
    // Calling that success is how a stale caller silently overwrites a newer state.
    for kind in ALL_STATES {
        assert!(
            kind.may_transition_to(kind).is_err(),
            "{kind} -> {kind} must be refused"
        );
    }
}

#[test]
fn every_terminal_state_is_terminal() {
    // Approved, Rejected, Expired and Cancelled each have zero outgoing legal edges;
    // ADR-0033 fixes this and the invariant 15 single-writer rule depends on it.
    let terminals = [
        ApprovalStateKind::Approved,
        ApprovalStateKind::Rejected,
        ApprovalStateKind::Expired,
        ApprovalStateKind::Cancelled,
    ];
    for from in terminals {
        for to in ALL_STATES {
            assert!(
                from.may_transition_to(to).is_err(),
                "{from} is terminal; {from} -> {to} must be refused",
            );
        }
    }
}

#[test]
fn the_state_column_text_round_trips() {
    // The `state` column is this text, so a parse that disagreed with the render would
    // make every stored approval unreadable by the build that wrote it.
    for kind in ALL_STATES {
        assert_eq!(
            ApprovalStateKind::parse(kind.as_str()).expect("its own rendering"),
            kind
        );
    }
    assert!(ApprovalStateKind::parse("in-review").is_err());
    assert!(ApprovalStateKind::parse("").is_err());
}
