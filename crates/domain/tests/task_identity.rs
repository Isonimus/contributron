//! Slice 0025, Definition of Done scenario 1: a task's identity is derived from the
//! observation and the agent, so two dispatches of the same work are one task.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod task_fixture;

use contributron_domain::actor::AgentId;
use contributron_domain::task::{MalformedTaskId, TaskId};
use task_fixture::{AGENT, event_id, task_for};

/// Written down before this test was first run and derived independently of the
/// implementation: the SHA-256 of `"{event_id}:{agent_id}"`, obtained by piping that string
/// through `sha256sum`:
///
/// ```text
/// printf '%s' '5f2f36cbb50c57ca23aecdff7914b79bf60b2dd3d2b941ed0e896e8a309c4d8a:agent:investigator' | sha256sum
/// ```
///
/// The left half is the pinned event identity from `identity.rs`, which uses the same
/// observation fixture. A literal rather than a second call to `TaskId::derive`, because
/// comparing the function to itself would pass for any value, including a per-process random
/// one. Stored task rows are keyed on this digest, so a change here orphans every row written
/// before it: that is what makes the pin worth its maintenance.
const PINNED_TASK_ID: &str = "b7db0507764a9899002ec387e25536e0d2f99ad391d29f552852ac125d69d338";

#[test]
fn task_id_is_the_digest_of_the_event_and_the_agent() {
    assert_eq!(task_for(AGENT).id().as_str(), PINNED_TASK_ID);
}

#[test]
fn two_independently_built_tasks_for_the_same_pair_share_an_id() {
    // Every field is constructed twice, separately, rather than cloned: the claim is that the
    // identity depends on the observation and the agent alone, not on object identity.
    let first = task_for(AGENT);
    let second = task_for(AGENT);

    assert_eq!(first.id(), second.id());
    assert_eq!(first, second);
}

#[test]
fn a_different_agent_on_the_same_observation_is_a_different_task() {
    // Two agents asked about one event are two units of work. If the identity ignored the
    // agent, the second dispatch would find the first one's row and never run.
    assert_ne!(task_for(AGENT).id(), task_for("agent:auditor").id());
}

#[test]
fn deriving_and_rebuilding_from_storage_agree() {
    let derived = TaskId::derive(
        &event_id(),
        &AgentId::new(AGENT).expect("a non-empty agent id"),
    );
    let rebuilt = TaskId::from_stored(derived.as_str()).expect("a well-formed digest");

    assert_eq!(derived, rebuilt);
}

#[test]
fn a_stored_value_that_is_not_a_digest_is_refused() {
    // A hand-edited or truncated column must not become an identity that silently matches
    // nothing. Upper-case hex is refused too: the digest is rendered lowercase, so anything
    // else did not come from this code.
    for candidate in [
        "",
        "not-a-digest",
        "b7db0507764a9899002ec387e25536e0d2f99ad391d29f552852ac125d69d3",
        "b7db0507764a9899002ec387e25536e0d2f99ad391d29f552852ac125d69d3388",
        "B7DB0507764A9899002EC387E25536E0D2F99AD391D29F552852AC125D69D338",
    ] {
        let refused: Result<TaskId, MalformedTaskId> = TaskId::from_stored(candidate);
        assert!(
            refused.is_err(),
            "{candidate:?} must not be accepted as a task id"
        );
    }
}
