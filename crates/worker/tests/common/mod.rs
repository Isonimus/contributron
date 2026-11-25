//! Fixture builders shared by the worker crate's integration tests.
//!
//! The git fixtures drive the real `git` binary against a real repository in a temporary
//! directory. A mock is deliberately not used: every behaviour these tests rely on (a lock
//! refusing `remove --force`, a branch outliving its worktree, a listing surviving a deleted
//! checkout) is git's own, measured in `scripts/worktree-lifecycle-probe.mjs` for ADR-0024,
//! and a mock would assert our belief about git rather than git.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Each integration test is its own binary and compiles this module separately, so a builder
// only one of them needs reads as dead code in the others. The alternative is a fixture per
// test file, which is three copies of the git setup.
#![allow(dead_code)]

use std::path::Path;
use std::process::Command;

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
use tempfile::TempDir;

/// A committer identity for the fixture repositories. Fixed here rather than inherited from
/// the machine's git configuration, so the tests do not depend on the operator having one
/// and do not write the operator's identity into a temporary repository.
const FIXTURE_AUTHOR: &str = "Contributron Test";
/// `.invalid` is reserved by RFC 2606 and can never be a real address.
const FIXTURE_EMAIL: &str = "test@example.invalid";

/// A throwaway git repository with one commit.
pub(crate) struct GitRepo {
    directory: TempDir,
    head_sha: String,
}

impl GitRepo {
    /// Initializes a repository holding a single empty commit.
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
                "the fixture commit",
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

    /// Runs a git command in this repository and returns its stdout.
    pub(crate) fn git(&self, args: &[&str]) -> String {
        git(self.directory.path(), args)
    }

    /// Runs a git command in another directory, such as one of this repository's worktrees.
    pub(crate) fn git_in(directory: &Path, args: &[&str]) -> String {
        git(directory, args)
    }

    /// Runs a git command that is expected to fail, returning its stderr.
    pub(crate) fn git_expecting_failure(&self, args: &[&str]) -> String {
        let output = command(self.directory.path(), args)
            .output()
            .expect("git runs");
        assert!(
            !output.status.success(),
            "expected `git {}` to fail, but it succeeded",
            args.join(" ")
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    /// Whether a branch exists in this repository.
    pub(crate) fn has_branch(&self, name: &str) -> bool {
        command(
            self.directory.path(),
            &["rev-parse", "--verify", &format!("refs/heads/{name}")],
        )
        .output()
        .expect("git runs")
        .status
        .success()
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

/// An observation whose event id is stable, so a task id derived from it is stable too.
pub(crate) fn observation(agent_visible_title: &str) -> PullRequestObservation {
    PullRequestObservation::new(
        Attribution::local_operator(
            UserId::new("owner").expect("test user"),
            WorkerId::new("cli").expect("static test id"),
        ),
        ObservedPullRequest::new(
            PullRequestNumber::new(7).expect("non-zero pull request number"),
            agent_visible_title,
            false,
            PullRequestAuthor::Account {
                login: AuthorLogin::new("alice").expect("a non-empty login"),
            },
            Mergeable::Unknown,
            vec![ReviewThread {
                id: ThreadId::new("T1").expect("a non-empty identifier"),
                resolution: ThreadResolution::Unresolved,
            }],
        ),
    )
}

pub(crate) fn event_id(title: &str) -> EventId {
    observation(title).event_id().expect("event id")
}

/// A queued task against `head_sha`, identified by the observation title and the agent.
pub(crate) fn task(title: &str, agent: &str, head_sha: &str) -> Task {
    task_in("octo-org", "project", title, agent, head_sha)
}

/// The same, naming a specific repository, for the tests about reconciliation scope.
pub(crate) fn task_in(owner: &str, repo: &str, title: &str, agent: &str, head_sha: &str) -> Task {
    Task::queued(
        &event_id(title),
        Attribution {
            user: UserId::new("owner").expect("test user"),
            worker: WorkerId::new("cli").expect("static test id"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new(agent).expect("test agent"),
            },
        },
        TaskDescription::new("Explain why thread T1 is unresolved").expect("non-blank"),
        RepositoryContext::new(
            owner,
            repo,
            PullRequestNumber::new(7).expect("seven"),
            head_sha,
        )
        .expect("every field present"),
        CapabilitySet::new([Capability::ReadWorktree, Capability::ReadReviewThreads]),
        TaskLimits::new(600, 65_536).expect("both non-zero"),
    )
    .expect("the attribution names an agent")
}

pub(crate) fn open_store(path: &Path) -> EventStore {
    EventStore::open(path, UserId::new("owner").expect("test user")).expect("open")
}
