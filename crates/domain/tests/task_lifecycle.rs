//! Slice 0025, Definition of Done scenarios 3 to 6, and the test standing invariant 11 names:
//! the lifecycle permits exactly the five declared transitions, refuses every other pair with
//! an error rather than a no-op, and never re-dispatches a `Failed` task.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod task_fixture;

use contributron_domain::task::{
    Attempt, BreachedLimit, FailureReason, LEGAL_TRANSITIONS, Task, TaskState, TaskStateKind,
    TransitionError,
};
use task_fixture::{AGENT, liveness, task_for};

/// Every state, so a pair can be drawn from the full product rather than from a shortlist
/// someone kept in sync by hand.
const ALL_STATES: [TaskStateKind; 5] = [
    TaskStateKind::Queued,
    TaskStateKind::Running,
    TaskStateKind::Reported,
    TaskStateKind::Failed,
    TaskStateKind::Lost,
];

/// The transition table as ADR-0023 states it, written out here independently of the constant
/// the implementation checks against. Asserting the implementation's array against this one is
/// what makes the matrix below a test rather than a tautology: a stray edge added to
/// `LEGAL_TRANSITIONS` fails here, not silently in production.
const DECLARED_BY_ADR_0023: [(TaskStateKind, TaskStateKind); 5] = [
    (TaskStateKind::Queued, TaskStateKind::Running),
    (TaskStateKind::Running, TaskStateKind::Reported),
    (TaskStateKind::Running, TaskStateKind::Failed),
    (TaskStateKind::Running, TaskStateKind::Lost),
    (TaskStateKind::Lost, TaskStateKind::Queued),
];

fn failure() -> TaskState {
    TaskState::Failed {
        reason: FailureReason::ExitCode { code: 2 },
    }
}

/// Drives a task to `kind` through legal transitions only, so the starting state of every
/// matrix case is one the machine itself produced.
fn task_in(kind: TaskStateKind) -> Task {
    let mut task = task_for(AGENT);
    let path: &[TaskState] = match kind {
        TaskStateKind::Queued => &[],
        // `Failed` shares this path and then takes one more step below, because the failure
        // reason is built once rather than cloned into the slice.
        TaskStateKind::Running | TaskStateKind::Failed => {
            &[TaskState::Running { worker: liveness() }]
        }
        TaskStateKind::Reported => &[
            TaskState::Running { worker: liveness() },
            TaskState::Reported,
        ],
        TaskStateKind::Lost => &[TaskState::Running { worker: liveness() }, TaskState::Lost],
    };
    for step in path {
        task.transition(step.clone()).expect("a legal step");
    }
    if kind == TaskStateKind::Failed {
        task.transition(failure()).expect("a legal step");
    }
    assert_eq!(task.state().kind(), kind, "fixture reached the wrong state");
    task
}

/// A destination state of `kind`, carrying whatever data that state requires.
fn destination(kind: TaskStateKind) -> TaskState {
    match kind {
        TaskStateKind::Queued => TaskState::Queued,
        TaskStateKind::Running => TaskState::Running { worker: liveness() },
        TaskStateKind::Reported => TaskState::Reported,
        TaskStateKind::Failed => failure(),
        TaskStateKind::Lost => TaskState::Lost,
    }
}

#[test]
fn the_implementation_declares_exactly_the_transitions_the_adr_does() {
    assert_eq!(LEGAL_TRANSITIONS, DECLARED_BY_ADR_0023);
}

#[test]
fn every_state_pair_matches_the_declared_transition_table() {
    let mut checked = 0_usize;
    for from in ALL_STATES {
        for to in ALL_STATES {
            let expected_legal = DECLARED_BY_ADR_0023.contains(&(from, to));
            let mut task = task_in(from);
            let result = task.transition(destination(to));

            if expected_legal {
                result.expect("a declared transition must be accepted");
                assert_eq!(task.state().kind(), to);
            } else {
                let refused = result.expect_err("an undeclared transition must be refused");
                match refused {
                    TransitionError::Illegal(illegal) => {
                        assert_eq!(illegal.from, from);
                        assert_eq!(illegal.to, to);
                    }
                    TransitionError::Attempt(overflow) => {
                        panic!("expected an illegal-transition error, got {overflow:?}")
                    }
                }
                // Refusing is not enough: the task must be untouched, because a caller that
                // acts on the returned error still holds this value.
                assert_eq!(task.state().kind(), from, "a refusal must change nothing");
            }
            checked = checked.saturating_add(1);
        }
    }
    assert_eq!(checked, 25, "every ordered pair of five states was covered");
}

#[test]
fn a_self_transition_is_refused_rather_than_treated_as_a_no_op() {
    // A caller re-applying a transition it already applied is acting on a stale read. Calling
    // that success is how a stale caller silently overwrites a newer state.
    for kind in ALL_STATES {
        let mut task = task_in(kind);
        assert!(
            task.transition(destination(kind)).is_err(),
            "{kind} -> {kind} must be refused"
        );
    }
}

#[test]
fn failed_never_returns_to_queued() {
    // ADR-0023 gives `Failed` no outgoing edge on purpose: `advance_or_park` re-runs a parked
    // tick every interval forever, and inheriting that for an agent task would re-run minutes
    // of work against a permanent failure. Re-dispatching a failed task is an operator action.
    let mut task = task_in(TaskStateKind::Failed);

    let refused = task
        .transition(TaskState::Queued)
        .expect_err("a failed task is not automatically re-dispatched");
    assert!(matches!(refused, TransitionError::Illegal(_)));
    assert_eq!(task.state().kind(), TaskStateKind::Failed);

    // And no other edge out of it either, which is the half that would let a retry sneak in
    // through `Running`.
    for kind in ALL_STATES {
        assert!(
            task_in(TaskStateKind::Failed)
                .transition(destination(kind))
                .is_err(),
            "failed -> {kind} must be refused"
        );
    }
}

#[test]
fn lost_to_queued_increments_the_attempt_and_keeps_the_identity() {
    let mut task = task_for(AGENT);
    let identity = task.id().clone();
    assert_eq!(task.attempt(), Attempt::FIRST);

    for expected_attempt in 2..=4_u32 {
        task.transition(TaskState::Running { worker: liveness() })
            .expect("queued -> running");
        task.transition(TaskState::Lost).expect("running -> lost");
        task.transition(TaskState::Queued).expect("lost -> queued");

        assert_eq!(task.attempt().get(), expected_attempt);
        assert_eq!(task.id(), &identity, "a retry is the same task");
    }
}

#[test]
fn a_legal_transition_that_is_not_the_retry_edge_leaves_the_attempt_alone() {
    // The attempt counter is the number of times a worker died holding this task, so it must
    // not move on the ordinary path through the machine (ADR-0023 consequence 3).
    let mut task = task_for(AGENT);
    task.transition(TaskState::Running { worker: liveness() })
        .expect("queued -> running");
    assert_eq!(task.attempt().get(), 1);
    task.transition(TaskState::Reported)
        .expect("running -> reported");
    assert_eq!(task.attempt().get(), 1);
}

#[test]
fn a_running_task_names_its_owning_worker_and_a_terminal_one_does_not() {
    // Standing invariant 12's second clause. The liveness record lives inside the `Running`
    // variant, so this is a property of the type: there is no way to hold a running task
    // without a pid, start-time and boot id, and no way to read one off a terminal task.
    let mut task = task_in(TaskStateKind::Running);
    let worker = task.state().worker().expect("a running task has a worker");
    assert_eq!(worker.pid(), 4_321);
    assert_eq!(worker.start_time_ticks(), 760_852);
    assert_eq!(worker.boot_id(), "f1f7cb0e-5a21-4d1b-9c0a-2d8e6b3f4a11");

    task.transition(TaskState::Reported)
        .expect("running -> reported");
    assert!(
        task.state().worker().is_none(),
        "a terminal task must not carry a pid that outlived its meaning"
    );
}

#[test]
fn a_failed_task_carries_why_and_a_running_one_does_not() {
    let mut task = task_in(TaskStateKind::Running);
    assert!(task.state().failure_reason().is_none());

    task.transition(TaskState::Failed {
        reason: FailureReason::LimitBreached {
            limit: BreachedLimit::WallClock,
        },
    })
    .expect("running -> failed");

    assert_eq!(
        task.state().failure_reason(),
        Some(&FailureReason::LimitBreached {
            limit: BreachedLimit::WallClock
        })
    );
    assert!(task.state().worker().is_none());
}

#[test]
fn the_state_column_text_round_trips() {
    // The `state` column is this text, so a parse that disagreed with the render would make
    // every stored task unreadable by the build that wrote it.
    for kind in ALL_STATES {
        assert_eq!(
            TaskStateKind::parse(kind.as_str()).expect("its own rendering"),
            kind
        );
    }
    assert!(TaskStateKind::parse("in-progress").is_err());
    assert!(TaskStateKind::parse("").is_err());
}
