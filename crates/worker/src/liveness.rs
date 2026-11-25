//! Reads the three signals ADR-0024 fixed as a worker's identity, and decides from them
//! whether the worker that owns a `Running` task can still exist.
//!
//! The question this module answers is not "is some process alive at this pid" but "is the
//! worker instance that claimed this attempt the one I am looking at". A pid alone cannot
//! answer it: `pid_max` on the host ADR-0024 measured is 4194304 and pids are reused, so a
//! pid-only comparison reports a stranger's process as the owner, which leaves work nobody
//! is doing looking like work in progress.

// ADR-0024: `/proc` is not portable, and the recorded decision is that this build fails
// here rather than degrading to a pid-only comparison. The fallback shape for a port is a
// heartbeat column, which trades a decidable answer for a timeout guess; a port supersedes
// ADR-0024 instead of patching around this guard. Do not relax it into a cfg fallback.
#[cfg(not(target_os = "linux"))]
compile_error!(
    "contributron-worker reads worker liveness from /proc and is Linux-only (ADR-0024). A \
     port replaces the three-signal record with a heartbeat and supersedes that ADR; it \
     does not add a silent fallback here."
);

use std::fs;
use std::path::{Path, PathBuf};

use contributron_domain::task::{InvalidWorkerLiveness, WorkerLiveness};

/// The file naming the boot that a `/proc` start-time is measured against.
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// The root the process table is read from.
const PROC_ROOT: &str = "/proc";

/// The one-based index of the start-time field in `/proc/<pid>/stat`, counting from the
/// first field of the record. Fields 1 and 2 are the pid and the parenthesised executable
/// name; the reader skips both by splitting on the final `)`, so the offset applied to the
/// remainder is this index minus the two fields already consumed.
const STAT_START_TIME_FIELD: usize = 22;

/// Fields of `/proc/<pid>/stat` consumed before the remainder is split on whitespace.
const STAT_FIELDS_BEFORE_REMAINDER: usize = 2;

/// Why a worker cannot be the one that claimed an attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LostReason {
    /// The record was written against a different boot, so its owner cannot exist.
    DifferentBoot {
        /// The boot id the record carries.
        recorded: String,
        /// The boot id the host reports now.
        current: String,
    },
    /// No process holds the recorded pid.
    ProcessGone {
        /// The pid the record carries.
        pid: u32,
    },
    /// A process holds the recorded pid, but it started at a different time, so the pid was
    /// reused and this is a different process.
    PidReused {
        /// The pid the record carries.
        pid: u32,
        /// The start time the record carries.
        recorded_ticks: u64,
        /// The start time the process at that pid actually reports.
        actual_ticks: u64,
    },
}

impl std::fmt::Display for LostReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DifferentBoot { recorded, current } => write!(
                f,
                "the record names boot {recorded} and this host booted as {current}, so its \
                 worker cannot exist"
            ),
            Self::ProcessGone { pid } => {
                write!(f, "no process holds pid {pid}")
            }
            Self::PidReused {
                pid,
                recorded_ticks,
                actual_ticks,
            } => write!(
                f,
                "pid {pid} is alive but started at {actual_ticks} ticks, not the recorded \
                 {recorded_ticks}, so the pid was reused"
            ),
        }
    }
}

/// The verdict on a recorded worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ownership {
    /// The recorded worker instance is running. Its task belongs to it and is left alone.
    Live,
    /// The recorded worker instance cannot exist. Its task is reclaimable.
    Lost(LostReason),
}

impl Ownership {
    /// Whether the recorded worker instance is still running.
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Live)
    }
}

/// A `/proc` tree, named so a test can point the reader at a fixture instead of the host.
#[derive(Debug, Clone)]
pub struct ProcFs {
    root: PathBuf,
    boot_id_path: PathBuf,
}

impl Default for ProcFs {
    fn default() -> Self {
        Self::host()
    }
}

impl ProcFs {
    /// The real process table of the running host.
    #[must_use]
    pub fn host() -> Self {
        Self {
            root: PathBuf::from(PROC_ROOT),
            boot_id_path: PathBuf::from(BOOT_ID_PATH),
        }
    }

    /// A process table rooted elsewhere, for a test that needs to control what it reports.
    #[must_use]
    pub fn rooted_at(root: impl Into<PathBuf>, boot_id_path: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            boot_id_path: boot_id_path.into(),
        }
    }

    /// The boot this host is running.
    ///
    /// # Errors
    ///
    /// Returns [`LivenessError`] if the boot id file cannot be read or is blank. A blank one
    /// is an error rather than an empty string, because every comparison downstream treats
    /// equality as "same boot" and two blanks would compare equal.
    pub fn boot_id(&self) -> Result<String, LivenessError> {
        let raw =
            fs::read_to_string(&self.boot_id_path).map_err(|source| LivenessError::ReadFailed {
                path: self.boot_id_path.clone(),
                source,
            })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(LivenessError::BlankBootId {
                path: self.boot_id_path.clone(),
            });
        }
        Ok(trimmed.to_owned())
    }

    /// The start time of the process at `pid`, in clock ticks since boot, or `None` if no
    /// process holds that pid.
    ///
    /// Presence is decided by the directory existing rather than by `kill(pid, 0)`: the
    /// signal probe needs the target to be signalable by this user, so it reports another
    /// user's live process as gone, and a worktree claimed by another user's worker is not
    /// one whose owner has vanished.
    ///
    /// # Errors
    ///
    /// Returns [`LivenessError`] if the process exists but its stat record cannot be read or
    /// parsed. A record that exists and does not parse is a broken assumption about the
    /// format, not an absent process, so it is never reported as `None`.
    pub fn start_time_ticks(&self, pid: u32) -> Result<Option<u64>, LivenessError> {
        let path = self.root.join(pid.to_string()).join("stat");
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            // A process that exits between the directory check and the read is gone, which
            // is the same answer as never having existed.
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(LivenessError::ReadFailed { path, source }),
        };
        parse_start_time_ticks(&raw, &path).map(Some)
    }

    /// The liveness record of the calling process.
    ///
    /// # Errors
    ///
    /// Returns [`LivenessError`] if the boot id or this process's own stat record cannot be
    /// read, or if the pid cannot name a worker.
    pub fn current(&self) -> Result<WorkerLiveness, LivenessError> {
        let boot_id = self.boot_id()?;
        let pid = std::process::id();
        let ticks = self
            .start_time_ticks(pid)?
            .ok_or(LivenessError::SelfMissing { pid })?;
        WorkerLiveness::new(pid, ticks, boot_id).map_err(LivenessError::Invalid)
    }

    /// Decides whether `recorded` names a worker instance that still exists.
    ///
    /// The order of the checks is ADR-0024's and is load-bearing. The boot id is compared
    /// first because it settles the case from one file read with no per-pid lookup, and
    /// because a start-time is measured since boot: across a reboot the pid and start-time
    /// pair can legitimately collide with a dead worker's, which is exactly the event most
    /// likely to have killed the worker.
    ///
    /// # Errors
    ///
    /// Returns [`LivenessError`] if a signal cannot be read. An unreadable signal is never
    /// resolved as a verdict in either direction: reporting live would strand the task and
    /// reporting lost would reclaim a worktree from a running agent.
    pub fn classify(&self, recorded: &WorkerLiveness) -> Result<Ownership, LivenessError> {
        let current_boot = self.boot_id()?;
        if current_boot != recorded.boot_id() {
            return Ok(Ownership::Lost(LostReason::DifferentBoot {
                recorded: recorded.boot_id().to_owned(),
                current: current_boot,
            }));
        }
        let pid = recorded.pid();
        let Some(actual_ticks) = self.start_time_ticks(pid)? else {
            return Ok(Ownership::Lost(LostReason::ProcessGone { pid }));
        };
        if actual_ticks != recorded.start_time_ticks() {
            return Ok(Ownership::Lost(LostReason::PidReused {
                pid,
                recorded_ticks: recorded.start_time_ticks(),
                actual_ticks,
            }));
        }
        Ok(Ownership::Live)
    }
}

/// Reads field 22 of a `/proc/<pid>/stat` record.
///
/// The split is on the *last* `)` rather than on whitespace because field 2 is the
/// executable name in parentheses and may itself contain spaces and parentheses: a process
/// named `(my cmd)` makes a whitespace split count the wrong fields, which would compare a
/// start time against some other number and silently report pid reuse.
fn parse_start_time_ticks(raw: &str, path: &Path) -> Result<u64, LivenessError> {
    let malformed = || LivenessError::MalformedStat {
        path: path.to_path_buf(),
    };
    let after_name = raw.rsplit_once(')').ok_or_else(malformed)?.1;
    let index = STAT_START_TIME_FIELD
        .checked_sub(STAT_FIELDS_BEFORE_REMAINDER)
        .and_then(|one_based| one_based.checked_sub(1))
        .ok_or_else(malformed)?;
    after_name
        .split_whitespace()
        .nth(index)
        .ok_or_else(malformed)?
        .parse()
        .map_err(|_| malformed())
}

/// A liveness signal that could not be read.
#[derive(Debug, thiserror::Error)]
pub enum LivenessError {
    /// A `/proc` file could not be read.
    #[error("cannot read {path}: {source}", path = path.display())]
    ReadFailed {
        /// The file that could not be read.
        path: PathBuf,
        /// The underlying IO failure.
        source: std::io::Error,
    },
    /// The boot id file was readable and blank.
    #[error("{path} is blank, so it cannot identify this boot", path = path.display())]
    BlankBootId {
        /// The file that was blank.
        path: PathBuf,
    },
    /// A stat record did not have the documented shape.
    #[error("{path} does not hold a readable start time", path = path.display())]
    MalformedStat {
        /// The record that could not be parsed.
        path: PathBuf,
    },
    /// This process could not read its own stat record.
    #[error("this process (pid {pid}) has no readable /proc entry")]
    SelfMissing {
        /// This process's pid.
        pid: u32,
    },
    /// The signals were read but could not name a worker.
    #[error("the read signals do not identify a worker: {0}")]
    Invalid(#[source] InvalidWorkerLiveness),
}
