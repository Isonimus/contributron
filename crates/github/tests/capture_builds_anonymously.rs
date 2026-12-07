//! Slice 0030: the capture client accepts `Option<String>` for its token, building
//! `octocrab` anonymously when `None` and with `personal_token` when `Some`. Asserting the
//! builder result keeps a later refactor from silently restoring the construction-time
//! refusal that ADR-0013 consequence 3 forbids on the read path.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use contributron_github::build_graphql_client_for_test as build;

// `octocrab::Octocrab::builder().build()` instantiates `tower::buffer::Buffer`, which
// requires a running Tokio runtime even though the function is synchronous; the tests are
// `#[tokio::test]` so the builder has one to attach to.

#[tokio::test]
async fn anonymous_builder_returns_ok() {
    build(None).expect("octocrab builds without a personal_token");
}

#[tokio::test]
async fn credentialed_builder_still_returns_ok() {
    build(Some("ghp_dummy".to_owned())).expect("octocrab builds with a personal_token");
}
