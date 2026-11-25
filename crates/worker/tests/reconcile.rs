//! Slice 0027, scenarios 10 to 12: the startup pass reclaims the attempts whose worker
//! cannot exist, leaves a live worker's attempt alone, clears the worktree bookkeeping of
//! what it reclaimed, and stops at `Lost` rather than re-queueing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{GitRepo, open_store, task, task_in};
use contributron_domain::task::{Attempt, Task, TaskState, TaskStateKind, WorkerLiveness};
use contributron_store::EventStore;
use contributron_worker::liveness::{LostReason, ProcFs};
use contributron_worker::reconcile::{ReconciledRepository, reconcile};
use contributron_worker::worktree::AttemptWorktrees;
use tempfile::TempDir;

/// A liveness record whose process is genuinely gone: a child, reaped before the record is
/// built. See `liveness.rs` for why a reaped pid is not reissued in this window.
fn dead_worker() -> WorkerLiveness {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("true is available");
    let pid = child.id();
    child.wait().expect("reap");
    WorkerLiveness::new(pid, 760_852, current_boot_id()).expect("a well-formed record")
}

/// The repository the `task` fixture names, so a pass is in scope by default.
fn fixture_repository() -> ReconciledRepository {
    ReconciledRepository::new("octo-org", "project")
}

fn current_boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .expect("a boot id")
        .trim()
        .to_owned()
}

/// Writes a task and moves it to `Running` under `worker`, as a dispatcher would.
fn running(store: &EventStore, mut task: Task, worker: WorkerLiveness) -> Task {
    store.write_task(&task).expect("write");
    store
        .transition_task(&mut task, TaskState::Running { worker })
        .expect("queued to running is legal");
    task
}

#[test]
fn a_dead_owners_task_is_reclaimed_and_a_live_owners_task_is_left_alone() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let database = TempDir::new().expect("tmp");
    let store = open_store(&database.path().join("events.sqlite3"));
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");
    let proc_fs = ProcFs::host();

    let abandoned = running(
        &store,
        task("abandoned", "agent:investigator", repo.head_sha()),
        dead_worker(),
    );
    let held = running(
        &store,
        task("held", "agent:investigator", repo.head_sha()),
        proc_fs.current().expect("this process is readable"),
    );
    for owner in [&abandoned, &held] {
        worktrees
            .claim(owner.id(), owner.attempt(), repo.head_sha())
            .expect("claim");
    }

    let pass =
        reconcile(&store, &worktrees, &proc_fs, &fixture_repository()).expect("the pass completes");

    assert!(pass.is_clean(), "every reclaimed worktree was cleared");
    assert_eq!(pass.reclaimed.len(), 1);
    assert_eq!(pass.reclaimed[0].task_id.as_str(), abandoned.id().as_str());
    assert_eq!(
        pass.reclaimed[0].attempt,
        Attempt::FIRST,
        "the reclaim does not touch the attempt counter",
    );
    assert!(matches!(
        pass.reclaimed[0].reason,
        LostReason::ProcessGone { .. }
    ));
    assert_eq!(pass.left_running.len(), 1);
    assert_eq!(pass.left_running[0].as_str(), held.id().as_str());

    let reclaimed = store
        .read_task(abandoned.id())
        .expect("read")
        .expect("the row is there");
    assert_eq!(reclaimed.state().kind(), TaskStateKind::Lost);
    assert_eq!(reclaimed.attempt(), Attempt::FIRST);

    let untouched = store
        .read_task(held.id())
        .expect("read")
        .expect("the row is there");
    assert_eq!(untouched.state().kind(), TaskStateKind::Running);
    assert_eq!(
        untouched.state().worker().map(WorkerLiveness::pid),
        Some(std::process::id()),
        "the live owner's liveness columns are untouched",
    );

    // One new transition row for the reclaimed task (queued to running, then running to
    // lost) and none for the one left alone (queued to running only).
    assert_eq!(
        store
            .task_transitions(abandoned.id())
            .expect("transitions")
            .len(),
        2,
    );
    assert_eq!(
        store
            .task_transitions(held.id())
            .expect("transitions")
            .len(),
        1,
    );
}

#[test]
fn reclaiming_clears_the_locked_worktree_and_its_branch() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let database = TempDir::new().expect("tmp");
    let store = open_store(&database.path().join("events.sqlite3"));
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");
    let proc_fs = ProcFs::host();

    let abandoned = running(
        &store,
        task("abandoned", "agent:investigator", repo.head_sha()),
        dead_worker(),
    );
    let claimed = worktrees
        .claim(abandoned.id(), abandoned.attempt(), repo.head_sha())
        .expect("claim");
    assert!(
        worktrees
            .is_locked(abandoned.id(), abandoned.attempt())
            .expect("listing"),
    );

    let pass =
        reconcile(&store, &worktrees, &proc_fs, &fixture_repository()).expect("the pass completes");

    assert!(pass.is_clean());
    assert!(
        !claimed.path().exists(),
        "the abandoned checkout was unlocked and removed",
    );
    assert!(
        !repo.has_branch(claimed.branch()),
        "the attempt's branch was deleted",
    );
    let listing = repo.git(&["worktree", "list", "--porcelain"]);
    assert!(
        !listing.contains(&claimed.path().to_string_lossy().into_owned()),
        "git no longer reports the worktree, listing was:\n{listing}",
    );
}

#[test]
fn a_reclaimed_task_stays_lost_and_is_not_re_queued() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let database = TempDir::new().expect("tmp");
    let store = open_store(&database.path().join("events.sqlite3"));
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");

    let abandoned = running(
        &store,
        task("abandoned", "agent:investigator", repo.head_sha()),
        dead_worker(),
    );
    worktrees
        .claim(abandoned.id(), abandoned.attempt(), repo.head_sha())
        .expect("claim");

    let pass = reconcile(&store, &worktrees, &ProcFs::host(), &fixture_repository())
        .expect("the pass completes");
    assert!(pass.is_clean());

    // ADR-0023 charges the `Lost` to `Queued` edge with incrementing the attempt, which
    // makes it a re-dispatch decision. A reclaim pass that also re-queued would be choosing
    // a retry policy, and `Failed` deliberately has no such edge at all.
    let reclaimed = store
        .read_task(abandoned.id())
        .expect("read")
        .expect("the row is there");
    assert_eq!(reclaimed.state().kind(), TaskStateKind::Lost);
    assert_eq!(reclaimed.attempt(), Attempt::FIRST);
    let kinds: Vec<TaskStateKind> = store
        .task_transitions(abandoned.id())
        .expect("transitions")
        .iter()
        .map(|recorded| recorded.to)
        .collect();
    assert_eq!(
        kinds,
        vec![TaskStateKind::Running, TaskStateKind::Lost],
        "the pass recorded one transition and stopped",
    );
}

#[test]
fn a_worktree_that_cannot_be_cleared_is_reported_rather_than_swallowed() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let database = TempDir::new().expect("tmp");
    let store = open_store(&database.path().join("events.sqlite3"));
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");

    let abandoned = running(
        &store,
        task("abandoned", "agent:investigator", repo.head_sha()),
        dead_worker(),
    );
    worktrees
        .claim(abandoned.id(), abandoned.attempt(), repo.head_sha())
        .expect("claim");
    // The repository itself is gone from under the worker, so every git call against it
    // fails. This is what a moved or deleted checkout looks like, and it is the case where a
    // locked worktree genuinely cannot be cleared.
    std::fs::remove_dir_all(repo.path().join(".git")).expect("remove the repository");

    let pass = reconcile(&store, &worktrees, &ProcFs::host(), &fixture_repository())
        .expect("the pass completes");

    assert!(!pass.is_clean(), "the failed cleanup is visible");
    assert_eq!(pass.cleanup_failures.len(), 1);
    assert_eq!(
        pass.cleanup_failures[0].task_id.as_str(),
        abandoned.id().as_str(),
    );
    // The state change is not withheld by a cleanup that failed: the worker is gone either
    // way, and the row's correctness does not depend on git's bookkeeping. ADR-0024 makes an
    // unresolvable claim an operator's problem rather than a retry's.
    assert_eq!(pass.reclaimed.len(), 1);
    assert_eq!(
        store
            .read_task(abandoned.id())
            .expect("read")
            .expect("the row is there")
            .state()
            .kind(),
        TaskStateKind::Lost,
    );
}

/// From the 2026-11-25 adversarial review of slice 0027. What this test proves is that a pass
/// following a partially completed one reaches the right state: the worktree is already gone
/// and the row is still `Running`, and the pass reclaims it without error.
///
/// What it does not prove is the statement order that makes that state the reachable one.
/// Cleanup now runs before the state change, so a process death in between leaves the row
/// `Running` with a dead owner, which this test then recovers from; the reverse order left a
/// `Lost` row with a locked worktree that nothing revisits, because only `Running` rows are
/// read here. Reversing the two statements does not fail any test in this suite, which was
/// checked rather than assumed: discriminating them needs the process killed between two
/// statements. The order is therefore argued in the code comment and carried as a ledger
/// item, not claimed as verified.
#[test]
fn a_pass_interrupted_after_the_cleanup_recovers_on_the_next_run() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let database = TempDir::new().expect("tmp");
    let store = open_store(&database.path().join("events.sqlite3"));
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");

    let abandoned = running(
        &store,
        task("abandoned", "agent:investigator", repo.head_sha()),
        dead_worker(),
    );
    worktrees
        .claim(abandoned.id(), abandoned.attempt(), repo.head_sha())
        .expect("claim");
    // Exactly the state a crash between the two steps leaves: the worktree is cleared and the
    // row was never transitioned.
    worktrees
        .release(abandoned.id(), abandoned.attempt())
        .expect("release");

    let pass = reconcile(&store, &worktrees, &ProcFs::host(), &fixture_repository())
        .expect("the pass completes");

    assert!(
        pass.is_clean(),
        "the second pass has nothing left to clear and says so",
    );
    assert_eq!(pass.reclaimed.len(), 1);
    assert_eq!(
        store
            .read_task(abandoned.id())
            .expect("read")
            .expect("the row is there")
            .state()
            .kind(),
        TaskStateKind::Lost,
    );
}

/// Regression, same review: an unreadable liveness signal aborted the whole pass through `?`,
/// discarding the record of every task already reclaimed and skipping the prune.
#[test]
fn an_unreadable_signal_leaves_one_task_undecided_without_abandoning_the_pass() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let database = TempDir::new().expect("tmp");
    let store = open_store(&database.path().join("events.sqlite3"));
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");

    // A fixture process table: one pid with a readable stat record whose start time does not
    // match what the task recorded, and one whose record is unparseable.
    let proc_root = TempDir::new().expect("tmp");
    let boot_id_path = proc_root.path().join("boot_id");
    let boot_id = "c0ffee00-0000-4000-8000-000000000001";
    std::fs::write(&boot_id_path, format!("{boot_id}\n")).expect("write");
    let readable_pid = 4_321_u32;
    let unreadable_pid = 4_322_u32;
    for (pid, record) in [
        (
            readable_pid,
            format!(
                "{readable_pid} (worker) S {} 760852 x",
                vec!["0"; 18].join(" ")
            ),
        ),
        (
            unreadable_pid,
            "nothing resembling a stat record".to_owned(),
        ),
    ] {
        let pid_dir = proc_root.path().join(pid.to_string());
        std::fs::create_dir_all(&pid_dir).expect("mkdir");
        std::fs::write(pid_dir.join("stat"), record).expect("write");
    }
    let proc_fs = ProcFs::rooted_at(proc_root.path(), &boot_id_path);

    let reclaimable = running(
        &store,
        task("reclaimable", "agent:investigator", repo.head_sha()),
        WorkerLiveness::new(readable_pid, 999_999, boot_id).expect("a well-formed record"),
    );
    let undecidable = running(
        &store,
        task("undecidable", "agent:investigator", repo.head_sha()),
        WorkerLiveness::new(unreadable_pid, 760_852, boot_id).expect("a well-formed record"),
    );
    worktrees
        .claim(reclaimable.id(), reclaimable.attempt(), repo.head_sha())
        .expect("claim");

    let pass = reconcile(&store, &worktrees, &proc_fs, &fixture_repository())
        .expect("the pass completes despite the unreadable record");

    assert_eq!(pass.reclaimed.len(), 1, "the decidable task was reclaimed");
    assert_eq!(
        pass.reclaimed[0].task_id.as_str(),
        reclaimable.id().as_str(),
    );
    assert_eq!(pass.unclassified.len(), 1);
    assert_eq!(
        pass.unclassified[0].task_id.as_str(),
        undecidable.id().as_str(),
    );
    assert!(
        !pass.is_clean(),
        "an undecided task is unfinished business, not a clean pass",
    );
    // No verdict is guessed for the undecidable one in either direction.
    assert_eq!(
        store
            .read_task(undecidable.id())
            .expect("read")
            .expect("the row is there")
            .state()
            .kind(),
        TaskStateKind::Running,
    );
    assert_eq!(
        store
            .read_task(reclaimable.id())
            .expect("read")
            .expect("the row is there")
            .state()
            .kind(),
        TaskStateKind::Lost,
    );
}

/// Regression, same review: the pass read every `Running` task in the store while holding one
/// repository's worktrees, so another repository's task was marked `Lost` and its worktree
/// was then "cleared" through the wrong repository. The row ended up `Lost` with its real
/// worktree still locked, and no later pass reads a `Lost` row.
#[test]
fn a_task_of_another_repository_is_left_for_that_repositorys_pass() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let database = TempDir::new().expect("tmp");
    let store = open_store(&database.path().join("events.sqlite3"));
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");

    let elsewhere = running(
        &store,
        task_in(
            "other-org",
            "other-project",
            "elsewhere",
            "agent:investigator",
            repo.head_sha(),
        ),
        dead_worker(),
    );

    let pass = reconcile(&store, &worktrees, &ProcFs::host(), &fixture_repository())
        .expect("the pass completes");

    assert!(pass.reclaimed.is_empty(), "not this pass's task to reclaim");
    assert_eq!(pass.other_repositories.len(), 1);
    assert_eq!(pass.other_repositories[0].as_str(), elsewhere.id().as_str(),);
    assert!(
        pass.is_clean(),
        "another repository's task is not unfinished business for this pass",
    );
    assert_eq!(
        store
            .read_task(elsewhere.id())
            .expect("read")
            .expect("the row is there")
            .state()
            .kind(),
        TaskStateKind::Running,
        "its own pass decides, with its own worktrees",
    );
}
