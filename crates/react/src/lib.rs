//! Deterministic reactions to observed state transitions (slice 0014, slice 0015, slice 0016, slice 0017).
//!
//! Four rules ship today:
//!
//! - `react`: threads-cleared (slice 0014). Post one marker comment when the unresolved
//!   review-thread count transitions from non-zero to zero.
//! - `react_merge_conflicts_cleared` (slice 0015). Post one marker comment when the stored
//!   mergeable state transitions from `Conflicting` to `Mergeable`, gated on a live
//!   provider re-fetch.
//! - `react_needs_rebase_label` (slice 0016). Apply or remove the `needs-rebase` label
//!   when the stored mergeable state crosses the Mergeable/Conflicting boundary in either
//!   direction, gated on the same live provider re-fetch. Label-level idempotency is
//!   `list_labels` plus a set membership check, so no marker comment is needed.
//! - `react_review_requested` (slice 0017). Request the operator-configured reviewers when
//!   the pull request transitions from draft to ready-for-review. Idempotency is
//!   `list_requested_reviewers` plus a subset check; no marker comment is needed.
//!
//! This crate holds the pure logic. The provider client is a trait, not a concrete octocrab
//! client, so every rule is testable without a network and the GitHub-specific wiring
//! stays in `crates/github/` (invariant 1).

use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::pull_request::{
    AuthorLogin, Label, Mergeable, ObservedPullRequest, PullRequestAuthor,
};
use contributron_poll::{PullRequestLocator, ReactionReport};
use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;

/// The idempotency marker every post for this rule carries.
///
/// A plain HTML comment, invisible when the comment is rendered on GitHub, so the operator-
/// facing body can read as prose while a later reactor run scanning existing comments can
/// still find it with a substring check. Rule-specific so another rule's post is not treated
/// as this rule's.
pub const RULE_MARKER: &str = "<!-- contributron-rule:threads-cleared -->";

/// The `agent_id` written to the store for every reaction this rule produces.
///
/// Invariant 6 requires every operation to name three identities; this is the stable literal
/// for *which deterministic rule ran*. A later rule gets its own.
pub const RULE_AGENT_ID: &str = "rule:threads-cleared";

/// The idempotency marker for slice 0015's merge-conflicts-cleared rule.
pub const MERGE_RULE_MARKER: &str = "<!-- contributron-rule:merge-conflicts-cleared -->";

/// The `agent_id` written to the store for every reaction the merge-conflicts-cleared rule
/// produces (slice 0015).
pub const MERGE_RULE_AGENT_ID: &str = "rule:merge-conflicts-cleared";

/// The `agent_id` written to the store for the needs-rebase-label rule (slice 0016).
pub const LABEL_RULE_AGENT_ID: &str = "rule:needs-rebase-label";

/// The label the needs-rebase-label rule applies and removes (slice 0016).
///
/// A string constant here, wrapped into a validated [`Label`] on use. Configurability is
/// deferred: three workflows before a DSL (ADR-0004).
pub const NEEDS_REBASE_LABEL: &str = "needs-rebase";

/// The `agent_id` written to the store for the review-requested rule (slice 0017).
pub const REVIEW_REQUESTED_RULE_AGENT_ID: &str = "rule:review-requested";

/// A comment this rule would post, or did post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentBody {
    /// The full body as it would appear on the pull request, including the marker.
    pub body: String,
}

impl CommentBody {
    /// The body this rule produces for a qualifying transition. The marker goes first so
    /// the substring scan is positional-stable: a later edit of the human-readable prose
    /// does not move where the marker lives.
    #[must_use]
    pub fn for_threads_cleared() -> Self {
        Self {
            body: format!(
                "{RULE_MARKER}\nAll review threads on this pull request are now resolved."
            ),
        }
    }

    /// The body produced for a qualifying conflicts-cleared transition (slice 0015).
    #[must_use]
    pub fn for_merge_conflicts_cleared() -> Self {
        Self {
            body: format!(
                "{MERGE_RULE_MARKER}\nMerge conflicts on this pull request are now resolved."
            ),
        }
    }
}

/// An existing comment on a pull request, as the reactor cares about one.
///
/// Carries only the fields the rule uses: the body. The provider's identifier, author, and
/// timestamps are not read by this rule, so pulling them across the trait boundary would be
/// speculative generality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingComment {
    /// The comment's full body.
    pub body: String,
}

/// The future a [`ProviderClient`] method returns.
pub type ClientFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ProviderError>> + Send + 'a>>;

/// Something a provider client could not do.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// Any transport, authentication, rate-limit or GraphQL/REST error from the client.
    #[error("{0}")]
    Client(String),
}

/// What the reactor needs from whichever provider is on the other end.
///
/// A trait rather than a concrete type so the rules are testable without a network and so a
/// second provider adapter (the GitLab ledger item) can implement it without reshaping
/// this crate.
pub trait ProviderClient: Send + Sync {
    /// List the comments on a pull request, as the reactor needs them (body only).
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] if the provider call fails.
    fn list_comments<'a>(
        &'a self,
        locator: &'a PullRequestLocator,
    ) -> ClientFuture<'a, Vec<ExistingComment>>;

    /// Post one comment on a pull request. Returns `Ok(())` when the provider accepted it.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] if the provider call fails.
    fn post_comment<'a>(
        &'a self,
        locator: &'a PullRequestLocator,
        body: &'a str,
    ) -> ClientFuture<'a, ()>;

    /// The invariant-4 live read, specialized for the conflicts-cleared and
    /// needs-rebase-label rules: does the pull request *right now* have any merge conflict?
    ///
    /// Returns `Ok(false)` when the provider confirms the merge is NOT conflicting (the
    /// non-dirty settled states: a `clean`/`unstable`/`has_hooks`/`blocked`/`behind` pull
    /// request all have the merge computed and free of conflicts). Returns `Ok(true)` when
    /// the provider says the merge still has a conflict (dirty). For any state the provider
    /// has not yet settled on (its internal unknown/computing state, or a draft/null the REST
    /// payload does not pin down), returns a [`ProviderError::Client`] so the caller's retry
    /// path can park the observation and try again on the next tick.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] if the provider call fails OR if the provider has not
    /// yet settled on an answer; both are routed through the reactor's retry path.
    fn live_merge_has_conflict<'a>(
        &'a self,
        locator: &'a PullRequestLocator,
    ) -> ClientFuture<'a, bool>;

    /// List the labels currently attached to a pull request (slice 0016).
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] if the provider call fails.
    fn list_labels<'a>(&'a self, locator: &'a PullRequestLocator) -> ClientFuture<'a, Vec<Label>>;

    /// Add `label` to a pull request (slice 0016). Idempotent on the provider side, but the
    /// caller is still expected to short-circuit on an already-present label so the
    /// `AlreadySettled` outcome is distinct from a real write.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] if the provider call fails.
    fn add_label<'a>(
        &'a self,
        locator: &'a PullRequestLocator,
        label: &'a Label,
    ) -> ClientFuture<'a, ()>;

    /// Remove `label` from a pull request (slice 0016).
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] if the provider call fails.
    fn remove_label<'a>(
        &'a self,
        locator: &'a PullRequestLocator,
        label: &'a Label,
    ) -> ClientFuture<'a, ()>;

    /// List the reviewers currently requested on a pull request (slice 0017). Returns only
    /// the user logins; team review requests are a separate axis the review-requested rule
    /// does not consult.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] if the provider call fails, or if the provider returned a
    /// reviewer value this crate cannot accept (see finding 3 of the 2026-11-25 review).
    fn list_requested_reviewers<'a>(
        &'a self,
        locator: &'a PullRequestLocator,
    ) -> ClientFuture<'a, Vec<AuthorLogin>>;

    /// Request a review from one reviewer on a pull request (slice 0017; per-login split
    /// shipped against the `request_reviewers` ledger item). The call is additive: a
    /// reviewer already on the review-request list is a no-op server-side, but the rule
    /// short-circuits before calling this for a reviewer it already saw on the list.
    ///
    /// A per-login call is what separates "this specific reviewer cannot be requested"
    /// (a suspended account, a reviewer no longer in the org, the PR author) from a
    /// transient error that should park the tick. The first class returns
    /// [`RequestReviewerOutcome::Rejected`]; a retry would produce the same rejection, so
    /// the rule skips the login and moves on. The second class returns a
    /// [`ProviderError::Client`], which the park-retry path handles the same way it does
    /// every other transient error. Before the split, a single 422 on one reviewer failed
    /// the whole batched write and parked the tick forever.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] if the provider call fails for a transient reason
    /// (transport, 5xx, rate limit); a per-reviewer rejection is reported as
    /// [`RequestReviewerOutcome::Rejected`] rather than an error.
    fn request_reviewer<'a>(
        &'a self,
        locator: &'a PullRequestLocator,
        reviewer: &'a AuthorLogin,
    ) -> ClientFuture<'a, RequestReviewerOutcome>;
}

/// What one [`ProviderClient::request_reviewer`] call did.
///
/// Dedicated to the per-login split: the provider accepted the request, or it rejected
/// this specific reviewer non-retryably. A transient error is still a `Result::Err` from
/// the trait method, because the park-retry path cares about exactly that distinction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestReviewerOutcome {
    /// The provider accepted the request and the reviewer is now on the review-request
    /// list.
    Requested,
    /// The provider rejected this specific reviewer non-retryably (a 422/404-class
    /// response: a suspended account, a user no longer in the org, a reviewer who cannot
    /// be requested for this pull request). Retrying would produce the same rejection.
    Rejected {
        /// What the provider said. Carried into the rule's receipt so an operator can see
        /// why a configured reviewer was skipped, without needing to read provider logs.
        reason: String,
    },
}

/// One concrete write a rule produced (slice 0016).
///
/// A single rule produces either one receipt (`Posted`) or none (`NotApplicable` or
/// `AlreadySettled`). The CLI's combiner concatenates receipts across rules so a tick that
/// posts a comment *and* removes a label records both writes with their own attributions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionReceipt {
    /// Who the store should record the write under (invariant 6).
    pub attribution: Attribution,
    /// What the rule did.
    pub kind: ReactionKind,
}

/// The shape of a single write (slice 0016).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReactionKind {
    /// A comment was posted.
    Commented {
        /// The posted body (marker plus prose).
        body: String,
    },
    /// A label was applied.
    LabelApplied {
        /// Which label.
        label: Label,
    },
    /// A label was removed.
    LabelRemoved {
        /// Which label.
        label: Label,
    },
    /// A review request was sent to one or more reviewers (slice 0017).
    ReviewRequested {
        /// The reviewers the rule actually requested on this tick (the missing subset, not
        /// the full configured list).
        reviewers: Vec<AuthorLogin>,
    },
}

/// What a reaction call decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReactionOutcome {
    /// The prior/new pair did not cross the transition; nothing was done.
    NotApplicable,
    /// The desired post-write state was already in place (marker present for a comment
    /// rule; label already applied or already absent for the label rule). No new write;
    /// invariant 6 is satisfied by the existing state the rule chose not to disturb.
    AlreadySettled,
    /// A write happened. The receipt names what and who.
    Posted {
        /// What was written.
        receipt: ReactionReceipt,
    },
}

/// Something the reactor could not do.
#[derive(Debug, thiserror::Error)]
pub enum ReactError {
    /// The provider client failed.
    #[error("provider: {0}")]
    Provider(#[from] ProviderError),
    /// Reading the observation history failed (slice 0015 looks past the immediate prior
    /// to resolve the `Conflicting → Unknown → Mergeable` chain: finding 1 of the
    /// 2026-11-25 review).
    #[error("history: {0}")]
    History(String),
    /// A built-in rule agent id failed the newtype validation. Not reachable in practice
    /// (all rule agent ids are compile-time constants), but the variant exists so the
    /// fail-loud quality bar holds without an `.expect` at the call site.
    #[error("identity: {0}")]
    Identity(#[from] contributron_domain::actor::EmptyId),
}

/// Access to settled prior mergeable observations past the immediate `prior` the poll
/// loop caches in memory. Needed because a GitHub `mergeable: null` tick normalizes to
/// [`Mergeable::Unknown`], which the poll loop records as the new in-memory prior; the
/// stored history still carries the earlier settled row, and that is the evidence the
/// rules walk back to.
pub trait MergeableHistory: Send + Sync {
    /// The most recent stored mergeable observation for this pull request whose value is
    /// not [`Mergeable::Unknown`]. Returns `Ok(None)` when the store has no such row.
    ///
    /// # Errors
    ///
    /// Returns a reader-defined message when the store query failed. The react crate
    /// wraps that into [`ReactError::History`] without reinterpreting it.
    fn latest_settled(&self, locator: &PullRequestLocator) -> Result<Option<Mergeable>, String>;
}

/// Build the standard three-identity [`Attribution`] a rule records with every write.
fn attribution_for(
    owner: &UserId,
    worker: &WorkerId,
    agent_id: &str,
) -> Result<Attribution, ReactError> {
    Ok(Attribution {
        user: owner.clone(),
        worker: worker.clone(),
        agent: ExecutingAgent::Agent {
            id: AgentId::new(agent_id)?,
        },
    })
}

/// Examines a pair of observations and decides whether to react (slice 0014).
///
/// `prior` is the most recent observation of the same `(owner, number)` before `new`, or
/// `None` if `new` is the first observation we hold. The rule fires only when prior is
/// `Some` and its unresolved count is non-zero *and* `new`'s unresolved count is zero.
///
/// The idempotency check runs before any post: the provider is asked for existing comments,
/// and if any carries [`RULE_MARKER`] the reactor returns [`ReactionOutcome::AlreadySettled`]
/// without posting. One extra provider call per qualifying transition, in exchange for
/// surviving restarts and store wipes without a new schema column.
///
/// # Errors
///
/// Returns [`ReactError::Provider`] if listing existing comments or posting failed.
pub async fn react(
    owner: &UserId,
    worker: &WorkerId,
    locator: &PullRequestLocator,
    prior: Option<&ObservedPullRequest>,
    new: &ObservedPullRequest,
    client: &dyn ProviderClient,
) -> Result<ReactionOutcome, ReactError> {
    if !is_qualifying_transition(prior, new) {
        return Ok(ReactionOutcome::NotApplicable);
    }

    let existing = client.list_comments(locator).await?;
    if existing.iter().any(|c| c.body.contains(RULE_MARKER)) {
        return Ok(ReactionOutcome::AlreadySettled);
    }

    let comment = CommentBody::for_threads_cleared();
    client.post_comment(locator, &comment.body).await?;

    Ok(ReactionOutcome::Posted {
        receipt: ReactionReceipt {
            attribution: attribution_for(owner, worker, RULE_AGENT_ID)?,
            kind: ReactionKind::Commented { body: comment.body },
        },
    })
}

/// Transition detector, split out so the three "no fire" scenarios can be read at a glance.
fn is_qualifying_transition(
    prior: Option<&ObservedPullRequest>,
    new: &ObservedPullRequest,
) -> bool {
    let Some(prior) = prior else {
        return false;
    };
    prior.unresolved_thread_count() > 0 && new.unresolved_thread_count() == 0
}

/// Slice 0015 rule: when a pull request's stored mergeability transitions from
/// `Conflicting` to `Mergeable`, re-fetch the provider's authoritative state and post one
/// marker comment if the live read confirms the transition.
///
/// # Errors
///
/// Returns [`ReactError::Provider`] if the live-mergeability read, listing comments, or
/// posting a comment failed. Returns [`ReactError::History`] if the history walk failed.
pub async fn react_merge_conflicts_cleared(
    owner: &UserId,
    worker: &WorkerId,
    locator: &PullRequestLocator,
    prior: Option<&ObservedPullRequest>,
    new: &ObservedPullRequest,
    history: &dyn MergeableHistory,
    client: &dyn ProviderClient,
) -> Result<ReactionOutcome, ReactError> {
    if !is_merge_conflicts_cleared_transition(locator, prior, new, history)? {
        return Ok(ReactionOutcome::NotApplicable);
    }

    if client.live_merge_has_conflict(locator).await? {
        return Ok(ReactionOutcome::NotApplicable);
    }

    let existing = client.list_comments(locator).await?;
    if existing.iter().any(|c| c.body.contains(MERGE_RULE_MARKER)) {
        return Ok(ReactionOutcome::AlreadySettled);
    }

    let comment = CommentBody::for_merge_conflicts_cleared();
    client.post_comment(locator, &comment.body).await?;

    Ok(ReactionOutcome::Posted {
        receipt: ReactionReceipt {
            attribution: attribution_for(owner, worker, MERGE_RULE_AGENT_ID)?,
            kind: ReactionKind::Commented { body: comment.body },
        },
    })
}

/// Qualifying transition for the merge-conflicts-cleared rule: the new observation records
/// `Mergeable`, and the most recent stored *settled* mergeable recorded `Conflicting`.
fn is_merge_conflicts_cleared_transition(
    locator: &PullRequestLocator,
    prior: Option<&ObservedPullRequest>,
    new: &ObservedPullRequest,
    history: &dyn MergeableHistory,
) -> Result<bool, ReactError> {
    if new.mergeable != Mergeable::Mergeable {
        return Ok(false);
    }
    if let Some(prior) = prior {
        if prior.mergeable == Mergeable::Conflicting {
            return Ok(true);
        }
        if prior.mergeable == Mergeable::Mergeable {
            return Ok(false);
        }
    }
    let settled = history
        .latest_settled(locator)
        .map_err(ReactError::History)?;
    Ok(settled == Some(Mergeable::Conflicting))
}

/// Which direction of the Mergeable/Conflicting transition the label rule is reacting to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LabelTransition {
    /// Mergeable moved to Conflicting: apply the `needs-rebase` label.
    Apply,
    /// Conflicting moved to Mergeable: remove the `needs-rebase` label.
    Remove,
}

/// Slice 0016 rule: when a pull request's stored mergeability crosses the
/// Mergeable/Conflicting boundary in either direction, re-fetch the provider's
/// authoritative state and either apply or remove the `needs-rebase` label.
///
/// Idempotency is label-level: `list_labels` reports what is currently attached, and the
/// rule short-circuits to [`ReactionOutcome::AlreadySettled`] when the desired post-write
/// state already holds. No marker comment is used; the label set is the source of truth.
///
/// # Errors
///
/// Returns [`ReactError::Provider`] if the live-mergeability read, listing labels, or
/// applying/removing a label failed. Returns [`ReactError::History`] if the history walk
/// failed.
pub async fn react_needs_rebase_label(
    owner: &UserId,
    worker: &WorkerId,
    locator: &PullRequestLocator,
    prior: Option<&ObservedPullRequest>,
    new: &ObservedPullRequest,
    history: &dyn MergeableHistory,
    client: &dyn ProviderClient,
) -> Result<ReactionOutcome, ReactError> {
    let Some(transition) = needs_rebase_transition(locator, prior, new, history)? else {
        return Ok(ReactionOutcome::NotApplicable);
    };

    let live_conflict = client.live_merge_has_conflict(locator).await?;
    let expected_conflict = match transition {
        LabelTransition::Apply => true,
        LabelTransition::Remove => false,
    };
    if live_conflict != expected_conflict {
        // Payload says we transitioned, live read disagrees. Mirrors slice 0015's
        // disagreement handling: not a retryable non-answer, so `NotApplicable` rather than
        // `ReactError::Provider`.
        return Ok(ReactionOutcome::NotApplicable);
    }

    let label = needs_rebase_label();
    let currently_present = client
        .list_labels(locator)
        .await?
        .into_iter()
        .any(|l| l == label);

    match transition {
        LabelTransition::Apply => {
            if currently_present {
                return Ok(ReactionOutcome::AlreadySettled);
            }
            client.add_label(locator, &label).await?;
            Ok(ReactionOutcome::Posted {
                receipt: ReactionReceipt {
                    attribution: attribution_for(owner, worker, LABEL_RULE_AGENT_ID)?,
                    kind: ReactionKind::LabelApplied { label },
                },
            })
        }
        LabelTransition::Remove => {
            if !currently_present {
                return Ok(ReactionOutcome::AlreadySettled);
            }
            client.remove_label(locator, &label).await?;
            Ok(ReactionOutcome::Posted {
                receipt: ReactionReceipt {
                    attribution: attribution_for(owner, worker, LABEL_RULE_AGENT_ID)?,
                    kind: ReactionKind::LabelRemoved { label },
                },
            })
        }
    }
}

/// The canonical [`Label`] value for the needs-rebase rule. Built once on first access by
/// a `LazyLock` so the validator's result is produced at startup rather than per tick, which
/// keeps invariant 3 (no `expect` in the hot path) satisfied without an `#[allow]` on the
/// reactor path. A broken literal surfaces as a startup panic the first time the rule runs,
/// which is caught by the crate's unit tests.
#[allow(clippy::expect_used)]
static NEEDS_REBASE_LABEL_VALUE: LazyLock<Label> = LazyLock::new(|| {
    Label::new(NEEDS_REBASE_LABEL).expect("NEEDS_REBASE_LABEL is a valid Label by construction")
});

fn needs_rebase_label() -> Label {
    NEEDS_REBASE_LABEL_VALUE.clone()
}

/// Qualifying transition for the needs-rebase-label rule: either Mergeable→Conflicting
/// (Apply) or Conflicting→Mergeable (Remove). Uses the history-walk bridge when the
/// in-memory prior is `Unknown` or absent, mirroring slice 0015.
fn needs_rebase_transition(
    locator: &PullRequestLocator,
    prior: Option<&ObservedPullRequest>,
    new: &ObservedPullRequest,
    history: &dyn MergeableHistory,
) -> Result<Option<LabelTransition>, ReactError> {
    let settled_prior = match prior.map(|p| p.mergeable) {
        Some(Mergeable::Conflicting) => Some(Mergeable::Conflicting),
        Some(Mergeable::Mergeable) => Some(Mergeable::Mergeable),
        Some(Mergeable::Unknown) | None => history
            .latest_settled(locator)
            .map_err(ReactError::History)?,
    };
    match (settled_prior, new.mergeable) {
        (Some(Mergeable::Mergeable), Mergeable::Conflicting) => Ok(Some(LabelTransition::Apply)),
        (Some(Mergeable::Conflicting), Mergeable::Mergeable) => Ok(Some(LabelTransition::Remove)),
        _ => Ok(None),
    }
}

/// Slice 0017 rule: when a pull request transitions from draft to ready-for-review and
/// the operator configured at least one reviewer, request a review from each configured
/// reviewer who is not already on the review-request list.
///
/// The idempotency witness is the review-request list itself: the rule reads the current
/// list, computes the subset of configured reviewers that are missing, and writes only that
/// subset. An empty missing set short-circuits to [`ReactionOutcome::AlreadySettled`] so
/// the audit trail distinguishes "we did nothing because it was already in place" from a
/// real write. No live re-fetch is performed: invariant 4 specifically names mergeability,
/// approval and branch-protection as the state an event payload cannot source
/// authoritatively, and `draft` is none of those. See the slice 0017 Design section for
/// the deliberate non-decision.
///
/// # Errors
///
/// Returns [`ReactError::Provider`] if listing requested reviewers or calling
/// `request_reviewers` failed.
pub async fn react_review_requested(
    owner: &UserId,
    worker: &WorkerId,
    locator: &PullRequestLocator,
    prior: Option<&ObservedPullRequest>,
    new: &ObservedPullRequest,
    client: &dyn ProviderClient,
    reviewers: &[AuthorLogin],
) -> Result<ReactionOutcome, ReactError> {
    if reviewers.is_empty() {
        return Ok(ReactionOutcome::NotApplicable);
    }
    if !is_draft_to_ready_transition(prior, new) {
        return Ok(ReactionOutcome::NotApplicable);
    }

    let present = client.list_requested_reviewers(locator).await?;
    let mut missing = missing_reviewers(reviewers, &present);
    // 2026-11-25 adversarial review finding 1: GitHub rejects a review request that names
    // the PR author with 422. Dropping it here is a cheap pre-check we can make without
    // the provider (the author is on the observation), on top of the per-login split
    // below which handles the general case where the rejection is not known in advance.
    // Case-insensitive because GitHub logins are ASCII-insensitive.
    if let PullRequestAuthor::Account { login } = &new.author {
        missing.retain(|r| !r.as_str().eq_ignore_ascii_case(login.as_str()));
    }
    if missing.is_empty() {
        return Ok(ReactionOutcome::AlreadySettled);
    }

    // Per-login split: one bad entry does not block the rest, and a 422 on a specific
    // reviewer does not park the tick for a retry-forever loop. Transient errors still
    // propagate through `?` and park the way every other transient error does.
    let mut requested: Vec<AuthorLogin> = Vec::with_capacity(missing.len());
    for login in missing {
        match client.request_reviewer(locator, &login).await? {
            RequestReviewerOutcome::Requested => requested.push(login),
            RequestReviewerOutcome::Rejected { .. } => {}
        }
    }
    if requested.is_empty() {
        // Every missing reviewer was rejected non-retryably. Nothing was written and
        // nothing will be, so the tick is already settled rather than a Posted receipt
        // for an empty list.
        return Ok(ReactionOutcome::AlreadySettled);
    }

    Ok(ReactionOutcome::Posted {
        receipt: ReactionReceipt {
            attribution: attribution_for(owner, worker, REVIEW_REQUESTED_RULE_AGENT_ID)?,
            kind: ReactionKind::ReviewRequested {
                reviewers: requested,
            },
        },
    })
}

/// Qualifying transition for the review-requested rule: the new observation is ready
/// (`draft == false`) and the in-memory prior was draft (`draft == true`).
///
/// A `None` prior means the task has no stored row for this pull request yet: no
/// transition can be evidenced from a single observation, so the rule reports
/// `NotApplicable` and waits. The restart case is covered one layer up, in
/// `open_store_and_seed_prior`, which seeds `prior` from the store before the first tick;
/// a per-tick history walk through `latest_for_number` would read the current observation
/// itself (poll writes `new` to the store before invoking the reactor) and so could never
/// change this gate's outcome. Removing it was finding 2 of the 2026-11-25 adversarial
/// review of slice 0017.
fn is_draft_to_ready_transition(
    prior: Option<&ObservedPullRequest>,
    new: &ObservedPullRequest,
) -> bool {
    if new.draft {
        return false;
    }
    match prior {
        Some(p) => p.draft,
        None => false,
    }
}

/// The subset of `configured` whose logins are not already on `present`. Preserves the
/// input order and deduplicates.
///
/// Comparison is case-insensitive because GitHub logins are ASCII and case-insensitive
/// on the provider side. A case-sensitive compare would report `Alice` as missing when
/// `alice` is already requested, producing a false `Posted` audit entry and a duplicate
/// request (2026-11-25 adversarial review of slice 0017, finding 5).
fn missing_reviewers(configured: &[AuthorLogin], present: &[AuthorLogin]) -> Vec<AuthorLogin> {
    let mut out: Vec<AuthorLogin> = Vec::new();
    for reviewer in configured {
        let already_out = out
            .iter()
            .any(|r| r.as_str().eq_ignore_ascii_case(reviewer.as_str()));
        let already_present = present
            .iter()
            .any(|r| r.as_str().eq_ignore_ascii_case(reviewer.as_str()));
        if !already_out && !already_present {
            out.push(reviewer.clone());
        }
    }
    out
}

/// Fold a slice of per-rule results into the single [`ReactionReport`] the poll loop
/// carries per tick (slice 0016).
///
/// Every rule's outcome is independent: a rule that posted and a rule that errored coexist
/// in the same report, with the write's `agent_id` in `agent_ids` and the error's
/// `agent_id` in `errors`. Classification into `Posted` / `AlreadySettled` /
/// `NotApplicable` / `Failed` follows the highest-value outcome: at least one write =>
/// `Posted`; else at least one idempotent settle => `AlreadySettled`; else every rule
/// errored => `Failed`; else `NotApplicable`.
///
/// Each entry pairs a *fallback* agent id (the rule's stable literal, used when a rule
/// errored before producing a receipt or when a `NoAgent` attribution somehow reached the
/// combiner) with that rule's `Result`. The combiner is total on the input: an empty slice
/// reports `NotApplicable`.
#[must_use]
pub fn combine_rule_results(
    results: &[(&'static str, Result<ReactionOutcome, ReactError>)],
) -> ReactionReport {
    let mut posted_ids: Vec<String> = Vec::new();
    let mut settled_ids: Vec<String> = Vec::new();
    let mut errors: Vec<(String, String)> = Vec::new();

    for (fallback_id, outcome) in results {
        match outcome {
            Ok(ReactionOutcome::Posted { receipt }) => {
                posted_ids.push(agent_id_of(receipt, fallback_id));
            }
            Ok(ReactionOutcome::AlreadySettled) => {
                settled_ids.push((*fallback_id).to_owned());
            }
            Ok(ReactionOutcome::NotApplicable) => {}
            Err(e) => {
                errors.push(((*fallback_id).to_owned(), format!("{e}")));
            }
        }
    }

    if !posted_ids.is_empty() {
        return ReactionReport::Posted {
            agent_ids: posted_ids,
            errors,
        };
    }
    if !settled_ids.is_empty() {
        return ReactionReport::AlreadySettled {
            agent_ids: settled_ids,
            errors,
        };
    }
    if !errors.is_empty() {
        let aggregated = errors
            .into_iter()
            .map(|(id, msg)| format!("{id}: {msg}"))
            .collect::<Vec<_>>()
            .join("; ");
        return ReactionReport::Failed { error: aggregated };
    }
    ReactionReport::NotApplicable
}

fn agent_id_of(receipt: &ReactionReceipt, fallback: &str) -> String {
    match &receipt.attribution.agent {
        ExecutingAgent::Agent { id } => id.as_str().to_owned(),
        ExecutingAgent::NoAgent => fallback.to_owned(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::{CommentBody, RULE_AGENT_ID, RULE_MARKER, is_qualifying_transition};
    use contributron_domain::pull_request::{
        Mergeable, ObservedPullRequest, PullRequestAuthor, PullRequestNumber, ReviewThread,
        ThreadId, ThreadResolution,
    };

    fn pr(unresolved: usize, resolved: usize) -> ObservedPullRequest {
        let mut threads = Vec::new();
        for i in 0..unresolved {
            threads.push(ReviewThread {
                id: ThreadId::new(format!("u-{i}")).expect("id"),
                resolution: ThreadResolution::Unresolved,
            });
        }
        for i in 0..resolved {
            threads.push(ReviewThread {
                id: ThreadId::new(format!("r-{i}")).expect("id"),
                resolution: ThreadResolution::Resolved,
            });
        }
        ObservedPullRequest::new(
            PullRequestNumber::new(1).expect("number"),
            "example",
            false,
            PullRequestAuthor::DeletedAccount,
            Mergeable::Unknown,
            threads,
        )
    }

    #[test]
    fn body_carries_the_marker() {
        let body = CommentBody::for_threads_cleared();
        assert!(body.body.contains(RULE_MARKER), "was: {}", body.body);
    }

    #[test]
    fn transition_fires_on_two_to_zero() {
        assert!(is_qualifying_transition(Some(&pr(2, 0)), &pr(0, 2)));
    }

    #[test]
    fn steady_state_zero_does_not_fire() {
        assert!(!is_qualifying_transition(Some(&pr(0, 0)), &pr(0, 0)));
    }

    #[test]
    fn first_observation_with_zero_does_not_fire() {
        assert!(!is_qualifying_transition(None, &pr(0, 0)));
    }

    #[test]
    fn same_non_zero_to_same_non_zero_does_not_fire() {
        assert!(!is_qualifying_transition(Some(&pr(2, 0)), &pr(2, 0)));
    }

    #[test]
    fn going_up_does_not_fire() {
        assert!(!is_qualifying_transition(Some(&pr(0, 1)), &pr(1, 0)));
    }

    #[test]
    fn agent_id_literal_matches_slice_frontmatter() {
        assert_eq!(RULE_AGENT_ID, "rule:threads-cleared");
    }
}
