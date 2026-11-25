//! Slice 0027, scenarios 1 to 4: an attempt gets its own worktree at the task's recorded
//! `head_sha`, the claim is locked and names the task, the lock blocks removal, and a second
//! attempt is not blocked by the leftovers of the first.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{GitRepo, task};
use contributron_domain::task::Attempt;
use contributron_worker::worktree::{AttemptWorktrees, branch_name};
use tempfile::TempDir;

#[test]
fn an_attempt_gets_a_worktree_at_the_tasks_recorded_head_sha() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");
    let task = task("slice 0027", "agent:investigator", repo.head_sha());

    let claimed = worktrees
        .claim(task.id(), task.attempt(), repo.head_sha())
        .expect("claim");

    assert!(claimed.path().is_dir(), "the checkout is materialized");
    assert_eq!(
        claimed.path(),
        worktrees
            .path_for(task.id(), task.attempt())
            .expect("path")
            .as_path(),
        "the path is derived from the task id and the attempt, not invented by the claim",
    );
    // The worktree is at that exact commit, not merely somewhere in its history: the agent
    // reads the pull request's head state and nothing else.
    assert_eq!(
        GitRepo::git_in(claimed.path(), &["rev-parse", "HEAD"]).trim(),
        repo.head_sha(),
    );
    assert_eq!(
        claimed.branch(),
        branch_name(task.id(), task.attempt())
            .expect("branch name")
            .as_str(),
    );
    assert!(
        repo.has_branch(claimed.branch()),
        "the branch was created from the detached checkout",
    );
}

#[test]
fn the_claim_is_locked_and_the_reason_names_the_task_and_attempt() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");
    let task = task("slice 0027", "agent:investigator", repo.head_sha());

    worktrees
        .claim(task.id(), task.attempt(), repo.head_sha())
        .expect("claim");

    assert!(
        worktrees
            .is_locked(task.id(), task.attempt())
            .expect("listing"),
        "git reports the claim as locked",
    );
    let listing = repo.git(&["worktree", "list", "--porcelain"]);
    // The full id, not the shortened one in the path: an operator who finds an abandoned
    // worktree must be able to name the task from the lock alone.
    assert!(
        listing.contains(task.id().as_str()),
        "the lock reason names the full task id, listing was:\n{listing}",
    );
    assert!(
        listing.contains(&format!("attempt {}", task.attempt())),
        "the lock reason names the attempt, listing was:\n{listing}",
    );
}

#[test]
fn a_locked_claim_refuses_removal_until_it_is_deliberately_unlocked() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");
    let task = task("slice 0027", "agent:investigator", repo.head_sha());
    let claimed = worktrees
        .claim(task.id(), task.attempt(), repo.head_sha())
        .expect("claim");
    let path = claimed.path().to_string_lossy().into_owned();

    // Not through `release`, which unlocks first by design. This asserts the property
    // ADR-0024 depends on: `--force` does not break the claim, so an unresolved claim has to
    // be cleared deliberately rather than steamrolled by the next run.
    let stderr = repo.git_expecting_failure(&["worktree", "remove", "--force", &path]);

    assert!(
        stderr.contains("locked"),
        "git refused for the lock reason, stderr was:\n{stderr}",
    );
    assert!(claimed.path().is_dir(), "the checkout survived the refusal");

    worktrees
        .release(task.id(), task.attempt())
        .expect("release unlocks, removes and deletes the branch");
    assert!(!claimed.path().exists(), "release cleared the checkout");
    assert!(
        !repo.has_branch(claimed.branch()),
        "release deleted the attempt's branch",
    );
}

#[test]
fn a_second_attempt_is_not_blocked_by_a_cleanup_that_never_ran() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");
    let task = task("slice 0027", "agent:investigator", repo.head_sha());
    let first = Attempt::FIRST;
    let second = first.next().expect("a second attempt");

    let claimed_first = worktrees
        .claim(task.id(), first, repo.head_sha())
        .expect("claim the first attempt");
    // The first attempt's worker vanished: nothing released the worktree and nothing deleted
    // the branch. This is the state a lost worker leaves behind.
    let claimed_second = worktrees
        .claim(task.id(), second, repo.head_sha())
        .expect("the second attempt claims its own worktree");

    assert_ne!(claimed_first.path(), claimed_second.path());
    assert_ne!(claimed_first.branch(), claimed_second.branch());
    assert!(
        repo.has_branch(claimed_first.branch()),
        "the stale attempt's branch is still there and untouched",
    );
    assert!(repo.has_branch(claimed_second.branch()));
    assert!(claimed_second.path().is_dir());
}

/// Regression, 2026-11-25 adversarial review of slice 0027: `release` ran its three git
/// steps unconditionally, so the first "already done" state returned early and the rest never
/// ran. A worker dying between `worktree add` and `worktree lock` left a checkout and a
/// branch that no later pass could remove, because reconciliation revisits `Running` rows and
/// that row is `Lost` by then.
#[test]
fn release_tolerates_a_half_made_claim_and_is_idempotent() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");
    let task = task("slice 0027", "agent:investigator", repo.head_sha());
    let claimed = worktrees
        .claim(task.id(), task.attempt(), repo.head_sha())
        .expect("claim");
    let path = claimed.path().to_string_lossy().into_owned();
    repo.git(&["worktree", "unlock", &path]);

    worktrees
        .release(task.id(), task.attempt())
        .expect("release tolerates an already-unlocked claim");
    assert!(!claimed.path().exists(), "the checkout was still removed");
    assert!(
        !repo.has_branch(claimed.branch()),
        "the branch was still deleted",
    );

    worktrees
        .release(task.id(), task.attempt())
        .expect("a second release has nothing left to do and says so by succeeding");

    let never_claimed = common::task("never claimed", "agent:investigator", repo.head_sha());
    worktrees
        .release(never_claimed.id(), never_claimed.attempt())
        .expect("releasing an attempt that never claimed anything is not an error");
}

/// Regression, same review: `is_locked` compared the path this module derives against the
/// resolved absolute paths git reports, so a root reached through a symlink answered `false`
/// about a worktree that was in fact locked. That is the failure direction that lets a second
/// claim proceed over a live one.
#[test]
fn is_locked_sees_through_a_symlinked_root() {
    let repo = GitRepo::with_one_commit();
    let real_root = TempDir::new().expect("tmp");
    let link_parent = TempDir::new().expect("tmp");
    let linked_root = link_parent.path().join("root-link");
    std::os::unix::fs::symlink(real_root.path(), &linked_root).expect("symlink");
    let worktrees = AttemptWorktrees::new(repo.path(), &linked_root).expect("worktree root");
    let task = task("slice 0027", "agent:investigator", repo.head_sha());

    worktrees
        .claim(task.id(), task.attempt(), repo.head_sha())
        .expect("claim");

    assert!(
        worktrees
            .is_locked(task.id(), task.attempt())
            .expect("listing"),
        "git reports resolved paths, so an unresolved comparison answers the wrong question",
    );
}

/// Defence in depth rather than a bug fix, and recorded as such: measured on 2026-11-25,
/// git already refuses `--help` in the revision position by printing its usage and failing,
/// and refuses `-B` alongside `--detach` outright. The guard plus the `--` separator removes
/// the question instead of leaving it to git's argument parser.
#[test]
fn a_revision_git_would_read_as_an_option_is_refused() {
    let repo = GitRepo::with_one_commit();
    let root = TempDir::new().expect("tmp");
    let worktrees = AttemptWorktrees::new(repo.path(), root.path()).expect("worktree root");
    let task = task("slice 0027", "agent:investigator", repo.head_sha());

    let outcome = worktrees.claim(task.id(), task.attempt(), "--help");
    assert!(
        outcome.is_err(),
        "a revision that git would read as an option is refused before git sees it",
    );
}
