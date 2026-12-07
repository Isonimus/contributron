//! Shared fixtures for the react crate's integration tests.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use contributron_domain::pull_request::{
    AuthorLogin, Label, Mergeable, ObservedPullRequest, PullRequestAuthor, PullRequestNumber,
    ReviewThread, ThreadId, ThreadResolution,
};
use contributron_poll::PullRequestLocator;
use contributron_react::{
    ClientFuture, ExistingComment, MergeableHistory, ProviderClient, ProviderError,
    RequestReviewerOutcome,
};
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Mutex;

/// Build an observation with `unresolved` + `resolved` threads, numbered.
pub fn pr(unresolved: usize, resolved: usize) -> ObservedPullRequest {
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

/// Build an observation whose mergeability is the given value and whose thread list is
/// empty: slice 0015 rule #2 reacts to the merge-state transition and does not look at
/// threads.
pub fn pr_with_mergeable(mergeable: Mergeable) -> ObservedPullRequest {
    ObservedPullRequest::new(
        PullRequestNumber::new(1).expect("number"),
        "example",
        false,
        PullRequestAuthor::DeletedAccount,
        mergeable,
        Vec::new(),
    )
}

/// Build an observation whose `draft` flag is the given value and whose threads/
/// mergeability are the slice 0017 don't-care defaults. Author is `DeletedAccount`, which
/// cannot collide with any configured reviewer login.
pub fn pr_with_draft(draft: bool) -> ObservedPullRequest {
    ObservedPullRequest::new(
        PullRequestNumber::new(1).expect("number"),
        "example",
        draft,
        PullRequestAuthor::DeletedAccount,
        Mergeable::Unknown,
        Vec::new(),
    )
}

/// Build an observation whose `draft` flag and `author` login are the given values. Used by
/// the slice 0017 author-skip regression test (2026-11-25 adversarial review finding 1).
pub fn pr_with_draft_and_author(draft: bool, author_login: &str) -> ObservedPullRequest {
    ObservedPullRequest::new(
        PullRequestNumber::new(1).expect("number"),
        "example",
        draft,
        PullRequestAuthor::Account {
            login: AuthorLogin::new(author_login).expect("login"),
        },
        Mergeable::Unknown,
        Vec::new(),
    )
}

/// A validated author login value, for configuring reviewer lists in the slice 0017 tests.
pub fn login(value: &str) -> AuthorLogin {
    AuthorLogin::new(value).expect("login")
}

pub fn locator() -> PullRequestLocator {
    PullRequestLocator {
        owner: "alice".to_owned(),
        repo: "project".to_owned(),
        number: 1,
    }
}

/// What the live-merge read should return on the next call. `NoConflict` is the default
/// so slice-0014 tests that never touch the merge path are unaffected.
#[derive(Debug, Clone, Copy)]
pub enum LiveMerge {
    /// The live provider has settled on "no conflict present" (clean/unstable/blocked/…).
    NoConflict,
    /// The live provider still reports a conflict (`dirty`).
    StillConflicting,
    /// The live provider has not yet settled; the rule must surface this as a Failed
    /// reaction so the park-and-retry path drives another attempt.
    Computing,
}

/// Fake provider client: in-memory comments, labels and review-request list, records every
/// post, label mutation and review-request call, a swappable live-merge response for
/// slice 0015/0016 tests, and the mergeable-history slot for slice 0015. Doubles as a
/// [`MergeableHistory`] for history-walk tests.
#[derive(Debug)]
pub struct FakeClient {
    existing: Mutex<Vec<ExistingComment>>,
    posted: Mutex<Vec<String>>,
    live: Mutex<LiveMerge>,
    history: Mutex<Option<Mergeable>>,
    history_err: Mutex<Option<String>>,
    labels: Mutex<BTreeSet<String>>,
    labels_err: Mutex<Option<String>>,
    added_labels: Mutex<Vec<String>>,
    removed_labels: Mutex<Vec<String>>,
    requested_reviewers: Mutex<Vec<String>>,
    requested_reviewers_err: Mutex<Option<String>>,
    /// Transient per-login errors: set one, consumed by the next `request_reviewer` on
    /// that login, propagated as `ProviderError::Client`.
    request_reviewer_errs: Mutex<BTreeMap<String, String>>,
    /// Permanent per-login rejections (the 422/404 class). A login listed here is reported
    /// as `RequestReviewerOutcome::Rejected` on every `request_reviewer` call for it, so a
    /// retry would see the same answer.
    request_reviewer_rejections: Mutex<BTreeMap<String, String>>,
    /// Every login `request_reviewer` was called with, in order. One entry per call, so a
    /// test can assert the per-login split happened.
    request_reviewer_calls: Mutex<Vec<String>>,
}

impl Default for FakeClient {
    fn default() -> Self {
        Self {
            existing: Mutex::new(Vec::new()),
            posted: Mutex::new(Vec::new()),
            live: Mutex::new(LiveMerge::NoConflict),
            history: Mutex::new(None),
            history_err: Mutex::new(None),
            labels: Mutex::new(BTreeSet::new()),
            labels_err: Mutex::new(None),
            added_labels: Mutex::new(Vec::new()),
            removed_labels: Mutex::new(Vec::new()),
            requested_reviewers: Mutex::new(Vec::new()),
            requested_reviewers_err: Mutex::new(None),
            request_reviewer_errs: Mutex::new(BTreeMap::new()),
            request_reviewer_rejections: Mutex::new(BTreeMap::new()),
            request_reviewer_calls: Mutex::new(Vec::new()),
        }
    }
}

impl FakeClient {
    pub fn with_existing(bodies: impl IntoIterator<Item = String>) -> Self {
        let existing = bodies
            .into_iter()
            .map(|body| ExistingComment { body })
            .collect();
        Self {
            existing: Mutex::new(existing),
            ..Self::default()
        }
    }

    pub fn posts(&self) -> Vec<String> {
        self.posted.lock().expect("posted").clone()
    }

    /// Flip the live-merge response the fake returns on the next calls.
    pub fn set_live(&self, state: LiveMerge) {
        *self.live.lock().expect("live") = state;
    }

    /// Configure what the fake's `MergeableHistory::latest_settled` returns.
    pub fn set_history(&self, found: Option<Mergeable>) {
        *self.history.lock().expect("history") = found;
    }

    /// Force the history query to error on the next call.
    pub fn set_history_err(&self, message: impl Into<String>) {
        *self.history_err.lock().expect("history_err") = Some(message.into());
    }

    /// Seed the labels currently attached to the pull request.
    pub fn set_labels(&self, labels: impl IntoIterator<Item = &'static str>) {
        let mut guard = self.labels.lock().expect("labels");
        guard.clear();
        for l in labels {
            guard.insert(l.to_owned());
        }
    }

    /// Force the label list to error on the next call.
    pub fn set_labels_err(&self, message: impl Into<String>) {
        *self.labels_err.lock().expect("labels_err") = Some(message.into());
    }

    /// Snapshot of the labels currently attached.
    pub fn labels_snapshot(&self) -> BTreeSet<String> {
        self.labels.lock().expect("labels").clone()
    }

    /// Everything `add_label` was called with, in order.
    pub fn added_labels(&self) -> Vec<String> {
        self.added_labels.lock().expect("added").clone()
    }

    /// Everything `remove_label` was called with, in order.
    pub fn removed_labels(&self) -> Vec<String> {
        self.removed_labels.lock().expect("removed").clone()
    }

    /// Seed the reviewers currently on the review-request list.
    pub fn set_requested_reviewers(&self, reviewers: impl IntoIterator<Item = &'static str>) {
        let mut guard = self
            .requested_reviewers
            .lock()
            .expect("requested_reviewers");
        guard.clear();
        for r in reviewers {
            guard.push(r.to_owned());
        }
    }

    /// Force the `list_requested_reviewers` call to error on the next call.
    pub fn set_requested_reviewers_err(&self, message: impl Into<String>) {
        *self
            .requested_reviewers_err
            .lock()
            .expect("requested_reviewers_err") = Some(message.into());
    }

    /// Force the next `request_reviewer` call for `login` to return a transient error. The
    /// error is consumed by that call; subsequent calls for the same login succeed unless
    /// another error is seeded. This is the shape callers use to drive the park-retry
    /// path.
    pub fn set_request_reviewer_transient_err(
        &self,
        login: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.request_reviewer_errs
            .lock()
            .expect("request_reviewer_errs")
            .insert(login.into(), message.into());
    }

    /// Force every `request_reviewer` call for `login` to return
    /// `RequestReviewerOutcome::Rejected` with `reason`. Rejection is persistent (the
    /// 422/404 class), so a retry sees the same answer.
    pub fn set_request_reviewer_rejection(
        &self,
        login: impl Into<String>,
        reason: impl Into<String>,
    ) {
        self.request_reviewer_rejections
            .lock()
            .expect("request_reviewer_rejections")
            .insert(login.into(), reason.into());
    }

    /// Every login `request_reviewer` was called with, in order. One entry per call, so a
    /// test can assert the per-login split happened and in which order.
    pub fn request_reviewer_calls(&self) -> Vec<String> {
        self.request_reviewer_calls
            .lock()
            .expect("request_reviewer_calls")
            .clone()
    }

    /// Snapshot of who is currently on the review-request list (after applied writes).
    pub fn requested_reviewers_snapshot(&self) -> Vec<String> {
        self.requested_reviewers
            .lock()
            .expect("requested_reviewers")
            .clone()
    }
}

impl MergeableHistory for FakeClient {
    fn latest_settled(&self, _locator: &PullRequestLocator) -> Result<Option<Mergeable>, String> {
        if let Some(msg) = self.history_err.lock().expect("history_err").clone() {
            return Err(msg);
        }
        Ok(*self.history.lock().expect("history"))
    }
}

impl ProviderClient for FakeClient {
    fn list_comments<'a>(
        &'a self,
        _locator: &'a PullRequestLocator,
    ) -> ClientFuture<'a, Vec<ExistingComment>> {
        let existing = self.existing.lock().expect("existing").clone();
        Box::pin(async move { Ok(existing) })
    }

    fn post_comment<'a>(
        &'a self,
        _locator: &'a PullRequestLocator,
        body: &'a str,
    ) -> ClientFuture<'a, ()> {
        let body = body.to_owned();
        Box::pin(async move {
            self.existing
                .lock()
                .map_err(|e| ProviderError::Client(format!("poisoned existing lock: {e}")))?
                .push(ExistingComment { body: body.clone() });
            self.posted
                .lock()
                .map_err(|e| ProviderError::Client(format!("poisoned posted lock: {e}")))?
                .push(body);
            Ok(())
        })
    }

    fn live_merge_has_conflict<'a>(
        &'a self,
        _locator: &'a PullRequestLocator,
    ) -> ClientFuture<'a, bool> {
        let live = *self.live.lock().expect("live");
        Box::pin(async move {
            match live {
                LiveMerge::NoConflict => Ok(false),
                LiveMerge::StillConflicting => Ok(true),
                LiveMerge::Computing => Err(ProviderError::Client(
                    "live merge state still computing".to_owned(),
                )),
            }
        })
    }

    fn list_labels<'a>(&'a self, _locator: &'a PullRequestLocator) -> ClientFuture<'a, Vec<Label>> {
        if let Some(msg) = self.labels_err.lock().expect("labels_err").clone() {
            return Box::pin(async move { Err(ProviderError::Client(msg)) });
        }
        let snapshot = self.labels.lock().expect("labels").clone();
        Box::pin(async move {
            Ok(snapshot
                .into_iter()
                .filter_map(|s| Label::new(s).ok())
                .collect())
        })
    }

    fn add_label<'a>(
        &'a self,
        _locator: &'a PullRequestLocator,
        label: &'a Label,
    ) -> ClientFuture<'a, ()> {
        let name = label.as_str().to_owned();
        Box::pin(async move {
            self.added_labels
                .lock()
                .map_err(|e| ProviderError::Client(format!("poisoned added lock: {e}")))?
                .push(name.clone());
            self.labels
                .lock()
                .map_err(|e| ProviderError::Client(format!("poisoned labels lock: {e}")))?
                .insert(name);
            Ok(())
        })
    }

    fn remove_label<'a>(
        &'a self,
        _locator: &'a PullRequestLocator,
        label: &'a Label,
    ) -> ClientFuture<'a, ()> {
        let name = label.as_str().to_owned();
        Box::pin(async move {
            self.removed_labels
                .lock()
                .map_err(|e| ProviderError::Client(format!("poisoned removed lock: {e}")))?
                .push(name.clone());
            self.labels
                .lock()
                .map_err(|e| ProviderError::Client(format!("poisoned labels lock: {e}")))?
                .remove(&name);
            Ok(())
        })
    }

    fn list_requested_reviewers<'a>(
        &'a self,
        _locator: &'a PullRequestLocator,
    ) -> ClientFuture<'a, Vec<AuthorLogin>> {
        if let Some(msg) = self
            .requested_reviewers_err
            .lock()
            .expect("requested_reviewers_err")
            .clone()
        {
            return Box::pin(async move { Err(ProviderError::Client(msg)) });
        }
        let snapshot = self
            .requested_reviewers
            .lock()
            .expect("requested_reviewers")
            .clone();
        Box::pin(async move {
            let mut out = Vec::with_capacity(snapshot.len());
            for name in snapshot {
                out.push(AuthorLogin::new(name).map_err(|_| {
                    ProviderError::Client(
                        "fake returned a login that does not pass AuthorLogin::new".to_owned(),
                    )
                })?);
            }
            Ok(out)
        })
    }

    fn request_reviewer<'a>(
        &'a self,
        _locator: &'a PullRequestLocator,
        reviewer: &'a AuthorLogin,
    ) -> ClientFuture<'a, RequestReviewerOutcome> {
        let name = reviewer.as_str().to_owned();
        Box::pin(async move {
            self.request_reviewer_calls
                .lock()
                .map_err(|e| {
                    ProviderError::Client(format!("poisoned request_reviewer_calls: {e}"))
                })?
                .push(name.clone());
            // Transient error: consumed by this call so a follow-up succeeds.
            if let Some(msg) = self
                .request_reviewer_errs
                .lock()
                .map_err(|e| ProviderError::Client(format!("poisoned request_reviewer_errs: {e}")))?
                .remove(&name)
            {
                return Err(ProviderError::Client(msg));
            }
            // Permanent rejection: a retry sees the same reason.
            if let Some(reason) = self
                .request_reviewer_rejections
                .lock()
                .map_err(|e| {
                    ProviderError::Client(format!("poisoned request_reviewer_rejections: {e}"))
                })?
                .get(&name)
                .cloned()
            {
                return Ok(RequestReviewerOutcome::Rejected { reason });
            }
            let mut guard = self
                .requested_reviewers
                .lock()
                .map_err(|e| ProviderError::Client(format!("poisoned requested_reviewers: {e}")))?;
            if !guard.iter().any(|r| r == &name) {
                guard.push(name);
            }
            Ok(RequestReviewerOutcome::Requested)
        })
    }
}
