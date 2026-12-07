//! The startup pass ADR-0024 makes mandatory: classify every `Running` task, mark the ones
//! whose owner cannot exist as `Lost`, and clear the worktree bookkeeping they left behind.
//!
//! This is the only way a task becomes `Lost`. While a worker is alive it observes its own
//! children directly and records `Reported` or `Failed` from the actual exit status, so
//! `Lost` is never inferred about a child whose parent is present.

use contributron_domain::task::{
    Attempt, RepositoryContext, Task, TaskId, TaskState, TaskStateKind,
};
use contributron_store::{EventStore, StoreError};

use crate::liveness::{LivenessError, LostReason, ProcFs};
use crate::worktree::{AttemptWorktrees, WorktreeError};

/// The repository one reconciliation pass is responsible for.
///
/// A pass holds one [`AttemptWorktrees`], which is bound to one git repository, while the
/// store holds the tasks of every repository the operator watches. Without this the pass
/// marked another repository's task `Lost` and then tried to clear its worktree through the
/// wrong repository, which fails: the row ended up `Lost` with its real worktree still
/// locked and no later pass willing to look at it, because reconciliation revisits only
/// `Running` rows. Found by the 2026-11-25 adversarial review of slice 0027.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciledRepository {
    owner: String,
    repo: String,
}

impl ReconciledRepository {
    /// Names the repository the caller's worktrees belong to.
    #[must_use]
    pub fn new(owner: impl Into<String>, repo: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            repo: repo.into(),
        }
    }

    fn covers(&self, context: &RepositoryContext) -> bool {
        context.owner() == self.owner && context.repo() == self.repo
    }
}

/// A task the pass reclaimed.
#[derive(Debug, Clone)]
pub struct Reclaimed {
    /// The task that was marked `Lost`.
    pub task_id: TaskId,
    /// The attempt that was in flight. The attempt is unchanged by the reclaim: ADR-0023
    /// charges the `Lost` to `Queued` edge with incrementing it, and that edge is a
    /// re-dispatch decision this pass does not make.
    pub attempt: Attempt,
    /// Why the recorded worker could not exist.
    pub reason: LostReason,
}

/// A worktree that could not be cleared after its task was reclaimed.
#[derive(Debug)]
pub struct CleanupFailure {
    /// The task whose worktree is still on disk.
    pub task_id: TaskId,
    /// The attempt whose worktree is still on disk.
    pub attempt: Attempt,
    /// What git refused.
    pub error: WorktreeError,
}

/// A task whose owner could not be decided either way.
#[derive(Debug)]
pub struct Unclassified {
    /// The task that was left alone.
    pub task_id: TaskId,
    /// Why no verdict was reachable.
    pub error: LivenessError,
}

/// What one reconciliation pass did.
///
/// Every outcome is a field rather than an early return, because a pass over many tasks must
/// not lose the record of the ones it already finished. An unreadable stat record for the
/// tenth task used to abort the whole call through `?`, discarding the nine completed
/// reclaims and their cleanup failures and skipping the prune. Found by the 2026-11-25
/// adversarial review of slice 0027.
///
/// A non-empty `cleanup_failures` is reported to the operator rather than retried silently:
/// the task state is already correct by then, and a worktree that could not be removed may
/// be the only remaining evidence of what a lost agent was doing.
#[derive(Debug)]
#[must_use]
pub struct Reconciliation {
    /// Tasks marked `Lost`, in the order they were found.
    pub reclaimed: Vec<Reclaimed>,
    /// Tasks left `Running` because a live worker instance owns them.
    pub left_running: Vec<TaskId>,
    /// Tasks left `Running` because they belong to another repository than this pass.
    pub other_repositories: Vec<TaskId>,
    /// Tasks left `Running` because a liveness signal could not be read. No verdict is
    /// guessed in either direction: reporting live strands the task and reporting lost
    /// reclaims a worktree from a running agent.
    pub unclassified: Vec<Unclassified>,
    /// Worktrees that outlived the reclaim of their task.
    pub cleanup_failures: Vec<CleanupFailure>,
    /// The per-pass prune, if it failed. Bookkeeping over the whole repository, so it is one
    /// outcome rather than one per attempt.
    pub prune_failure: Option<WorktreeError>,
}

impl Reconciliation {
    /// Whether the pass reached a verdict on every task it owns and left no bookkeeping
    /// behind. Tasks belonging to another repository do not count against it: they are
    /// another pass's business, not this one's unfinished work.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.cleanup_failures.is_empty()
            && self.prune_failure.is_none()
            && self.unclassified.is_empty()
    }
}

/// Classifies every `Running` task in `store` and reclaims the ones whose worker is gone.
///
/// The `Running` rows are selected by reading the tasks and filtering in Rust rather than by
/// a `WHERE state = 'running'` feeding one bulk update. That is deliberate and ADR-0026
/// requires it: a bulk update cannot name a per-row expected attempt, and it cannot write
/// the matching `task_transitions` row in the same transaction, which is exactly the shape
/// that let a stale caller overwrite a newer attempt before that ADR existed.
///
/// # Errors
///
/// Returns [`ReconcileError`] if the store cannot be read or a guarded transition is refused.
/// A liveness signal that cannot be read is *not* an error: that task is reported in
/// `unclassified` and left `Running`, so one unreadable record does not abandon the rest of
/// the pass. A refused transition is an error rather than a skip:
/// only a row whose owner cannot exist is updated here, a dead owner cannot have written to
/// it, and standing invariant 13 says nothing else writes `tasks.state`. So a stale guard
/// means one of those three statements is false, which is not a condition to continue past.
pub fn reconcile(
    store: &EventStore,
    worktrees: &AttemptWorktrees,
    proc_fs: &ProcFs,
    repository: &ReconciledRepository,
) -> Result<Reconciliation, ReconcileError> {
    let mut reclaimed = Vec::new();
    let mut left_running = Vec::new();
    let mut other_repositories = Vec::new();
    let mut unclassified = Vec::new();
    let mut cleanup_failures = Vec::new();

    for mut task in running_tasks(store)? {
        if !repository.covers(task.repository_context()) {
            other_repositories.push(task.id().clone());
            continue;
        }
        let Some(worker) = task.state().worker() else {
            // Unreachable through `running_tasks`, which filters on the state kind, and the
            // liveness record lives inside the `Running` variant. Reported rather than
            // assumed away, because the alternative is an unwrap on another crate's enum.
            return Err(ReconcileError::RunningWithoutWorker {
                task_id: task.id().clone(),
            });
        };
        let verdict = match proc_fs.classify(worker) {
            Ok(verdict) => verdict,
            Err(error) => {
                unclassified.push(Unclassified {
                    task_id: task.id().clone(),
                    error,
                });
                continue;
            }
        };
        match verdict {
            crate::liveness::Ownership::Live => left_running.push(task.id().clone()),
            crate::liveness::Ownership::Lost(reason) => {
                let task_id = task.id().clone();
                let attempt = task.attempt();
                // The worktree is cleared *before* the state change, which is the opposite of
                // the obvious order and is the point. A crash between the two then leaves the
                // row `Running` with a dead owner, which the next pass reclaims from the
                // start; the reverse order left the row `Lost` with a locked worktree that no
                // later pass would revisit, because only `Running` rows are read here.
                // `release` is idempotent, so repeating it after a crash costs nothing.
                let cleanup = worktrees.release(&task_id, attempt);
                // Test-only crash point: the statement-order harness in
                // `crates/worker/tests/reconcile_statement_order.rs` sets this env var and a
                // marker path, then watches the process signal ready and abort between the
                // two statements. The test asserts the row is still `Running` and the
                // worktree cleared, which holds for this order and fails if someone reverses
                // the two statements, because the abort then lands after `transition_task`
                // has already written `Lost`. In production the env var is unset and this is
                // one cold lookup per reclaim.
                crash_point_after_release_before_transition();
                store.transition_task(&mut task, TaskState::Lost)?;
                if let Err(error) = cleanup {
                    cleanup_failures.push(CleanupFailure {
                        task_id: task_id.clone(),
                        attempt,
                        error,
                    });
                }
                reclaimed.push(Reclaimed {
                    task_id,
                    attempt,
                    reason,
                });
            }
        }
    }

    // Once per pass, after the removals: pruning clears the administrative records of
    // worktrees whose directories are already gone, which is a property of the repository
    // rather than of any one attempt. A failure here is recorded rather than returned, so it
    // cannot discard the record of the reclaims that already happened.
    let prune_failure = if reclaimed.is_empty() {
        None
    } else {
        worktrees.prune().err()
    };

    Ok(Reconciliation {
        reclaimed,
        left_running,
        other_repositories,
        unclassified,
        cleanup_failures,
        prune_failure,
    })
}

/// Test hook that aborts the process between the two statements of the reclaim path, so the
/// statement-order harness can reach the exact state ADR-0028 declares load-bearing. The env
/// var carries the path of a marker file the harness waits on: the file is written first so
/// the parent knows the child reached this point before the abort, which keeps the test from
/// racing the child's start. In production the env var is unset and the function returns at
/// the first check.
///
/// This is the only test hook in this crate's production code, by design: ADR-0028's
/// statement-order clause cannot be proven by a test that calls `reconcile` normally, because
/// a reversed order leaves the right state by any observable in-process signal. Only a crash
/// between the two statements discriminates the two orders, and a real crash needs a point
/// the surrounding test can place.
fn crash_point_after_release_before_transition() {
    let Some(marker) = std::env::var_os("CONTRIBUTRON_TEST_RECONCILE_CRASH_MARKER") else {
        return;
    };
    // Best-effort: the parent uses the file's presence as the signal. If the write fails the
    // parent will time out and the test reports that rather than hanging indefinitely.
    match std::fs::write(&marker, b"after-release") {
        Ok(()) | Err(_) => {}
    }
    std::process::abort();
}

fn running_tasks(store: &EventStore) -> Result<Vec<Task>, ReconcileError> {
    let mut running: Vec<Task> = store
        .list_tasks()?
        .into_iter()
        .filter(|task| task.state().kind() == TaskStateKind::Running)
        .collect();
    // Ordered by id so a report of a multi-task pass reads the same way twice. `list_tasks`
    // makes no ordering promise and the pass must not depend on one.
    running.sort_by(|left, right| left.id().as_str().cmp(right.id().as_str()));
    Ok(running)
}

/// A reconciliation pass that could not complete.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    /// The task rows could not be read or written.
    #[error("the task store refused the pass: {0}")]
    Store(#[from] StoreError),
    /// A liveness signal could not be read, so no verdict was reachable. Neither default is
    /// acceptable: reporting live strands the task and reporting lost reclaims a worktree
    /// from a running agent.
    #[error("a worker liveness signal could not be read: {0}")]
    Liveness(#[from] LivenessError),
    /// A worktree operation outside the per-attempt cleanup failed.
    #[error("a worktree operation failed: {0}")]
    Worktree(#[from] WorktreeError),
    /// A `Running` row carried no worker, which the type system is supposed to prevent.
    #[error("task {task_id} is running without a worker record", task_id = task_id.as_str())]
    RunningWithoutWorker {
        /// The row that could not be classified.
        task_id: TaskId,
    },
}
