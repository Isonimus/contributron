//! Creates, locks and removes the per-attempt Git worktree an agent task runs in.
//!
//! ADR-0024 fixed the layout from measurement: one worktree per *attempt*, created detached
//! at the task's recorded `head_sha`, with the branch made from it afterwards, and locked
//! for as long as the attempt is in flight. The attempt number appears in both the path and
//! the branch name because the probe showed a branch outliving its worktree and then
//! refusing re-creation, so a retry following a cleanup that never ran would otherwise
//! collide with its own previous attempt.
//!
//! The lock is a durable claim and not a liveness signal: it survives SIGKILL of the
//! holding process, and `git worktree remove --force` refuses it. Deciding whether the
//! claim's owner still exists is [`crate::liveness`]'s job.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use contributron_domain::task::{Attempt, TaskId};

/// Characters of the task id used in a path and a branch name.
///
/// The full 64-character id is recorded in the lock reason and in the task row, so this
/// prefix is a path-length convenience and no identity is ever read back out of a path. A
/// fixed length is used rather than git's own abbreviation, which starts at 7 and grows with
/// repository size: a path that changes length as the repository fills is not a path a later
/// pass can reconstruct.
const TASK_ID_PATH_CHARS: usize = 12;

/// The prefix every branch this module creates shares, so an operator can enumerate the
/// leftovers of a cleanup that failed with one `git branch --list`.
pub const BRANCH_PREFIX: &str = "contributron/task";

/// The branch an attempt's work sits on.
///
/// # Errors
///
/// Returns [`WorktreeError::TaskIdTooShort`] if the id is shorter than the path prefix. A
/// [`TaskId`] is always 64 hex characters, so this is unreachable through the domain
/// constructor and is reported rather than sliced, because a panicking slice here would
/// depend on a constructor invariant enforced in another crate.
pub fn branch_name(task: &TaskId, attempt: Attempt) -> Result<String, WorktreeError> {
    let short = short_id(task)?;
    Ok(format!("{BRANCH_PREFIX}/{short}/{attempt}"))
}

fn short_id(task: &TaskId) -> Result<&str, WorktreeError> {
    task.as_str()
        .get(..TASK_ID_PATH_CHARS)
        .ok_or_else(|| WorktreeError::TaskIdTooShort {
            task_id: task.as_str().to_owned(),
        })
}

/// The reason recorded on the worktree lock.
///
/// It names the full task id and the attempt, so an operator who finds a locked worktree
/// after a worker vanished can identify the task from the lock alone, without reading the
/// database.
fn lock_reason(task: &TaskId, attempt: Attempt) -> String {
    format!(
        "contributron task {task} attempt {attempt}",
        task = task.as_str()
    )
}

/// The worktrees of one repository, rooted at one operator-supplied directory.
#[derive(Debug, Clone)]
pub struct AttemptWorktrees {
    repository: PathBuf,
    root: PathBuf,
}

/// A worktree an attempt holds a claim on.
#[derive(Debug, Clone)]
pub struct ClaimedWorktree {
    path: PathBuf,
    branch: String,
}

impl ClaimedWorktree {
    /// Where the attempt's checkout lives. This is the only directory an agent task is
    /// given, and standing invariant 12 is that nothing executes outside it.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The branch the checkout is on.
    #[must_use]
    pub fn branch(&self) -> &str {
        &self.branch
    }
}

impl AttemptWorktrees {
    /// Worktrees of `repository`, materialized under `root`.
    ///
    /// Both are supplied by the caller rather than derived: nothing in this repository
    /// hardcodes an absolute path, and the root is an operator-visible location in a
    /// deployment and a temporary directory in a test.
    ///
    /// Both are resolved to absolute, symlink-free paths here, once, and the root is created
    /// if it does not exist. That is not tidiness. `git worktree list --porcelain` reports
    /// resolved absolute paths, so a comparison against an unresolved one answers the wrong
    /// question silently: a relative root resolves against this process's working directory
    /// while `git -C <repository>` resolves the same string against the repository, and a
    /// root under a symlinked directory compares unequal to the path git reports for the very
    /// worktree it just made. Both cases made [`Self::is_locked`] answer `false` about a
    /// locked worktree, which is the failure direction that lets a second claim proceed.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if the root cannot be created, or if either path cannot be
    /// resolved because it does not exist.
    pub fn new(
        repository: impl Into<PathBuf>,
        root: impl Into<PathBuf>,
    ) -> Result<Self, WorktreeError> {
        let root = root.into();
        std::fs::create_dir_all(&root).map_err(|source| WorktreeError::DirectoryFailed {
            path: root.clone(),
            source,
        })?;
        Ok(Self {
            repository: resolve(repository.into())?,
            root: resolve(root)?,
        })
    }

    /// The canonical root all per-attempt worktrees live under.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where an attempt's worktree lives.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError::TaskIdTooShort`] for an id shorter than the path prefix.
    pub fn path_for(&self, task: &TaskId, attempt: Attempt) -> Result<PathBuf, WorktreeError> {
        let short = short_id(task)?;
        Ok(self.root.join(short).join(attempt.get().to_string()))
    }

    /// Creates the attempt's worktree at `head_sha`, puts it on its own branch and locks it.
    ///
    /// The three steps are ADR-0024's order. The checkout is detached first so that the
    /// commit is what the worktree is built from, and the branch is created inside the new
    /// worktree afterwards, which is what makes the branch name carry the attempt rather
    /// than the task.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if any git invocation fails. A partially created worktree is
    /// left on disk rather than cleaned up: the failure is reported with git's own stderr,
    /// and a half-made claim is evidence, not litter. The caller reclaims it through
    /// [`Self::release`].
    pub fn claim(
        &self,
        task: &TaskId,
        attempt: Attempt,
        head_sha: &str,
    ) -> Result<ClaimedWorktree, WorktreeError> {
        refuse_option_shaped(head_sha)?;
        let path = self.path_for(task, attempt)?;
        let branch = branch_name(task, attempt)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| WorktreeError::DirectoryFailed {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        // `--` separates the options from the path and the revision. Measured on
        // 2026-11-25: without it a revision such as `--help` makes git print its usage and
        // fail, so this is defence in depth rather than a bug fix, and `-B` with `--detach`
        // is refused by git outright. It costs one argument and removes the question.
        self.git(&[
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--detach"),
            OsStr::new("--"),
            path.as_os_str(),
            OsStr::new(head_sha),
        ])?;
        run(
            &path,
            &[
                OsStr::new("switch"),
                OsStr::new("--create"),
                OsStr::new(&branch),
            ],
        )?;
        self.git(&[
            OsStr::new("worktree"),
            OsStr::new("lock"),
            OsStr::new("--reason"),
            OsStr::new(&lock_reason(task, attempt)),
            path.as_os_str(),
        ])?;
        Ok(ClaimedWorktree { path, branch })
    }

    /// Unlocks and removes an attempt's worktree and deletes its branch, skipping whichever
    /// of the three is already done.
    ///
    /// The order is unlock, remove, delete branch, because the probe behind ADR-0024 showed
    /// `remove --force` refusing a locked worktree: unlocking is the deliberate act that
    /// clearing a claim is supposed to require.
    ///
    /// Each step is guarded by what git currently reports, because this is the path that
    /// reclaims a *half-made* claim and git errors on every "already done" case: `unlock`
    /// fails on an unlocked worktree, `remove` on one it does not list, and
    /// `branch --delete` on a branch that is not there. A straight-line release therefore
    /// returned early at the first such step and never ran the rest, so a worker that died
    /// between `worktree add` and `worktree lock` left a checkout and a branch that no later
    /// pass removed: reconciliation only revisits `Running` rows, and that row is `Lost` by
    /// then. Found by the 2026-11-25 adversarial review of slice 0027.
    ///
    /// The consequence worth knowing is that this is idempotent: calling it twice, or on an
    /// attempt that never claimed anything, succeeds without doing anything.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] naming the step that failed. Nothing here is swallowed: a
    /// worktree that could not be removed may be the only remaining record of what a lost
    /// agent was doing, so the caller is told rather than left with a silent leftover.
    pub fn release(&self, task: &TaskId, attempt: Attempt) -> Result<(), WorktreeError> {
        let path = self.path_for(task, attempt)?;
        let branch = branch_name(task, attempt)?;
        let listed = self.entries()?.into_iter().find(|entry| entry.path == path);
        if listed.as_ref().is_some_and(|entry| entry.locked) {
            self.git(&[
                OsStr::new("worktree"),
                OsStr::new("unlock"),
                path.as_os_str(),
            ])?;
        }
        if listed.is_some() {
            self.git(&[
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                path.as_os_str(),
            ])?;
        }
        if self.branch_exists(&branch)? {
            self.git(&[
                OsStr::new("branch"),
                OsStr::new("--delete"),
                OsStr::new("--force"),
                OsStr::new(&branch),
            ])?;
        }
        Ok(())
    }

    /// Whether a branch exists in the repository.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] only if git could not be run at all. A non-zero exit is the
    /// answer "no such branch" here rather than a failure, which is why this does not go
    /// through the checked runner.
    pub fn branch_exists(&self, branch: &str) -> Result<bool, WorktreeError> {
        let reference = format!("refs/heads/{branch}");
        succeeded(
            &self.repository,
            &[
                OsStr::new("rev-parse"),
                OsStr::new("--verify"),
                OsStr::new("--quiet"),
                OsStr::new(&reference),
            ],
        )
    }

    /// Clears the administrative records of worktrees whose directories are gone.
    ///
    /// Run once per reconciliation pass rather than per attempt: it is bookkeeping over the
    /// whole repository, and ADR-0024 measured that deleting a checkout without git leaves
    /// the listing behind until this runs.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if git fails.
    pub fn prune(&self) -> Result<(), WorktreeError> {
        self.git(&[OsStr::new("worktree"), OsStr::new("prune")])
    }

    /// Whether git reports this attempt's worktree as locked.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if git fails or its porcelain output is not UTF-8.
    pub fn is_locked(&self, task: &TaskId, attempt: Attempt) -> Result<bool, WorktreeError> {
        let path = self.path_for(task, attempt)?;
        Ok(self
            .entries()?
            .iter()
            .any(|entry| entry.locked && entry.path == path))
    }

    /// Every worktree of this repository, with the lock state git reports for it.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if git fails or its porcelain output is not UTF-8.
    pub fn entries(&self) -> Result<Vec<WorktreeEntry>, WorktreeError> {
        let listing = self.git_stdout(&[
            OsStr::new("worktree"),
            OsStr::new("list"),
            OsStr::new("--porcelain"),
        ])?;
        Ok(parse_entries(&listing))
    }

    fn git(&self, args: &[&OsStr]) -> Result<(), WorktreeError> {
        run(&self.repository, args).map(|_| ())
    }

    fn git_stdout(&self, args: &[&OsStr]) -> Result<String, WorktreeError> {
        run(&self.repository, args)
    }
}

/// Runs git in `directory`, returning its stdout and turning a non-zero exit into an error
/// carrying git's own stderr. Nothing here inspects the message: git's wording is the
/// explanation, and re-interpreting it would be this module guessing at git's reasons.
fn run(directory: &Path, args: &[&OsStr]) -> Result<String, WorktreeError> {
    let described = describe(args);
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|source| WorktreeError::GitUnavailable {
            command: described.clone(),
            source,
        })?;
    if !output.status.success() {
        return Err(WorktreeError::GitFailed {
            command: described,
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    String::from_utf8(output.stdout)
        .map_err(|_| WorktreeError::GitOutputNotUtf8 { command: described })
}

fn describe(args: &[&OsStr]) -> String {
    let rendered: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    format!("git {}", rendered.join(" "))
}

/// One worktree as `git worktree list --porcelain` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    /// The resolved absolute path git reports.
    pub path: PathBuf,
    /// Whether git reports it as locked.
    pub locked: bool,
}

/// Reads `git worktree list --porcelain`.
///
/// The format is one blank-line-separated record per worktree, opening with a
/// `worktree <path>` line, and a locked worktree carries a `locked` line which may or may
/// not be followed by the reason. Only the presence of that line is read here, because the
/// reason is for an operator rather than for control flow.
fn parse_entries(listing: &str) -> Vec<WorktreeEntry> {
    let mut entries: Vec<WorktreeEntry> = Vec::new();
    for line in listing.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            entries.push(WorktreeEntry {
                path: PathBuf::from(path),
                locked: false,
            });
        } else if (line == "locked" || line.starts_with("locked "))
            && let Some(current) = entries.last_mut()
        {
            current.locked = true;
        }
    }
    entries
}

/// Resolves a path to an absolute, symlink-free one. See [`AttemptWorktrees::new`] for why
/// every path this module compares has to come through here.
fn resolve(path: PathBuf) -> Result<PathBuf, WorktreeError> {
    std::fs::canonicalize(&path).map_err(|source| WorktreeError::Unresolvable { path, source })
}

/// Refuses a revision git would read as an option.
fn refuse_option_shaped(revision: &str) -> Result<(), WorktreeError> {
    if revision.starts_with('-') {
        return Err(WorktreeError::OptionShapedRevision {
            revision: revision.to_owned(),
        });
    }
    Ok(())
}

/// Runs git and reports only whether it succeeded, for the questions where a non-zero exit
/// is an answer rather than a failure.
fn succeeded(directory: &Path, args: &[&OsStr]) -> Result<bool, WorktreeError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|source| WorktreeError::GitUnavailable {
            command: describe(args),
            source,
        })?;
    Ok(output.status.success())
}

/// A worktree operation that did not complete.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    /// The task id was shorter than the path prefix it is sliced to.
    #[error("task id {task_id} is too short to derive a worktree path from")]
    TaskIdTooShort {
        /// The id that could not be shortened.
        task_id: String,
    },
    /// A path could not be resolved to an absolute, symlink-free one.
    #[error("cannot resolve {path}: {source}", path = path.display())]
    Unresolvable {
        /// The path that could not be resolved.
        path: PathBuf,
        /// The underlying IO failure.
        source: std::io::Error,
    },
    /// A revision git would read as an option.
    #[error("{revision} would be read as an option rather than a revision")]
    OptionShapedRevision {
        /// The revision that was refused.
        revision: String,
    },
    /// The directory holding an attempt's worktrees could not be created.
    #[error("cannot create {path}: {source}", path = path.display())]
    DirectoryFailed {
        /// The directory that could not be created.
        path: PathBuf,
        /// The underlying IO failure.
        source: std::io::Error,
    },
    /// The git binary could not be run at all.
    #[error("cannot run `{command}`: {source}")]
    GitUnavailable {
        /// The invocation that could not be started.
        command: String,
        /// The underlying IO failure.
        source: std::io::Error,
    },
    /// Git ran and refused.
    #[error("`{command}` failed{status}: {stderr}", status = match status {
        Some(code) => format!(" with status {code}"),
        None => String::from(" without an exit status"),
    })]
    GitFailed {
        /// The invocation that failed.
        command: String,
        /// Git's exit status, absent if it was killed by a signal.
        status: Option<i32>,
        /// What git said on stderr, which is the only explanation worth reporting.
        stderr: String,
    },
    /// Git's output was not UTF-8, so it cannot be parsed.
    #[error("`{command}` produced output that is not UTF-8")]
    GitOutputNotUtf8 {
        /// The invocation whose output could not be read.
        command: String,
    },
}
