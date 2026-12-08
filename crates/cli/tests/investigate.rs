//! Slice 0029 scenarios 11 and 12: the `investigate` command reconciles before it
//! dispatches, prints every list the pass returns, and only reconciles the repository it
//! was pointed at.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::doc_markdown,
    clippy::missing_errors_doc
)]

use std::ffi::OsString;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use contributron_cli::investigate::{InvestigateArgs, run as investigate_run};
use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::event::PullRequestObservation;
use contributron_domain::pull_request::{
    AuthorLogin, Mergeable, ObservedPullRequest, PullRequestAuthor, PullRequestNumber,
    ReviewThread, ThreadId, ThreadResolution,
};
use contributron_domain::task::{
    Attempt, Capability, CapabilitySet, RepositoryContext, Task, TaskDescription, TaskLimits,
    TaskState, TaskStateKind, WorkerLiveness,
};
use contributron_store::EventStore;
use tempfile::TempDir;

const FIXTURE_AUTHOR: &str = "Contributron Test";
const FIXTURE_EMAIL: &str = "test@example.invalid";

/// A real repository with one commit, so the AttemptWorktrees constructor has something to
/// canonicalize and the reconciler has something to prune.
struct GitRepo {
    dir: TempDir,
    head_sha: String,
}

impl GitRepo {
    fn new() -> Self {
        let dir = TempDir::new().expect("tmp");
        run_git(dir.path(), &["init", "--quiet", "--initial-branch", "main"]);
        run_git(
            dir.path(),
            &["commit", "--quiet", "--allow-empty", "--message", "fixture"],
        );
        let head = run_git(dir.path(), &["rev-parse", "HEAD"]);
        Self {
            dir,
            head_sha: head.trim().to_owned(),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn head_sha(&self) -> &str {
        &self.head_sha
    }
}

fn run_git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            &format!("user.name={FIXTURE_AUTHOR}"),
            "-c",
            &format!("user.email={FIXTURE_EMAIL}"),
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn write_observation(store: &EventStore, owner: &str, pr_number: u64, title: &str) {
    let observation = PullRequestObservation::new(
        Attribution::local_operator(
            UserId::new("local-operator").expect("local user"),
            WorkerId::new("cli").expect("worker"),
        ),
        ObservedPullRequest::new(
            PullRequestNumber::new(pr_number).expect("non-zero"),
            title,
            false,
            PullRequestAuthor::Account {
                login: AuthorLogin::new("alice").expect("login"),
            },
            Mergeable::Unknown,
            vec![ReviewThread {
                id: ThreadId::new("T1").expect("id"),
                resolution: ThreadResolution::Unresolved,
            }],
        ),
    );
    // The owner_user column is derived from the attribution's user. Using local-operator
    // here matches the store's open() owner.
    assert_eq!(owner, "local-operator", "fixture owner mismatch");
    store.write(&observation).expect("write observation");
}

fn open_store(path: &Path) -> EventStore {
    EventStore::open(path, UserId::new("local-operator").expect("user")).expect("open store")
}

#[allow(clippy::too_many_arguments)]
fn args_for(
    store_path: PathBuf,
    repo_path: PathBuf,
    owner: &str,
    repo: &str,
    pr: u64,
    head_sha: &str,
    program: &str,
    argv: &[&str],
    worktree_root: Option<PathBuf>,
) -> InvestigateArgs {
    InvestigateArgs {
        store_path,
        repo_path,
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        pull_request: pr,
        head_sha: head_sha.to_owned(),
        agent: "claude-code".to_owned(),
        description: "investigate thread T1".to_owned(),
        wall_clock_secs: 30,
        max_output_bytes: 4_096,
        worktree_root,
        program: Some(PathBuf::from(program)),
        args: argv.iter().map(OsString::from).collect(),
        local_user: "local-operator".to_owned(),
        worker_id: "cli".to_owned(),
        agent_adapter: None,
        claude_cli_path: None,
        anthropic_token_path: None,
        operator_home: None,
    }
}

/// A ready-made task Running for a repository the pass was pointed at, with an impossibly
/// dead pid, so it is reclaimed. Returns the task's id.
fn seed_running_with_dead_owner(
    store: &EventStore,
    owner: &str,
    repo: &str,
    pr: u64,
    title: &str,
    head_sha: &str,
) {
    write_observation(store, "local-operator", pr, title);
    let observation = PullRequestObservation::new(
        Attribution {
            user: UserId::new("local-operator").expect("user"),
            worker: WorkerId::new("cli").expect("worker"),
            agent: ExecutingAgent::Agent {
                id: AgentId::new("claude-code").expect("agent"),
            },
        },
        ObservedPullRequest::new(
            PullRequestNumber::new(pr).expect("non-zero"),
            title,
            false,
            PullRequestAuthor::Account {
                login: AuthorLogin::new("alice").expect("login"),
            },
            Mergeable::Unknown,
            vec![ReviewThread {
                id: ThreadId::new("T1").expect("id"),
                resolution: ThreadResolution::Unresolved,
            }],
        ),
    );
    let event_id = observation.event_id().expect("event id");
    let attribution = Attribution {
        user: UserId::new("local-operator").expect("user"),
        worker: WorkerId::new("cli").expect("worker"),
        agent: ExecutingAgent::Agent {
            id: AgentId::new("claude-code").expect("agent"),
        },
    };
    let mut task = Task::queued(
        &event_id,
        attribution,
        TaskDescription::new("seeded running task").expect("non-blank"),
        RepositoryContext::new(
            owner,
            repo,
            PullRequestNumber::new(pr).expect("pr"),
            head_sha,
        )
        .expect("context"),
        CapabilitySet::new([Capability::ReadWorktree]),
        TaskLimits::new(60, 65_536).expect("limits"),
    )
    .expect("queued");
    store.write_task(&task).expect("write queued");

    // Transition to Running with an implausible worker (pid 2 is a kernel thread; a
    // fabricated boot id ensures the reconciler classifies it as `DifferentBoot`).
    let fake_worker = WorkerLiveness::new(2, 1, "00000000-0000-0000-0000-000000000000".to_owned())
        .expect("worker");
    store
        .transition_task(
            &mut task,
            TaskState::Running {
                worker: fake_worker,
            },
        )
        .expect("transition to running");
}

#[test]
fn the_command_reconciles_first_and_prints_what_the_pass_found() {
    let tmp = TempDir::new().expect("tmp");
    let repo = GitRepo::new();
    let store_path = tmp.path().join("events.sqlite3");
    {
        let store = open_store(&store_path);
        // The task to reclaim: a Running row whose owner cannot exist.
        seed_running_with_dead_owner(
            &store,
            "octo-org",
            "project",
            9,
            "pre-existing",
            repo.head_sha(),
        );
        // The observation this command's new task will attach to.
        write_observation(&store, "local-operator", 7, "to-dispatch");
    }

    let worktree_root = tmp.path().join("worktrees");
    let args = args_for(
        store_path.clone(),
        repo.path().to_path_buf(),
        "octo-org",
        "project",
        7,
        repo.head_sha(),
        "/bin/sh",
        &["-c", "printf ok"],
        Some(worktree_root),
    );

    let mut out = Cursor::new(Vec::new());
    let report = investigate_run(&args, &mut out).expect("command runs");
    let printed = String::from_utf8(out.into_inner()).expect("utf-8");

    // The pass reported the pre-existing Running row as reclaimed.
    assert!(
        printed.contains("reconcile: reclaimed"),
        "reconcile line missing: {printed}"
    );
    assert!(
        printed.contains("dispatch: reported"),
        "dispatch line missing: {printed}"
    );
    // `is_clean()` says "no errors", not "nothing happened" (a reclaim without a cleanup
    // failure is still clean). The reconciled-task evidence is the row's post-pass state,
    // which is asserted below.
    assert!(
        report.reconciliation,
        "the pass had no errors, so is_clean is true"
    );
    assert_eq!(report.terminal_state, TaskState::Reported);

    // The reclaimed task is Lost and stays Lost: the pass does not queue it for retry.
    let store = open_store(&store_path);
    let tasks = store.list_tasks().expect("list");
    // One is the new task that was just dispatched (Reported), one is the reclaimed row
    // (Lost).
    let kinds: Vec<_> = tasks.iter().map(|t| t.state().kind()).collect();
    assert!(kinds.contains(&TaskStateKind::Reported));
    assert!(kinds.contains(&TaskStateKind::Lost));
}

#[test]
fn a_task_of_another_repository_is_left_alone_by_this_repositorys_pass() {
    let tmp = TempDir::new().expect("tmp");
    let repo = GitRepo::new();
    let store_path = tmp.path().join("events.sqlite3");
    {
        let store = open_store(&store_path);
        // A Running row of a different repository, with a dead owner. The pass this
        // command runs is scoped to `this-org/this-repo`, so that row must stay as it is.
        seed_running_with_dead_owner(
            &store,
            "other-org",
            "other-repo",
            42,
            "other-repo-task",
            repo.head_sha(),
        );
        write_observation(&store, "local-operator", 7, "scope-test");
    }

    let worktree_root = tmp.path().join("worktrees");
    let args = args_for(
        store_path.clone(),
        repo.path().to_path_buf(),
        "this-org",
        "this-repo",
        7,
        repo.head_sha(),
        "/bin/sh",
        &["-c", "printf ok"],
        Some(worktree_root),
    );

    let mut out = Cursor::new(Vec::new());
    investigate_run(&args, &mut out).expect("command runs");
    let printed = String::from_utf8(out.into_inner()).expect("utf-8");

    // The other-repo row is reported as belonging to another repository's pass, not
    // reclaimed.
    assert!(
        printed.contains("reconcile: other-repository"),
        "other-repository line missing: {printed}"
    );
    assert!(
        !printed.contains("reconcile: reclaimed"),
        "no row of this repository should have been reclaimed: {printed}"
    );

    // The other-repo task row is still Running with its original (dead) worker.
    let store = open_store(&store_path);
    let tasks = store.list_tasks().expect("list");
    let other_repo_task = tasks
        .iter()
        .find(|t| t.repository_context().repo() == "other-repo")
        .expect("the other-repo task is present");
    assert_eq!(other_repo_task.state().kind(), TaskStateKind::Running);
    // And the new task was dispatched normally; the Attempt accessor exists to let a
    // test reach the inner domain value without a serializer.
    let new_task = tasks
        .iter()
        .find(|t| t.repository_context().repo() == "this-repo")
        .expect("the new task is present");
    assert_eq!(new_task.state().kind(), TaskStateKind::Reported);
    assert_eq!(new_task.attempt(), Attempt::FIRST);
}

#[test]
fn the_command_dispatches_through_the_claude_adapter_when_asked() {
    let tmp = TempDir::new().expect("tmp");
    let repo = GitRepo::new();
    let store_path = tmp.path().join("events.sqlite3");
    {
        let store = open_store(&store_path);
        write_observation(&store, "local-operator", 7, "claude-adapter-path");
    }

    // A fake Claude CLI is a two-line shell script that reads stdin and prints a canned
    // envelope. Keeping it inline avoids the cross-crate `CARGO_BIN_EXE_<name>` hole:
    // the agent-claude crate owns the real fake binary, but a CLI integration test
    // can't name a sibling crate's bin by env var, so we write a minimal substitute here.
    let fake_cli = tmp.path().join("fake-claude");
    std::fs::write(
        &fake_cli,
        "#!/bin/sh\n/bin/cat >/dev/null\n/bin/cat <<'JSON'\n{\"result\":\"ok\",\"session_id\":\"s\",\"num_turns\":1,\"duration_ms\":10,\"total_cost_usd\":0.0,\"usage\":{\"input_tokens\":0,\"output_tokens\":0,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0},\"permission_denials\":[],\"stop_reason\":\"end_turn\"}\nJSON\n",
    )
    .expect("fake cli");
    let mut perms = std::fs::metadata(&fake_cli).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_cli, perms).expect("chmod");

    // The token lives outside the worktree root the CLI picks (that root is a sibling of
    // the store, so a file under `tmp` passes invariant 10).
    let token_path = tmp.path().join("token.txt");
    std::fs::write(&token_path, "sk-ant-test\n").expect("token");

    let mut args = args_for(
        store_path.clone(),
        repo.path().to_path_buf(),
        "octo-org",
        "project",
        7,
        repo.head_sha(),
        "/bin/echo",
        &[],
        None,
    );
    args.agent_adapter = Some("claude-code".to_owned());
    args.claude_cli_path = Some(fake_cli);
    args.anthropic_token_path = Some(token_path);
    args.program = None;
    args.args.clear();

    let mut out = Cursor::new(Vec::new());
    let report = investigate_run(&args, &mut out).expect("run");
    assert_eq!(report.terminal_state, TaskState::Reported);

    let store = open_store(&store_path);
    let tasks = store.list_tasks().expect("list");
    assert_eq!(tasks.len(), 1);
    let report_row = store
        .latest_report_for_task(tasks[0].id())
        .expect("read")
        .expect("one report row");
    assert_eq!(report_row.result_text, "ok");
    assert_eq!(
        report_row.auth_mode,
        contributron_domain::report::AuthMode::ApiKey
    );
}
