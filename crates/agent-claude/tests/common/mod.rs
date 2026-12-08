//! Fixture builders shared by the agent-claude integration tests.
//!
//! The git fixture matches the worker crate's `tests/common/mod.rs` so a test reads the
//! same way across crates. Keeping a second copy is cheaper than extracting a test-only
//! crate while only two consumers exist (the rule of three in docs/quality-bar.md).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::event::{EventId, PullRequestObservation};
use contributron_domain::pull_request::{
    AuthorLogin, Mergeable, ObservedPullRequest, PullRequestAuthor, PullRequestNumber,
    ReviewThread, ThreadId, ThreadResolution,
};
use contributron_domain::task::{
    Capability, CapabilitySet, RepositoryContext, Task, TaskDescription, TaskLimits,
};
use contributron_store::EventStore;
use contributron_worker::worktree::AttemptWorktrees;
use tempfile::TempDir;

const FIXTURE_AUTHOR: &str = "Contributron Test";
const FIXTURE_EMAIL: &str = "test@example.invalid";

pub(crate) struct GitRepo {
    directory: TempDir,
    head_sha: String,
}

impl GitRepo {
    pub(crate) fn with_one_commit() -> Self {
        let directory = TempDir::new().expect("tmp");
        let path = directory.path().to_path_buf();
        git(&path, &["init", "--quiet", "--initial-branch", "main"]);
        git(
            &path,
            &[
                "commit",
                "--quiet",
                "--allow-empty",
                "--message",
                "fixture commit",
            ],
        );
        let head_sha = git(&path, &["rev-parse", "HEAD"]).trim().to_owned();
        Self {
            directory,
            head_sha,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        self.directory.path()
    }

    pub(crate) fn head_sha(&self) -> &str {
        &self.head_sha
    }
}

fn command(repository: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repository)
        .args([
            "-c",
            &format!("user.name={FIXTURE_AUTHOR}"),
            "-c",
            &format!("user.email={FIXTURE_EMAIL}"),
        ])
        .args(args);
    command
}

fn git(repository: &Path, args: &[&str]) -> String {
    let output = command(repository, args).output().expect("git runs");
    assert!(
        output.status.success(),
        "`git {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn unique_tag() -> u32 {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    COUNTER.fetch_add(1, Ordering::SeqCst)
}

pub(crate) fn observation(agent_visible_title: &str) -> PullRequestObservation {
    PullRequestObservation::new(
        Attribution::local_operator(
            UserId::new("owner").expect("test user"),
            WorkerId::new("cli").expect("static worker"),
        ),
        ObservedPullRequest::new(
            PullRequestNumber::new(7).expect("non-zero pull request number"),
            agent_visible_title,
            false,
            PullRequestAuthor::Account {
                login: AuthorLogin::new("alice").expect("non-empty login"),
            },
            Mergeable::Unknown,
            vec![ReviewThread {
                id: ThreadId::new("T1").expect("non-empty id"),
                resolution: ThreadResolution::Unresolved,
            }],
        ),
    )
}

pub(crate) fn event_id(title: &str) -> EventId {
    observation(title).event_id().expect("event id")
}

pub(crate) fn task(repo: &GitRepo, title: &str, description: &str) -> Task {
    let title = format!("{title}-{}", unique_tag());
    Task::queued(
        &event_id(&title),
        Attribution {
            user: UserId::new("owner").expect("test user"),
            worker: WorkerId::new("cli").expect("static worker"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new("claude-code").expect("agent id"),
            },
        },
        TaskDescription::new(description).expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            PullRequestNumber::new(7).expect("seven"),
            repo.head_sha(),
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree]),
        TaskLimits::new(60, 65_536).expect("both non-zero"),
    )
    .expect("attribution carries an agent")
}

pub(crate) fn task_with_limits(
    repo: &GitRepo,
    title: &str,
    description: &str,
    limits: TaskLimits,
) -> Task {
    let title = format!("{title}-{}", unique_tag());
    Task::queued(
        &event_id(&title),
        Attribution {
            user: UserId::new("owner").expect("test user"),
            worker: WorkerId::new("cli").expect("static worker"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new("claude-code").expect("agent id"),
            },
        },
        TaskDescription::new(description).expect("non-blank"),
        RepositoryContext::new(
            "octo-org",
            "project",
            PullRequestNumber::new(7).expect("seven"),
            repo.head_sha(),
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree]),
        limits,
    )
    .expect("attribution carries an agent")
}

pub(crate) fn open_store(path: &Path) -> EventStore {
    EventStore::open(path, UserId::new("owner").expect("test user")).expect("open")
}

/// Everything a scenario needs to drive one dispatch: a store with the observation
/// written, a worktree registry, a git repo, and the tempdir holding both.
pub(crate) struct Fixture {
    pub tmp: TempDir,
    pub store: EventStore,
    pub worktrees: AttemptWorktrees,
    pub repo: GitRepo,
}

pub(crate) fn prepare() -> Fixture {
    let tmp = TempDir::new().expect("tmp");
    let repo = GitRepo::with_one_commit();
    let store_path = tmp.path().join("events.sqlite3");
    let store = open_store(&store_path);
    let worktrees = AttemptWorktrees::new(repo.path(), tmp.path().join("worktrees"))
        .expect("the worktrees directory canonicalizes");
    store
        .write(&observation(&format!("prepare-{}", unique_tag())))
        .expect("observation persists");
    Fixture {
        tmp,
        store,
        worktrees,
        repo,
    }
}

/// Path to the `fake-claude-cli` binary this crate builds.
pub(crate) fn fake_cli_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-claude-cli"))
}

/// Writes `envelope` to a canned file inside `tmp` and returns the path. The fake CLI
/// reads it when `FAKE_CLAUDE_MODE=canned-envelope` is set.
pub(crate) fn write_canned_envelope(tmp: &TempDir, envelope: &str) -> PathBuf {
    let path = tmp.path().join("envelope.json");
    std::fs::write(&path, envelope).expect("envelope persists");
    path
}

/// Merges adapter-produced env with scenario-specific extras (mode, envelope path, etc).
pub(crate) fn merge_env(
    base: &BTreeMap<OsString, OsString>,
    extras: &[(&str, &str)],
) -> BTreeMap<OsString, OsString> {
    let mut merged = base.clone();
    for (key, value) in extras {
        merged.insert(OsString::from(*key), OsString::from(*value));
    }
    merged
}
