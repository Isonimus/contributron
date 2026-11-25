//! The task fixture the slice 0025 tests share.
//!
//! The observation is byte-identical to the one `identity.rs` pins, so the event identity the
//! task id derives from is itself a pinned value rather than an incidental one.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::event::{EventId, PullRequestObservation};
use contributron_domain::pull_request::{
    AuthorLogin, Mergeable, ObservedPullRequest, PullRequestAuthor, PullRequestNumber,
    ReviewThread, ThreadId, ThreadResolution,
};
use contributron_domain::task::{
    Capability, CapabilitySet, RepositoryContext, Task, TaskDescription, TaskLimits, WorkerLiveness,
};

/// The agent most of these tests dispatch to.
pub(crate) const AGENT: &str = "agent:investigator";

/// The observation whose identity `identity.rs` pins.
pub(crate) fn observation() -> PullRequestObservation {
    PullRequestObservation::new(
        Attribution {
            user: UserId::new("local-operator").expect("static test id"),
            worker: WorkerId::new("cli").expect("static test id"),
            agent: ExecutingAgent::NoAgent,
        },
        ObservedPullRequest::new(
            PullRequestNumber::new(7).expect("seven is a valid pull request number"),
            "slice 0007",
            false,
            PullRequestAuthor::Account {
                login: AuthorLogin::new("Isonimus").expect("a non-empty login"),
            },
            Mergeable::Unknown,
            vec![ReviewThread {
                id: ThreadId::new("T1").expect("a non-empty identifier"),
                resolution: ThreadResolution::Unresolved,
            }],
        ),
    )
}

/// That observation's identity.
pub(crate) fn event_id() -> EventId {
    observation().event_id().expect("encodes canonically")
}

/// The attribution a task carries: three identities, the agent named.
pub(crate) fn attribution(agent: &str) -> Attribution {
    Attribution {
        user: UserId::new("local-operator").expect("static test id"),
        worker: WorkerId::new("cli").expect("static test id"),
        agent: ExecutingAgent::Agent {
            id: AgentId::new(agent).expect("a non-empty agent id"),
        },
    }
}

/// The capability set M3 dispatches: read the checkout, the pull request, the threads.
pub(crate) fn capabilities() -> CapabilitySet {
    CapabilitySet::new([
        Capability::ReadWorktree,
        Capability::ReadPullRequestMetadata,
        Capability::ReadReviewThreads,
    ])
}

/// The repository context the fixture observation describes.
pub(crate) fn repository_context() -> RepositoryContext {
    RepositoryContext::new(
        "octo-org",
        "project",
        PullRequestNumber::new(7).expect("seven is a valid pull request number"),
        "0f7a1dcb3f6a7a27e2b8b2cd8f2f8f6d4bb9e3a1",
    )
    .expect("every field is present")
}

/// A queued task for `agent`, built from the pinned observation.
pub(crate) fn task_for(agent: &str) -> Task {
    Task::queued(
        &event_id(),
        attribution(agent),
        TaskDescription::new("Explain why the review thread on this pull request is unresolved")
            .expect("a non-empty description"),
        repository_context(),
        capabilities(),
        TaskLimits::new(600, 65_536).expect("both limits are non-zero"),
    )
    .expect("the attribution names an agent")
}

/// A liveness record standing in for a live worker.
pub(crate) fn liveness() -> WorkerLiveness {
    WorkerLiveness::new(4_321, 760_852, "f1f7cb0e-5a21-4d1b-9c0a-2d8e6b3f4a11")
        .expect("a non-zero pid and a non-empty boot id")
}
