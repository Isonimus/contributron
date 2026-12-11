//! The approval-request contract and its lifecycle (ADR-0033, slice 0034).
//!
//! An approval request is what an agent-prepared change becomes while it waits for an
//! operator's yes or no. The agent has already finished its run; the row sits until a human
//! decides. That is why nothing in this module names a process or a worker: the outcome is
//! an operator decision, not a process observation, and no state in this machine turns on
//! liveness.
//!
//! Two properties are enforced by the types rather than by review:
//!
//! - **Identity is derived, never asserted.** [`ApprovalRequestId`] has no constructor from
//!   an arbitrary string. Two writes of the same proposal from the same task attempt
//!   converge on one row (ADR-0033 force 2; invariant 9 applied to approvals).
//! - **Decision metadata lives inside the terminal state variant.** A row that claims
//!   `Approved` must name the operator who approved it; the type system refuses to build
//!   one that does not. Mirrors ADR-0024's treatment of the liveness record for `Running`
//!   tasks: structural, not conventional.
//!
//! The transitions are declared once in [`LEGAL_APPROVAL_TRANSITIONS`] and checked against
//! that array. An illegal transition is an error returned to the caller, never a silent
//! no-op (standing invariant 3). This slice ships the state machine; the first slice that
//! writes a terminal decision reaches for it.

use serde::{Deserialize, Serialize};
use std::fmt;

use crate::actor::{Attribution, UserId};
use crate::digest;
use crate::task::{Attempt, TaskId};

/// A field that must carry a value carried none.
///
/// One shared error for the blank-value case, the same shape [`crate::task::BlankTaskField`]
/// uses for the task crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{field} must not be empty")]
pub struct BlankApprovalField {
    /// A short name for the field (`"rejection reason"`, `"cancellation cause"`).
    pub field: &'static str,
}

/// The number of lowercase hex characters in a SHA-256 digest.
const DIGEST_HEX_LEN: usize = 64;

/// The content hash of a proposal, used to make the approval identity derivable from what
/// the agent actually prepared. Opaque to the engine; the only operation on one is equality.
///
/// Opaque, and constructible only by [`ProposalDigest::of_proposal`] or by
/// [`ProposalDigest::from_stored`] against a well-formed digest, for the same reason
/// [`TaskId`] refuses a constructor from an arbitrary string.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ProposalDigest(String);

impl ProposalDigest {
    /// The digest of the bytes a [`Proposal`] carries.
    #[must_use]
    pub fn of_proposal(proposal: &Proposal) -> Self {
        Self(digest::of_bytes(&proposal.bytes))
    }

    /// Rebuilds a digest read back from storage, with the same length-and-alphabet check
    /// [`TaskId::from_stored`] uses.
    ///
    /// # Errors
    ///
    /// Returns [`MalformedProposalDigest`] unless the value is exactly [`DIGEST_HEX_LEN`]
    /// lowercase hexadecimal characters.
    pub fn from_stored(value: impl Into<String>) -> Result<Self, MalformedProposalDigest> {
        let value = value.into();
        let well_formed = value.len() == DIGEST_HEX_LEN
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if well_formed {
            Ok(Self(value))
        } else {
            Err(MalformedProposalDigest { value })
        }
    }

    /// The digest as lowercase hexadecimal.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProposalDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A stored value was not a well-formed proposal digest.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("proposal digest must be {DIGEST_HEX_LEN} lowercase hex characters, found {value:?}")]
pub struct MalformedProposalDigest {
    /// What was found instead.
    pub value: String,
}

/// What an agent prepared for the operator to approve.
///
/// This slice fixes only the one property ADR-0033 requires of the payload: a stable byte
/// representation whose hash is the [`ProposalDigest`] the approval identity derives from.
/// The concrete shape (a reference to a prepared commit, a diff, a per-file patch set, or
/// some combination) is M4's next decision, and a ledger line against ADR-0033 carries the
/// follow-up. Taking the payload as `Vec<u8>` here lets the lifecycle ship without
/// pre-committing a schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proposal {
    bytes: Vec<u8>,
}

impl Proposal {
    /// Builds a proposal from its opaque byte representation.
    ///
    /// Empty is refused: the digest of empty bytes is a well-known constant that would
    /// collapse every "no payload" proposal onto one identity, which is not what an audit
    /// record exists to do.
    ///
    /// # Errors
    ///
    /// Returns [`BlankApprovalField`] if `bytes` is empty.
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, BlankApprovalField> {
        let bytes = bytes.into();
        if bytes.is_empty() {
            Err(BlankApprovalField {
                field: "proposal bytes",
            })
        } else {
            Ok(Self { bytes })
        }
    }

    /// The opaque payload the agent prepared.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The digest of this proposal's bytes, for the identity derivation.
    #[must_use]
    pub fn digest(&self) -> ProposalDigest {
        ProposalDigest::of_proposal(self)
    }
}

/// The identity of an approval request, derived from the task attempt and the proposal.
///
/// `sha256("{task_id}:{attempt}:{proposal_digest}")`. The task id itself is already a
/// sha256 and the attempt and digest are lowercase decimals and hex, so none of the three
/// halves can contain the `:` separator and the join cannot be re-split ambiguously
/// (mirrors [`digest::of_pair`]'s safety note).
///
/// Opaque and constructible only by [`ApprovalRequestId::derive`] or
/// [`ApprovalRequestId::from_stored`]. No constructor from an arbitrary string:
/// idempotent writes are the property this type exists for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ApprovalRequestId(String);

impl ApprovalRequestId {
    /// Derives the identity of the approval produced by `attempt` of `task` with
    /// `proposal_digest`.
    #[must_use]
    pub fn derive(task_id: &TaskId, attempt: Attempt, proposal_digest: &ProposalDigest) -> Self {
        let left = format!("{}:{}", task_id.as_str(), attempt.get());
        Self(digest::of_pair(&left, proposal_digest.as_str()))
    }

    /// Rebuilds an identity read back from storage.
    ///
    /// # Errors
    ///
    /// Returns [`MalformedApprovalRequestId`] unless the value is exactly
    /// [`DIGEST_HEX_LEN`] lowercase hexadecimal characters.
    pub fn from_stored(value: impl Into<String>) -> Result<Self, MalformedApprovalRequestId> {
        let value = value.into();
        let well_formed = value.len() == DIGEST_HEX_LEN
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if well_formed {
            Ok(Self(value))
        } else {
            Err(MalformedApprovalRequestId { value })
        }
    }

    /// The identity as lowercase hexadecimal.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ApprovalRequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A stored value was not a well-formed approval identity.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("approval request id must be {DIGEST_HEX_LEN} lowercase hex characters, found {value:?}")]
pub struct MalformedApprovalRequestId {
    /// What was found instead.
    pub value: String,
}

/// Why an approval was cancelled.
///
/// A bounded enum rather than a free-form string, for the same reason [`crate::task::FailureReason`]
/// is: the field decides what an operator does next, and an open vocabulary here would be
/// the same mistake the task contract rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum CancellationCause {
    /// The task that produced the proposal moved to a terminal failure or loss state, so
    /// the question is no longer meaningful. ADR-0033 Consequence 4 defers the sweep that
    /// applies this; the variant exists so the sweep is not a schema change.
    TaskTerminated,
    /// The operator cancelled the request before deciding it.
    OperatorCancelled,
}

/// Which state an approval is in, without the data that state carries.
///
/// The transition table is over kinds, for the same reason the task one is: legality does
/// not depend on who approved or why. This is also the value persisted in the `state` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalStateKind {
    /// The operator has not decided.
    Pending,
    /// The operator said yes. Terminal.
    Approved,
    /// The operator said no. Terminal.
    Rejected,
    /// A configurable TTL passed without a decision. Terminal.
    Expired,
    /// The proposal became moot before the operator decided. Terminal.
    Cancelled,
}

/// Every transition this system permits (ADR-0033).
///
/// Declared once, as data, and checked against. A `match` with its arms written out would
/// be the same information in a form a test cannot enumerate, and the property worth
/// testing is that *nothing else* is legal. Four edges, all out of [`ApprovalStateKind::Pending`];
/// every terminal state is terminal.
pub const LEGAL_APPROVAL_TRANSITIONS: [(ApprovalStateKind, ApprovalStateKind); 4] = [
    (ApprovalStateKind::Pending, ApprovalStateKind::Approved),
    (ApprovalStateKind::Pending, ApprovalStateKind::Rejected),
    (ApprovalStateKind::Pending, ApprovalStateKind::Expired),
    (ApprovalStateKind::Pending, ApprovalStateKind::Cancelled),
];

impl ApprovalStateKind {
    /// The text written to the `state` column.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    /// Reads a state back from a stored column.
    ///
    /// # Errors
    ///
    /// Returns [`UnknownApprovalState`] for a value this build does not know, rather than
    /// mapping it to a default: a row whose state cannot be read is a row whose approval
    /// must not be acted on.
    pub fn parse(value: &str) -> Result<Self, UnknownApprovalState> {
        match value {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "expired" => Ok(Self::Expired),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(UnknownApprovalState {
                value: other.to_owned(),
            }),
        }
    }

    /// Whether a transition from this state to `to` is one of the declared legal ones.
    ///
    /// # Errors
    ///
    /// Returns [`IllegalApprovalTransition`] naming both states. A self-transition is
    /// illegal too: a caller that re-applies a transition it already applied is acting on a
    /// stale read, and treating that as success is how a stale caller overwrites a newer
    /// state.
    pub fn may_transition_to(self, to: Self) -> Result<(), IllegalApprovalTransition> {
        if LEGAL_APPROVAL_TRANSITIONS.contains(&(self, to)) {
            Ok(())
        } else {
            Err(IllegalApprovalTransition { from: self, to })
        }
    }
}

impl fmt::Display for ApprovalStateKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A stored `state` column held a value this build does not know.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown approval state {value:?}")]
pub struct UnknownApprovalState {
    /// The unrecognised column value.
    pub value: String,
}

/// A transition that is not one of the declared legal ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("illegal approval transition {from} -> {to}")]
pub struct IllegalApprovalTransition {
    /// The state the approval was in.
    pub from: ApprovalStateKind,
    /// The state the caller tried to move it to.
    pub to: ApprovalStateKind,
}

/// Where an approval is in its lifecycle, with the decision metadata that state carries.
///
/// The decision metadata lives inside the terminal variant rather than beside the state,
/// so "a rejected row names the operator who rejected it" is a property of the type instead
/// of a rule in a document. Every transition out of `Pending` carries its metadata, so a
/// terminal approval cannot be built without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum ApprovalState {
    /// The operator has not decided.
    Pending,
    /// The operator said yes at `decided_at`.
    Approved {
        /// Who decided.
        operator: UserId,
        /// When, as RFC 3339.
        decided_at: String,
    },
    /// The operator said no at `decided_at`, naming `reason`.
    Rejected {
        /// Who decided.
        operator: UserId,
        /// When, as RFC 3339.
        decided_at: String,
        /// Why. The free-form half of the record: an operator writes a sentence, and a
        /// later reviewer reads it. The structured half is the variant itself.
        reason: String,
    },
    /// A configurable TTL passed without a decision at `decided_at`.
    Expired {
        /// When the sweep ran, as RFC 3339.
        decided_at: String,
    },
    /// The proposal became moot at `decided_at`, with `cause` naming how.
    Cancelled {
        /// When, as RFC 3339.
        decided_at: String,
        /// How.
        cause: CancellationCause,
    },
}

impl ApprovalState {
    /// Which state this is, without its data.
    #[must_use]
    pub fn kind(&self) -> ApprovalStateKind {
        match self {
            Self::Pending => ApprovalStateKind::Pending,
            Self::Approved { .. } => ApprovalStateKind::Approved,
            Self::Rejected { .. } => ApprovalStateKind::Rejected,
            Self::Expired { .. } => ApprovalStateKind::Expired,
            Self::Cancelled { .. } => ApprovalStateKind::Cancelled,
        }
    }

    /// When the decision was recorded, where there is one. `None` for [`Self::Pending`].
    #[must_use]
    pub fn decided_at(&self) -> Option<&str> {
        match self {
            Self::Pending => None,
            Self::Approved { decided_at, .. }
            | Self::Rejected { decided_at, .. }
            | Self::Expired { decided_at }
            | Self::Cancelled { decided_at, .. } => Some(decided_at.as_str()),
        }
    }

    /// Who decided, where a human did. `None` for [`Self::Pending`], [`Self::Expired`],
    /// and [`Self::Cancelled`] (which are system transitions, not operator ones).
    #[must_use]
    pub fn operator(&self) -> Option<&UserId> {
        match self {
            Self::Approved { operator, .. } | Self::Rejected { operator, .. } => Some(operator),
            _ => None,
        }
    }
}

/// An approval request: what is being asked, who produced it, and where the decision stands.
///
/// Fields are private because two of them carry rules: the state moves only through a
/// future `transition` method (slice 0035 wires it to the store CAS), and the identity
/// is derived from the content, not assigned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    id: ApprovalRequestId,
    task_id: TaskId,
    attempt: Attempt,
    proposal: Proposal,
    proposal_digest: ProposalDigest,
    state: ApprovalState,
    created_at: String,
    attribution: Attribution,
}

impl ApprovalRequest {
    /// Builds a pending approval for a task attempt.
    ///
    /// The identity is derived from the task id, the attempt and the proposal's content
    /// hash, so a retry of the same write under the same attempt converges on one row.
    #[must_use]
    pub fn pending(
        task_id: TaskId,
        attempt: Attempt,
        proposal: Proposal,
        created_at: String,
        attribution: Attribution,
    ) -> Self {
        let proposal_digest = proposal.digest();
        let id = ApprovalRequestId::derive(&task_id, attempt, &proposal_digest);
        Self {
            id,
            task_id,
            attempt,
            proposal,
            proposal_digest,
            state: ApprovalState::Pending,
            created_at,
            attribution,
        }
    }

    /// Rebuilds an approval from stored columns.
    ///
    /// The snapshot's fields are already validated values; what this check adds are the
    /// two invariants that span them: the stored identity equals the one derived from the
    /// task id, attempt and proposal digest, **and** the stored digest equals the hash of
    /// the stored proposal bytes. Checking only the identity lets a corruption that edits
    /// `proposal_bytes` alone (a different payload under the same digest and id) slip
    /// through, because the identity derivation reads the digest, not the bytes. Found by
    /// the 2026-12-09 adversarial review of slice 0034, finding 1.
    ///
    /// # Errors
    ///
    /// Returns [`ApprovalRehydrationError::IdentityMismatch`] when the stored id does not
    /// match the one its content would derive, or
    /// [`ApprovalRehydrationError::DigestMismatch`] when the stored digest does not match
    /// the hash of the stored proposal bytes. A row that disagrees with itself is a
    /// corrupted row, not one to act on.
    pub fn rehydrate(snapshot: ApprovalSnapshot) -> Result<Self, ApprovalRehydrationError> {
        let derived_digest = snapshot.proposal.digest();
        if derived_digest != snapshot.proposal_digest {
            return Err(ApprovalRehydrationError::DigestMismatch {
                stored: snapshot.proposal_digest.as_str().to_owned(),
                derived: derived_digest.as_str().to_owned(),
            });
        }
        let derived = ApprovalRequestId::derive(
            &snapshot.task_id,
            snapshot.attempt,
            &snapshot.proposal_digest,
        );
        if derived != snapshot.id {
            return Err(ApprovalRehydrationError::IdentityMismatch {
                stored: snapshot.id.as_str().to_owned(),
                derived: derived.as_str().to_owned(),
            });
        }
        Ok(Self {
            id: snapshot.id,
            task_id: snapshot.task_id,
            attempt: snapshot.attempt,
            proposal: snapshot.proposal,
            proposal_digest: snapshot.proposal_digest,
            state: snapshot.state,
            created_at: snapshot.created_at,
            attribution: snapshot.attribution,
        })
    }

    /// The approval's identity.
    #[must_use]
    pub fn id(&self) -> &ApprovalRequestId {
        &self.id
    }

    /// Which task attempt produced the proposal.
    #[must_use]
    pub fn task_id(&self) -> &TaskId {
        &self.task_id
    }

    /// Which attempt within the task.
    #[must_use]
    pub fn attempt(&self) -> Attempt {
        self.attempt
    }

    /// What the agent prepared.
    #[must_use]
    pub fn proposal(&self) -> &Proposal {
        &self.proposal
    }

    /// The proposal's content hash, which the identity derives from.
    #[must_use]
    pub fn proposal_digest(&self) -> &ProposalDigest {
        &self.proposal_digest
    }

    /// Where the approval is in its lifecycle.
    #[must_use]
    pub fn state(&self) -> &ApprovalState {
        &self.state
    }

    /// When the approval was first recorded, as RFC 3339.
    #[must_use]
    pub fn created_at(&self) -> &str {
        &self.created_at
    }

    /// Who is accountable for the proposal.
    #[must_use]
    pub fn attribution(&self) -> &Attribution {
        &self.attribution
    }

    /// A snapshot of every field, for a caller that persists one.
    #[must_use]
    pub fn snapshot(&self) -> ApprovalSnapshot {
        ApprovalSnapshot {
            id: self.id.clone(),
            task_id: self.task_id.clone(),
            attempt: self.attempt,
            proposal: self.proposal.clone(),
            proposal_digest: self.proposal_digest.clone(),
            state: self.state.clone(),
            created_at: self.created_at.clone(),
            attribution: self.attribution.clone(),
        }
    }
}

/// Every field of an [`ApprovalRequest`], flat and public, for crossing a persistence
/// boundary.
///
/// Mirrors [`crate::task::TaskSnapshot`]: the store takes an approval apart and puts one
/// back together without the type exposing setters for the fields that carry rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalSnapshot {
    /// The approval's identity.
    pub id: ApprovalRequestId,
    /// Which task produced the proposal.
    pub task_id: TaskId,
    /// Which attempt within the task.
    pub attempt: Attempt,
    /// What the agent prepared.
    pub proposal: Proposal,
    /// The proposal's content hash.
    pub proposal_digest: ProposalDigest,
    /// Where the approval is in its lifecycle.
    pub state: ApprovalState,
    /// When it was first recorded, as RFC 3339.
    pub created_at: String,
    /// Who is accountable for it.
    pub attribution: Attribution,
}

/// A rehydrated approval disagreed with itself: either its stored id does not match the
/// one its content derives, or its stored digest does not match the hash of its stored
/// proposal bytes. In either case the row was corrupted on disk, because both halves are
/// deterministic and were written by the same code that would re-derive them on read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalRehydrationError {
    /// The stored id was not the one the task id, attempt and digest would derive.
    #[error(
        "stored approval id {stored:?} disagrees with the identity derived from its content: {derived:?}"
    )]
    IdentityMismatch {
        /// What the row said.
        stored: String,
        /// What the content hashes to.
        derived: String,
    },
    /// The stored digest was not the hash of the stored proposal bytes.
    #[error(
        "stored proposal digest {stored:?} disagrees with the hash of the stored bytes: {derived:?}"
    )]
    DigestMismatch {
        /// What the row said.
        stored: String,
        /// What the bytes hash to.
        derived: String,
    },
}
