//! Slice 0034 identity derivation: the approval id is a digest of the task id, attempt,
//! and the proposal's content hash, so a retry of the same write under the same attempt
//! converges on one row (ADR-0033 force 2; invariant 9 applied to approvals).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod task_fixture;

use contributron_domain::actor::Attribution;
use contributron_domain::approval::{
    ApprovalRequest, ApprovalRequestId, MalformedApprovalRequestId, Proposal, ProposalDigest,
};
use contributron_domain::task::Attempt;
use task_fixture::{AGENT, attribution, task_for};

fn fresh_attribution() -> Attribution {
    attribution(AGENT)
}

#[test]
fn two_writes_of_the_same_proposal_under_the_same_attempt_converge_on_one_id() {
    let task = task_for(AGENT);
    let proposal_a = Proposal::new(b"diff bytes".to_vec()).expect("non-empty");
    let proposal_b = Proposal::new(b"diff bytes".to_vec()).expect("non-empty");

    let one = ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        proposal_a,
        "2026-12-08T10:00:00Z".to_owned(),
        fresh_attribution(),
    );
    let two = ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        proposal_b,
        "2026-12-08T10:00:01Z".to_owned(),
        fresh_attribution(),
    );

    assert_eq!(
        one.id(),
        two.id(),
        "byte-identical proposals on the same task attempt must converge on one id",
    );
}

#[test]
fn a_different_attempt_yields_a_different_id_even_for_identical_bytes() {
    let task = task_for(AGENT);
    let proposal_a = Proposal::new(b"diff bytes".to_vec()).expect("non-empty");
    let proposal_b = Proposal::new(b"diff bytes".to_vec()).expect("non-empty");

    let first = ApprovalRequest::pending(
        task.id().clone(),
        Attempt::FIRST,
        proposal_a,
        "2026-12-08T10:00:00Z".to_owned(),
        fresh_attribution(),
    );
    let second = ApprovalRequest::pending(
        task.id().clone(),
        Attempt::FIRST.next().expect("attempt 2"),
        proposal_b,
        "2026-12-08T10:00:01Z".to_owned(),
        fresh_attribution(),
    );

    assert_ne!(
        first.id(),
        second.id(),
        "the attempt is part of the identity; a new attempt gets a new id",
    );
}

#[test]
fn different_proposal_bytes_yield_different_ids_on_the_same_attempt() {
    let task = task_for(AGENT);
    let a = Proposal::new(b"first prepared commit".to_vec()).expect("non-empty");
    let b = Proposal::new(b"second prepared commit".to_vec()).expect("non-empty");

    let left = ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        a,
        "2026-12-08T10:00:00Z".to_owned(),
        fresh_attribution(),
    );
    let right = ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        b,
        "2026-12-08T10:00:00Z".to_owned(),
        fresh_attribution(),
    );

    assert_ne!(left.id(), right.id());
    assert_ne!(left.proposal_digest(), right.proposal_digest());
}

#[test]
fn an_approval_id_round_trips_through_from_stored() {
    let task = task_for(AGENT);
    let proposal = Proposal::new(b"payload".to_vec()).expect("non-empty");
    let approval = ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        proposal,
        "2026-12-08T10:00:00Z".to_owned(),
        fresh_attribution(),
    );

    let rebuilt =
        ApprovalRequestId::from_stored(approval.id().as_str().to_owned()).expect("digest shape");
    assert_eq!(rebuilt.as_str(), approval.id().as_str());
}

#[test]
fn from_stored_refuses_a_value_that_is_not_a_well_formed_digest() {
    let bad = ApprovalRequestId::from_stored("not-a-digest".to_owned());
    assert!(matches!(
        bad,
        Err(MalformedApprovalRequestId { value }) if value == "not-a-digest"
    ));
    let bad_len = ApprovalRequestId::from_stored("abcd".to_owned());
    assert!(matches!(bad_len, Err(MalformedApprovalRequestId { .. })));
    let uppercase = ApprovalRequestId::from_stored(
        "ABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCDEFABCD".to_owned(),
    );
    assert!(matches!(uppercase, Err(MalformedApprovalRequestId { .. })));
}

/// Finding 1 of the 2026-12-09 adversarial review: `rehydrate` previously checked that
/// the stored id derived from (`task_id`, attempt, digest) but not that the stored digest
/// hashed the stored bytes. A row whose `proposal_bytes` was tampered with while its
/// `proposal_digest` stayed the same would decode successfully, so the operator would
/// approve bytes the identity does not cover.
#[test]
fn rehydrate_refuses_a_row_whose_digest_does_not_hash_the_proposal_bytes() {
    use contributron_domain::approval::{ApprovalRehydrationError, ApprovalSnapshot};

    let task = task_for(AGENT);
    let real_bytes = Proposal::new(b"the agent's real proposal".to_vec()).expect("non-empty");
    let approval = ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        real_bytes.clone(),
        "2026-12-09T10:00:00Z".to_owned(),
        fresh_attribution(),
    );

    let tampered_bytes = Proposal::new(b"an attacker's substitute".to_vec()).expect("non-empty");
    let tampered_snapshot = ApprovalSnapshot {
        proposal: tampered_bytes,
        ..approval.snapshot()
    };

    let refused = ApprovalRequest::rehydrate(tampered_snapshot);
    match refused {
        Err(ApprovalRehydrationError::DigestMismatch { stored, derived }) => {
            assert_eq!(stored, approval.proposal_digest().as_str());
            assert_ne!(stored, derived);
        }
        other => panic!("expected DigestMismatch, got {other:?}"),
    }
}

#[test]
fn rehydrate_refuses_a_row_whose_stored_id_does_not_match_its_content() {
    use contributron_domain::approval::{ApprovalRehydrationError, ApprovalSnapshot};

    let task = task_for(AGENT);
    let proposal = Proposal::new(b"payload".to_vec()).expect("non-empty");
    let approval = ApprovalRequest::pending(
        task.id().clone(),
        task.attempt(),
        proposal,
        "2026-12-09T10:00:00Z".to_owned(),
        fresh_attribution(),
    );

    // Build a snapshot with a wrong stored id (another valid digest hex that does not
    // derive from this content).
    let wrong_id = ApprovalRequestId::from_stored(
        "abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned(),
    )
    .expect("digest shape");
    let bad_snapshot = ApprovalSnapshot {
        id: wrong_id,
        ..approval.snapshot()
    };

    let refused = ApprovalRequest::rehydrate(bad_snapshot);
    assert!(matches!(
        refused,
        Err(ApprovalRehydrationError::IdentityMismatch { .. })
    ));
}

#[test]
fn a_proposal_digest_is_the_sha256_of_its_bytes_and_is_stable() {
    let proposal = Proposal::new(b"the same bytes".to_vec()).expect("non-empty");
    let digest_one = proposal.digest();
    let digest_two = proposal.digest();
    assert_eq!(digest_one, digest_two, "digest derivation is deterministic");

    // Empty bytes are refused by the constructor, so the well-known empty-sha256 cannot
    // land on a proposal and collapse every "no payload" row onto one identity.
    assert!(Proposal::new(Vec::<u8>::new()).is_err());

    // Round trip the digest hex.
    let rebuilt =
        ProposalDigest::from_stored(digest_one.as_str().to_owned()).expect("digest shape");
    assert_eq!(rebuilt, digest_one);
}
