//! Slice 0025, Definition of Done scenario 2: every field of the task contract refuses the
//! values that would make the contract meaningless, and names which field it refused.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod task_fixture;

use contributron_domain::actor::{Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::pull_request::PullRequestNumber;
use contributron_domain::task::{
    Attempt, CapabilitySet, InvalidTaskLimits, InvalidWorkerLiveness, RepositoryContext, Task,
    TaskDescription, TaskLimits, TaskWithoutAgent, WorkerLiveness,
};
use task_fixture::{AGENT, capabilities, event_id, repository_context};

fn number() -> PullRequestNumber {
    PullRequestNumber::new(7).expect("seven is a valid pull request number")
}

#[test]
fn a_blank_description_is_refused_and_names_the_field() {
    for blank in ["", "   ", "\t\n"] {
        let refused = TaskDescription::new(blank).expect_err("a blank description is not a task");
        assert_eq!(refused.field, "task description");
    }
}

#[test]
fn a_description_is_stored_trimmed() {
    // Matching the identity newtypes: a padded value compares equal to its unpadded form, so
    // two dispatches that differ only in whitespace are not two different questions.
    let padded = TaskDescription::new("  investigate the thread  ").expect("non-blank");
    assert_eq!(padded.as_str(), "investigate the thread");
}

#[test]
fn a_blank_repository_context_field_is_refused_and_names_it() {
    let cases = [
        ("", "project", "deadbeef", "repository owner"),
        ("octo-org", "  ", "deadbeef", "repository name"),
        ("octo-org", "project", "", "head sha"),
    ];
    for (owner, repo, head_sha, expected_field) in cases {
        let refused = RepositoryContext::new(owner, repo, number(), head_sha)
            .expect_err("a blank field is not a context");
        assert_eq!(refused.field, expected_field);
    }
}

#[test]
fn a_zero_wall_clock_limit_is_refused() {
    // A limit that cannot be enforced is not a limit, and zero seconds is a task that cannot
    // run at all rather than one that runs unbounded.
    assert_eq!(
        TaskLimits::new(0, 65_536).expect_err("zero is not a wall clock"),
        InvalidTaskLimits::ZeroWallClock
    );
}

#[test]
fn a_zero_output_limit_is_refused() {
    assert_eq!(
        TaskLimits::new(600, 0).expect_err("zero is not an output budget"),
        InvalidTaskLimits::ZeroMaxOutputBytes
    );
}

#[test]
fn the_wall_clock_limit_round_trips_as_whole_seconds() {
    // The stored column is whole seconds, so the accessor and the Duration view must agree:
    // a limit that survives persistence as a different number is a limit nobody declared.
    let limits = TaskLimits::new(600, 65_536).expect("both non-zero");
    assert_eq!(limits.wall_clock_secs(), 600);
    assert_eq!(limits.wall_clock().as_secs(), 600);
}

#[test]
fn a_zero_pid_is_not_a_worker() {
    assert_eq!(
        WorkerLiveness::new(0, 760_852, "boot").expect_err("pid zero is no process"),
        InvalidWorkerLiveness::ZeroPid
    );
}

#[test]
fn a_blank_boot_id_is_refused() {
    // Without the boot id, a pid and a start-time collide across a reboot, which is exactly
    // the event most likely to have killed the worker (ADR-0024).
    assert_eq!(
        WorkerLiveness::new(4_321, 760_852, "  ").expect_err("a boot id is required"),
        InvalidWorkerLiveness::BlankBootId
    );
}

#[test]
fn a_task_whose_attribution_names_no_agent_is_refused() {
    let refused = Task::queued(
        &event_id(),
        Attribution::local_operator(
            UserId::new("local-operator").expect("static test id"),
            WorkerId::new("cli").expect("static test id"),
        ),
        TaskDescription::new("investigate").expect("non-blank"),
        repository_context(),
        capabilities(),
        TaskLimits::new(600, 65_536).expect("both non-zero"),
    )
    .expect_err("a task with no agent is not a task");

    assert_eq!(refused, TaskWithoutAgent);
}

#[test]
fn a_task_is_built_with_an_explicit_agent_and_starts_at_attempt_one() {
    let task = task_fixture::task_for(AGENT);

    assert_eq!(task.attempt(), Attempt::FIRST);
    assert_eq!(task.attempt().get(), 1);
    assert!(matches!(
        task.attribution().agent,
        ExecutingAgent::Agent { .. }
    ));
}

#[test]
fn a_stored_attempt_of_zero_is_refused() {
    // Attempts count from one, so a stored zero is a corrupt row rather than a task nobody
    // has tried yet.
    assert!(Attempt::from_stored(0).is_err());
    assert_eq!(Attempt::from_stored(3).expect("non-zero").get(), 3);
}

#[test]
fn the_capability_vocabulary_is_a_set_and_duplicates_collapse() {
    use contributron_domain::task::Capability;

    let duplicated = CapabilitySet::new([
        Capability::ReadWorktree,
        Capability::ReadWorktree,
        Capability::ReadReviewThreads,
    ]);

    assert_eq!(duplicated.len(), 2);
    assert!(duplicated.contains(Capability::ReadWorktree));
    assert!(!duplicated.contains(Capability::ReadPullRequestMetadata));
    // Ordered, because the set is serialized into a stored column and two equal tasks must
    // produce the same bytes.
    assert_eq!(
        duplicated.iter().collect::<Vec<_>>(),
        vec![Capability::ReadWorktree, Capability::ReadReviewThreads]
    );
    assert!(CapabilitySet::default().is_empty());
}
