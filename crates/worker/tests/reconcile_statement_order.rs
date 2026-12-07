//! Closes the `pending (LEDGER)` half of standing invariant 14: the statement order in
//! `reconcile` (clear the worktree, then write the state) is the boundary between a crash
//! that the next pass recovers from and a crash that strands the row.
//!
//! The 2026-11-25 adversarial review of slice 0027 proved reversing the two statements
//! fails no in-process test: with the real order a crash between them leaves the row
//! `Running` with a cleared worktree, which the next pass reclaims; with the reverse it
//! leaves a `Lost` row with a locked worktree that no pass revisits. Both end states satisfy
//! every observable a single-process test can read after the call returns, because in both
//! cases the row ends up `Lost` and the worktree ends up cleared once the call completes.
//! Discriminating them needs the process killed between the two statements.
//!
//! This test does that by respawning the test binary as a child subprocess with the
//! [`crate::reconcile::crash_point_after_release_before_transition`] hook enabled. The child
//! reaches the point, writes a marker, and aborts. The parent sees the abort, reads the
//! on-disk state, and asserts: row still `Running`, worktree cleared, and a second pass in
//! the parent moves the row to `Lost`. Reversing the two statements lands the hook after
//! `transition_task` has already committed `Lost`, so the parent's post-abort assertion on
//! the row state fails. See ADR-0028 for why the order is the decision.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{GitRepo, open_store, task};
use contributron_domain::task::{Attempt, Task, TaskState, TaskStateKind, WorkerLiveness};
use contributron_store::EventStore;
use contributron_worker::liveness::ProcFs;
use contributron_worker::reconcile::{ReconciledRepository, reconcile};
use contributron_worker::worktree::AttemptWorktrees;
use tempfile::TempDir;

/// Env var that tells the respawned binary it is the child subprocess and names the shared
/// paths. Set by the parent; absent in every other run of the test binary.
const CHILD_MODE_ENV: &str = "CONTRIBUTRON_TEST_STATEMENT_ORDER_CHILD";

/// Env var the production hook reads to decide whether to abort. Set by the parent for the
/// child subprocess only.
const CRASH_MARKER_ENV: &str = "CONTRIBUTRON_TEST_RECONCILE_CRASH_MARKER";

fn dead_worker() -> WorkerLiveness {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("true is available");
    let pid = child.id();
    child.wait().expect("reap");
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .expect("a boot id")
        .trim()
        .to_owned();
    WorkerLiveness::new(pid, 760_852, boot_id).expect("a well-formed record")
}

fn fixture_repository() -> ReconciledRepository {
    ReconciledRepository::new("octo-org", "project")
}

fn running(store: &EventStore, mut task: Task, worker: WorkerLiveness) -> Task {
    store.write_task(&task).expect("write");
    store
        .transition_task(&mut task, TaskState::Running { worker })
        .expect("queued to running is legal");
    task
}

/// Shared disk layout the parent sets up and the child reopens. Serialized through env
/// vars rather than a temp file so a missing path fails with the env error, not a parse one.
struct SharedLayout {
    repo_path: PathBuf,
    worktrees_root: PathBuf,
    db_path: PathBuf,
}

impl SharedLayout {
    fn to_env(&self) -> String {
        format!(
            "{}\n{}\n{}",
            self.repo_path.display(),
            self.worktrees_root.display(),
            self.db_path.display(),
        )
    }

    fn from_env(raw: &str) -> Self {
        let lines: Vec<&str> = raw.split('\n').collect();
        assert_eq!(lines.len(), 3, "three paths");
        Self {
            repo_path: PathBuf::from(lines[0]),
            worktrees_root: PathBuf::from(lines[1]),
            db_path: PathBuf::from(lines[2]),
        }
    }
}

/// Child subprocess body: reopen the shared store and worktrees, call `reconcile`. The
/// production hook aborts between the two statements, so this function never returns on the
/// recoverable path.
fn child_subprocess_main(shared: &SharedLayout) -> ! {
    let store = open_store(&shared.db_path);
    let worktrees = AttemptWorktrees::new(&shared.repo_path, &shared.worktrees_root)
        .expect("worktree root reopens");
    // `ProcFs::host` reads the real /proc. The dead worker's pid may or may not be present
    // by now, and its start_time is a fabricated constant; either way the classification
    // returns Lost(ProcessGone), which is what drives the reclaim branch the hook sits in.
    match reconcile(&store, &worktrees, &ProcFs::host(), &fixture_repository()) {
        Ok(_) | Err(_) => {}
    }
    // If reconcile returned without aborting, the hook env var was not honored. Exit with a
    // distinguished code so the parent's assertion reports a useful failure.
    std::process::exit(77);
}

/// Waits for the child to create the marker file, up to a timeout. Returns when the file
/// appears, or `false` if the deadline passes first.
fn wait_for_marker(marker_path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now().checked_add(timeout).expect("deadline fits");
    while Instant::now() < deadline {
        if marker_path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn reclaim_statement_order_is_the_boundary_between_recoverable_and_stranded() {
    // Child mode: the parent respawned this binary with the env var set. Do the child work
    // and abort via the production hook. This branch never returns.
    if let Ok(raw) = std::env::var(CHILD_MODE_ENV) {
        let shared = SharedLayout::from_env(&raw);
        child_subprocess_main(&shared);
    }

    let repo = GitRepo::with_one_commit();
    let worktrees_root = TempDir::new().expect("tmp");
    let database = TempDir::new().expect("tmp");
    let marker_dir = TempDir::new().expect("tmp");
    let marker_path = marker_dir.path().join("reached");
    let db_path = database.path().join("events.sqlite3");

    let abandoned_id = {
        let store = open_store(&db_path);
        let worktrees =
            AttemptWorktrees::new(repo.path(), worktrees_root.path()).expect("worktree root");
        let abandoned = running(
            &store,
            task("abandoned", "agent:investigator", repo.head_sha()),
            dead_worker(),
        );
        worktrees
            .claim(abandoned.id(), abandoned.attempt(), repo.head_sha())
            .expect("claim");
        assert!(
            worktrees
                .is_locked(abandoned.id(), abandoned.attempt())
                .expect("listing"),
            "the claim is locked before the child runs",
        );
        abandoned.id().clone()
    };

    let shared = SharedLayout {
        repo_path: repo.path().to_path_buf(),
        worktrees_root: worktrees_root.path().to_path_buf(),
        db_path: db_path.clone(),
    };
    let exe = std::env::current_exe().expect("current test binary");
    let mut command = Command::new(&exe);
    command
        .arg("--exact")
        .arg("--nocapture")
        .arg("reclaim_statement_order_is_the_boundary_between_recoverable_and_stranded")
        .env(CHILD_MODE_ENV, shared.to_env())
        .env(CRASH_MARKER_ENV, &marker_path);
    let mut child = command.spawn().expect("spawn the child subprocess");

    let marker_appeared = wait_for_marker(&marker_path, Duration::from_secs(30));
    let status = child.wait().expect("child exits");
    assert!(
        marker_appeared,
        "child never reached the hook; exit status {status:?}",
    );
    // The hook calls `std::process::abort`, which terminates the child with SIGABRT. On
    // Linux that is reported as `signal: 6` and the status is not `success`.
    assert!(
        !status.success(),
        "child should have aborted between the two statements; status {status:?}",
    );
    // Guard against the "returned 77" path from `child_subprocess_main`, which would mean
    // reconcile completed and the hook env var was ignored.
    assert_ne!(
        status.code(),
        Some(77),
        "the production hook did not fire; reconcile returned without aborting",
    );

    let store = open_store(&db_path);
    let worktrees =
        AttemptWorktrees::new(repo.path(), worktrees_root.path()).expect("worktree root reopens");

    let after_abort = store
        .read_task(&abandoned_id)
        .expect("read")
        .expect("the row is there");
    assert_eq!(
        after_abort.state().kind(),
        TaskStateKind::Running,
        "the state was not written before the crash point, so the row stayed Running. \
         Reversing the two statements in reconcile.rs lands the crash point after the \
         transition and this assertion fails with Lost.",
    );
    assert_eq!(
        after_abort.attempt(),
        Attempt::FIRST,
        "the attempt counter was not touched by the aborted pass",
    );
    assert!(
        !worktrees
            .is_locked(&abandoned_id, after_abort.attempt())
            .expect("listing"),
        "the worktree was cleared before the crash point, so it is no longer locked. \
         Reversing the two statements leaves the worktree locked and this assertion \
         fails.",
    );

    // The next pass in the parent recovers the Running + dead-owner state the child left
    // behind. That is the ADR-0028 invariant in one sentence: the crash is on the
    // recoverable side because the row is still Running when the pass dies.
    let pass = reconcile(&store, &worktrees, &ProcFs::host(), &fixture_repository())
        .expect("the second pass completes");
    assert_eq!(pass.reclaimed.len(), 1);
    assert_eq!(pass.reclaimed[0].task_id.as_str(), abandoned_id.as_str());
    assert_eq!(
        store
            .read_task(&abandoned_id)
            .expect("read")
            .expect("the row is there")
            .state()
            .kind(),
        TaskStateKind::Lost,
    );
}
