//! Dispatches an agent task's child process inside its claimed worktree, bounded by the
//! task's recorded limits, and records the terminal state (slice 0029).
//!
//! This is the first code path in the repository that creates a `Running` row, which makes
//! it the first on which ADR-0024's startup-reconciliation mandate actually binds and the
//! first that can assert the half of standing invariant 12 slice 0027 had to leave
//! unenforced because nothing executed. The reconciliation is the command's job, not this
//! function's: a caller dispatching tasks is one that has already decided the row is
//! Queued.
//!
//! The order of the steps is ADR-0028's, applied to the forward path. The claim is cleared
//! idempotently before the terminal state is written, and the `Running` row is written
//! before the spawn, so a death between any two steps is recovered rather than silently
//! leaving a locked worktree or an orphan child.

use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use contributron_domain::task::{BreachedLimit, Capability, FailureReason, Task, TaskState};
use contributron_store::{EventStore, StoreError};

use crate::liveness::{LivenessError, ProcFs};
use crate::worktree::{AttemptWorktrees, WorktreeError};

/// How often the main thread wakes to check whether the child exited or breached a limit.
///
/// `TaskLimits` measures wall-clock in whole seconds and refuses zero (slice 0025), so the
/// smallest limit expressible is one second. Ten milliseconds is one percent of that: the
/// overshoot a wall-clock scenario can observe is bounded by this interval, which is what a
/// test can assert against as a margin rather than an equality.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Read-chunk size for the stdout reader. Pipes are drained into this before the capped
/// buffer is extended, so a single `read` does not have to equal a single copy into the
/// capture. Small enough to make the "one byte over the cap" case observable; large enough
/// to not thrash on the hot path.
const READ_CHUNK_BYTES: usize = 4096;

/// What a completed dispatch returns to the caller.
///
/// `stdout` is bounded by the task's `max_output_bytes`: the reader stops writing into the
/// buffer at that point and sets a flag, so a runaway child cannot cost the parent memory in
/// proportion to how badly it misbehaved.
#[derive(Debug)]
pub struct Dispatched {
    /// The terminal state the task row ended in.
    pub terminal_state: TaskState,
    /// The child's stdout, capped at the task's output limit.
    pub stdout: Vec<u8>,
}

/// What went wrong before the child ran, or in the plumbing around it.
///
/// A terminal `Failed` state is **not** an error here: it is the task's declared outcome and
/// travels back inside [`Dispatched`]. This type is for everything that stops the dispatch
/// from producing one.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    /// The task's capability set did not grant the one capability a worktree dispatch needs.
    #[error("the task does not grant {capability:?}, which this dispatch requires")]
    MissingCapability {
        /// The missing capability.
        capability: Capability,
    },
    /// The program path is not absolute, so the engine would have to consult `PATH` to
    /// resolve it, which standing invariant 12 forbids.
    #[error("the program `{}` is not an absolute path", program.display())]
    ProgramNotAbsolute {
        /// The program the caller passed.
        program: PathBuf,
    },
    /// A signal of this worker's own liveness could not be read.
    #[error(transparent)]
    Liveness(#[from] LivenessError),
    /// A git invocation failed while claiming or clearing the worktree.
    #[error(transparent)]
    Worktree(#[from] WorktreeError),
    /// Writing to the store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Spawning the child failed. The program may not exist, be executable, or permit
    /// spawning from the parent.
    #[error("spawning the child failed: {source}")]
    Spawn {
        /// The underlying io error.
        #[source]
        source: io::Error,
    },
    /// Reading the child's stdout failed in an unrecoverable way.
    #[error("reading the child's stdout failed: {source}")]
    ReadFailed {
        /// The underlying io error.
        #[source]
        source: io::Error,
    },
    /// The task's row was not in the store when `dispatch` looked for it. The caller
    /// must write it with [`EventStore::write_task`] first.
    #[error("no task row for id `{task_id}`; write it with `write_task` first")]
    NoSuchTask {
        /// The task id that was not found.
        task_id: String,
    },
    /// The stored row is not in a state this dispatch can proceed from. Either it is
    /// not `Queued`, or its attempt does not match the caller's handle. Reported from
    /// the 2026-11-26 adversarial review as the finding that a second caller for the
    /// same `(event_id, agent)` could destroy a live worker's worktree.
    #[error(
        "task `{task_id}` is not dispatchable: stored state `{stored_state}` attempt {stored_attempt}, caller attempt {caller_attempt}"
    )]
    NotDispatchable {
        /// The task id.
        task_id: String,
        /// The state the store holds.
        stored_state: &'static str,
        /// The attempt the store holds.
        stored_attempt: u32,
        /// The attempt the caller is dispatching.
        caller_attempt: u32,
    },
}

/// Short, loggable description of a run-time error, for the `SpawnFailed` message
/// column. The underlying `io::Error` and its string form carry the operating system's
/// own words (`No such file or directory`, `Permission denied`), which is what the
/// operator needs to tell a bad path from a non-executable one.
fn describe_run_error(error: &DispatchError) -> String {
    match error {
        DispatchError::Spawn { source } => format!("spawn failed: {source}"),
        DispatchError::ReadFailed { source } => {
            format!("reading child stdout failed: {source}")
        }
        other => format!("{other}"),
    }
}

/// Dispatches `task` under `program` with `args`, writing every transition through the
/// store.
///
/// The caller passes `task` in as a mutable task that is `Queued`. On a successful return,
/// `task` is in a terminal state (`Reported` or `Failed`), and `Dispatched::terminal_state`
/// is a clone of that state. A dispatch that returns [`DispatchError`] leaves `task`
/// unchanged, or in `Running` if the failure happened after the `Running` write and before
/// the terminal one, in which case the row is also `Running` and the next reconciliation
/// pass will reclaim it. Either shape is one reconciliation reads correctly.
///
/// # Errors
///
/// Returns [`DispatchError`] if any step before the child's terminal state can be recorded
/// fails. A `Failed` state is not an error here; it is a successful dispatch whose child
/// did not succeed.
pub fn dispatch(
    store: &EventStore,
    worktrees: &AttemptWorktrees,
    proc_fs: &ProcFs,
    task: &mut Task,
    program: &Path,
    args: &[OsString],
) -> Result<Dispatched, DispatchError> {
    if !task.capabilities().contains(Capability::ReadWorktree) {
        return Err(DispatchError::MissingCapability {
            capability: Capability::ReadWorktree,
        });
    }
    if !program.is_absolute() {
        return Err(DispatchError::ProgramNotAbsolute {
            program: program.to_path_buf(),
        });
    }

    // Found by the 2026-11-26 adversarial review of slice 0029: without this check, a
    // second caller for the same `(event_id, agent)` (which produces the same TaskId)
    // reaches `release` on a stale local `Queued` value and destroys the first caller's
    // live worktree. `write_task` is first-write-wins and returns `Duplicate`, so the
    // only safe thing to do before any destructive step is re-read what the store holds
    // and refuse unless it names the same lifecycle position the caller claims to be
    // dispatching from. The stored row being `Queued` at this attempt is exactly the
    // proof that no live worker names a `Running` row on this row.
    let stored = store
        .read_task(task.id())?
        .ok_or(DispatchError::NoSuchTask {
            task_id: task.id().as_str().to_owned(),
        })?;
    let stored_kind = stored.state().kind();
    if stored_kind != contributron_domain::task::TaskStateKind::Queued
        || stored.attempt() != task.attempt()
    {
        return Err(DispatchError::NotDispatchable {
            task_id: task.id().as_str().to_owned(),
            stored_state: stored_kind.as_str(),
            stored_attempt: stored.attempt().get(),
            caller_attempt: task.attempt().get(),
        });
    }

    // Any worktree left over from a previous dispatch of this very attempt is cleared
    // first. The row being `Queued` was just verified above, which is itself the proof
    // that no live worker owns the path: a live owner would be named in a `Running` row.
    // `release` is idempotent (ADR-0028), so the call costs nothing in the ordinary case.
    worktrees.release(task.id(), task.attempt())?;

    let liveness = proc_fs.current()?;
    let claim = worktrees.claim(
        task.id(),
        task.attempt(),
        task.repository_context().head_sha(),
    )?;

    // `Running` is written before the spawn (ADR-0028). A process death between them leaves
    // the row `Running` with this now-dead worker, which reconciliation reclaims on its
    // next pass; the reverse would leave an orphan child with a `Queued` row that nothing
    // connects to it, because only `Running` rows name a worker.
    if let Err(error) = store.transition_task(
        task,
        TaskState::Running {
            worker: liveness.clone(),
        },
    ) {
        // The row is still `Queued` because the transition was refused. Clear the claim
        // we made so a retry is not blocked by it, then surface the error. `release` is
        // idempotent, so the bookkeeping cost is zero. If it fails we still surface the
        // original transition error, because that is what the caller is being refused for;
        // a later reconciliation pass is what revisits the claim.
        drop(worktrees.release(task.id(), task.attempt()));
        return Err(error.into());
    }

    let run_outcome = match run_child(
        claim.path(),
        program,
        args,
        task.limits().wall_clock(),
        task.limits().max_output_bytes(),
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            // Found by the 2026-11-26 adversarial review of slice 0029: the original
            // code returned here, leaving the row `Running` with this live worker
            // named on it; reconciliation would classify the owner `Live` forever and
            // no later pass would ever reclaim it. The compensating transition writes
            // `Failed { SpawnFailed }` and releases the claim before the error returns,
            // in ADR-0028's cleanup-first order. Either compensation failing is fine:
            // the caller is being refused for the run_child error, and a later
            // reconciliation pass sweeps whatever is left.
            let message = describe_run_error(&error);
            let cleanup = worktrees.release(task.id(), task.attempt());
            let terminal = TaskState::Failed {
                reason: FailureReason::SpawnFailed { message },
            };
            match store.transition_task(task, terminal) {
                Ok(()) | Err(_) => {}
            }
            match cleanup {
                Ok(()) | Err(_) => {}
            }
            return Err(error);
        }
    };

    // Clear the claim before writing the terminal state (ADR-0028). A death between them
    // leaves the row `Running` with a dead owner, which the next pass reclaims and clears
    // again, idempotently; the reverse would leave a terminal row with a locked worktree
    // reconciliation never revisits, because it reads only `Running` rows. That is exactly
    // the defect the ledger `[bug]` closed by ADR-0028 describes, so writing the terminal
    // state first would reintroduce it on the success path.
    worktrees.release(task.id(), task.attempt())?;

    let terminal_state = run_outcome.terminal_state();
    store.transition_task(task, terminal_state.clone())?;

    Ok(Dispatched {
        terminal_state,
        stdout: run_outcome.stdout,
    })
}

/// How the child's run ended, without yet mapping to a [`TaskState`].
struct ChildOutcome {
    /// The precedence-resolved exit reason.
    reason: ChildReason,
    /// The captured stdout, capped.
    stdout: Vec<u8>,
}

/// How the child ended, with limit breaches first so a child this function killed is never
/// reported as `Signal`.
enum ChildReason {
    Clean,
    ExitCode(i32),
    Signal(i32),
    Breached(BreachedLimit),
}

impl ChildOutcome {
    fn terminal_state(&self) -> TaskState {
        match &self.reason {
            ChildReason::Clean => TaskState::Reported,
            ChildReason::ExitCode(code) => TaskState::Failed {
                reason: FailureReason::ExitCode { code: *code },
            },
            ChildReason::Signal(signal) => TaskState::Failed {
                reason: FailureReason::Signal { signal: *signal },
            },
            ChildReason::Breached(limit) => TaskState::Failed {
                reason: FailureReason::LimitBreached { limit: *limit },
            },
        }
    }
}

/// Runs the child under its limits and returns what the main thread observed.
///
/// The precedence is declared rather than incidental: a child that breached both limits is
/// classified as `OutputBytes`, and a child this function killed is never classified as
/// `Signal`. The flags are checked before the exit status so that the signal we sent
/// cannot leak into the task's recorded reason.
fn run_child(
    working_directory: &Path,
    program: &Path,
    args: &[OsString],
    wall_clock: Duration,
    max_output_bytes: u64,
) -> Result<ChildOutcome, DispatchError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(working_directory)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // stderr is discarded rather than piped. If it were piped and never drained, a
        // chatty child filling that pipe's buffer would block in `write`, and the only
        // thing that would ever end it is the wall-clock limit, which would mask the hang
        // as if the limit had worked. Discarding sends the bytes to /dev/null at kernel
        // level, which cannot block.
        .stderr(Stdio::null())
        // The child becomes its own process-group leader, so `kill_and_reap` can signal
        // the entire group. Without this, a child that forks a grandchild inheriting the
        // stdout pipe (`sh -c 'sleep 30'`, say) sees SIGKILL take only the direct child
        // while the grandchild keeps the pipe open; the reader thread then blocks on that
        // pipe long past the wall-clock deadline, because EOF arrives only when every
        // write end has been closed. Measured on 2026-11-26 against `sh -c 'sleep 30'`
        // with a one-second limit: without the group, the dispatch took 30.09s; with it,
        // under 50ms.
        .process_group(0);

    let mut child = command
        .spawn()
        .map_err(|source| DispatchError::Spawn { source })?;

    // Reading on a thread, not inline. An inline reader would wait on the pipe while
    // the main thread polls `try_wait`, and a child that filled its output pipe and
    // blocked in `write` would deadlock the dispatch, because the reader can only advance
    // after the child exits and the child can only exit after the reader advances. The
    // thread reads concurrently with the poll loop, and signals the cap so the main
    // thread kills the child promptly.
    let max_usize = usize::try_from(max_output_bytes).unwrap_or(usize::MAX);
    let stdout = child.stdout.take().ok_or_else(|| DispatchError::Spawn {
        source: io::Error::other("child stdout handle was not captured"),
    })?;
    let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_reached = Arc::new(AtomicBool::new(false));
    let reader_error: Arc<Mutex<Option<io::Error>>> = Arc::new(Mutex::new(None));
    let reader: JoinHandle<()> = {
        let buffer = Arc::clone(&buffer);
        let cap_reached = Arc::clone(&cap_reached);
        let reader_error = Arc::clone(&reader_error);
        thread::spawn(move || {
            drain_stdout(stdout, &buffer, max_usize, &cap_reached, &reader_error);
        })
    };

    let deadline = Instant::now().checked_add(wall_clock);
    let reason = poll_until_done(&mut child, &cap_reached, deadline);

    // Signal the process group AFTER the main thread decides it is done, regardless of
    // why. Found by the 2026-11-26 adversarial review of slice 0029: a child that exits 0
    // immediately after forking a backgrounded grandchild (`sh -c 'sleep 3600 &'`) leaves
    // the grandchild holding the stdout pipe, and `reader.join` then blocks for the
    // grandchild's lifetime instead of returning near the leader's exit. The wall-clock
    // limit would never apply. Signalling the whole group reaches the grandchildren and
    // lets EOF propagate to the reader. The direct child has already been reaped (natural
    // exit through `try_wait`, or `kill_and_reap` on the cap/deadline paths), so the
    // signal targets only the orphans that outlived it.
    kill_group(&child);
    // Detect a reader-thread panic rather than swallow it. The reader runs tight code
    // under locks and is not expected to panic, but allowing a panic to pass silently
    // would violate the fail-loud invariant: a truncated capture would still reach
    // `Dispatched`, and a success exit would report `Reported` over incomplete evidence.
    // Flagged by the 2026-11-26 adversarial review and kept as defence in depth, even
    // though the reviewer could not construct a trigger.
    let reader_panicked = reader.join().is_err();

    if let Some(error) = reader_error.lock().map_or(None, |mut guard| guard.take()) {
        return Err(DispatchError::ReadFailed { source: error });
    }
    if reader_panicked {
        return Err(DispatchError::ReadFailed {
            source: io::Error::other("the stdout reader thread panicked"),
        });
    }

    // The reader has joined, so we are the only remaining owner except possibly a poisoned
    // one. Unwrapping the Arc returns the buffer without cloning; the fallback paths
    // return an empty buffer rather than losing a Result through an expect or an unwrap,
    // which the workspace lints forbid outside startup.
    let stdout_bytes = match Arc::try_unwrap(buffer) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default(),
        Err(arc) => arc
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.clone()),
    };

    Ok(ChildOutcome {
        reason,
        stdout: stdout_bytes,
    })
}

/// Drains the child's stdout into `buffer`, stopping after `max` bytes are retained.
///
/// To decide "exactly at the cap" against "over the cap" the function reads one more byte
/// after the cap and sets `cap_reached`. The extra byte is counted but not stored, so the
/// returned buffer is still bounded by `max`.
fn drain_stdout(
    mut stdout: impl io::Read,
    buffer: &Mutex<Vec<u8>>,
    max: usize,
    cap_reached: &AtomicBool,
    reader_error: &Mutex<Option<io::Error>>,
) {
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    loop {
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let Ok(mut guard) = buffer.lock() else {
                    break;
                };
                let remaining = max.saturating_sub(guard.len());
                if n <= remaining {
                    guard.extend_from_slice(&chunk[..n]);
                } else {
                    guard.extend_from_slice(&chunk[..remaining]);
                    cap_reached.store(true, Ordering::SeqCst);
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                if let Ok(mut slot) = reader_error.lock() {
                    *slot = Some(error);
                }
                break;
            }
        }
    }
}

/// Polls the child until it exits, a limit is breached, or the deadline passes, and
/// resolves precedence.
fn poll_until_done(
    child: &mut Child,
    cap_reached: &AtomicBool,
    deadline: Option<Instant>,
) -> ChildReason {
    // Precedence is declared, not incidental: cap > natural exit > deadline. The cap
    // check is first, so a child that both breached the output limit and exited in the
    // same tick is `OutputBytes` rather than `Reported` (the output has been observed,
    // so the slice's "capture is bounded by the limit" guarantee is what we report).
    // The natural-exit check is second, so a child that exited cleanly just before the
    // deadline is `Reported` rather than `LimitBreached(WallClock)`: that race was found
    // by the 2026-11-26 review and was previously silent. The deadline check is last,
    // so a `LimitBreached(WallClock)` only fires on a child that was still alive.
    loop {
        if cap_reached.load(Ordering::SeqCst) {
            kill_and_reap(child);
            return ChildReason::Breached(BreachedLimit::OutputBytes);
        }
        match child.try_wait() {
            Ok(Some(status)) => return classify_exit(status),
            Ok(None) => {}
            Err(_) => {
                // The child's state is unreadable; the safest classification is a wall-
                // clock breach, because every other variant lies about the cause. In
                // practice this is unreachable on Linux: `try_wait` returns Err only on
                // a corrupted pid table, and we would have failed well before here.
                kill_and_reap(child);
                return ChildReason::Breached(BreachedLimit::WallClock);
            }
        }
        if deadline.is_some_and(|instant| Instant::now() >= instant) {
            kill_and_reap(child);
            return ChildReason::Breached(BreachedLimit::WallClock);
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// Kills `child`'s whole process group with SIGKILL and reaps the direct child.
///
/// Signalling the group reaches grandchildren that inherited the stdout pipe. `sh -c
/// 'sleep 30'` is the common case: sh forks sleep rather than exec-ing it, and killing
/// only the direct child leaves sleep running with the pipe open, which blocks the reader
/// thread until sleep finishes naturally. The child is the group leader (see
/// [`run_child`]'s `process_group(0)`), so the group id equals the child's pid.
///
/// Results are discarded through `drop` on purpose. A child that already exited makes the
/// signal return `ESRCH`, a reaping `wait` that fails names a pid-table state nothing here
/// can repair, and in either case the observable outcome the caller is about to return is
/// what drives the record. The limit-breach reason is set by the function that called
/// this one and does not depend on whether the kernel acknowledged the signal.
/// Signals the child's process group with SIGKILL without touching the direct child.
/// Used on the natural-exit path, where the direct child has already been reaped by
/// `try_wait`: the group id outlives its leader long enough to reach any backgrounded
/// grandchildren that inherited the stdout pipe.
fn kill_group(child: &Child) {
    if let Ok(raw) = i32::try_from(child.id()) {
        let group_raw = 0i32.checked_sub(raw).unwrap_or(raw);
        let group = nix::unistd::Pid::from_raw(group_raw);
        // Err means ESRCH (group already gone) or EPERM (not ours); either is fine.
        if nix::sys::signal::kill(group, nix::sys::signal::SIGKILL).is_err() {}
    }
}

fn kill_and_reap(child: &mut Child) {
    // `nix::unistd::Pid::from_raw` with a NEGATIVE pid names the process group whose id
    // is the positive magnitude. The child's pid is the group's leader id.
    if let Ok(raw) = i32::try_from(child.id()) {
        // `0.checked_sub(raw)` is a defended negation: the clippy `arithmetic_side_effects`
        // rule refuses a bare `-raw`, and i32::MIN would overflow a direct negation anyway.
        // A child pid is never i32::MIN on Linux (PIDs are positive and small), so the None
        // branch is unreachable in practice; we fall back to signalling the direct child by
        // its positive pid, which is still safer than panicking.
        let group_raw = 0i32.checked_sub(raw).unwrap_or(raw);
        let group = nix::unistd::Pid::from_raw(group_raw);
        // Err means ESRCH (already gone) or EPERM (not our group); both are fine as
        // the limit reason is decided by the caller.
        if nix::sys::signal::kill(group, nix::sys::signal::SIGKILL).is_err() {}
    }
    drop(child.wait());
}

/// Maps an exit status to the natural-exit reasons. A limit breach is decided by the caller
/// before this is reached.
fn classify_exit(status: std::process::ExitStatus) -> ChildReason {
    if status.success() {
        return ChildReason::Clean;
    }
    if let Some(code) = status.code() {
        return ChildReason::ExitCode(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return ChildReason::Signal(signal);
        }
    }
    // A status with neither a code nor a signal is undefined territory. Report as exit
    // code -1 rather than a forged signal, so the record names something true: that the
    // exit shape could not be classified.
    ChildReason::ExitCode(-1)
}
