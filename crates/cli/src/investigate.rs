//! The `investigate` subcommand: reconcile what one repository's lost workers left behind,
//! then dispatch a bounded child process for one agent task inside a per-attempt worktree.
//!
//! The command's mandate is in slice 0029, and the shape is in ADR-0024 (reconcile first,
//! on startup) and ADR-0028 (the reclaim pass is scoped to one repository). It is the first
//! consumer of the worker crate and the first code path in this repository that creates a
//! `Running` row, which makes it the first on which the startup-reconciliation half of
//! invariant 12 actually binds.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use contributron_agent_claude::{AuthConfig, ClaudeAdapter, ClaudeConfig};
use contributron_domain::actor::{AgentId, Attribution, ExecutingAgent, UserId, WorkerId};
use contributron_domain::event::PullRequestObservation;
use contributron_domain::pull_request::PullRequestNumber;
use contributron_domain::task::{
    Capability, CapabilitySet, RepositoryContext, Task, TaskDescription, TaskLimits, TaskState,
};
use contributron_store::EventStore;
use contributron_worker::execute::{DispatchConfig, Dispatched, dispatch, dispatch_with_config};
use contributron_worker::liveness::ProcFs;
use contributron_worker::reconcile::{ReconciledRepository, reconcile};
use contributron_worker::worktree::AttemptWorktrees;

/// Everything the command needs. Parsed from the `Investigate` subcommand.
#[derive(Debug)]
pub struct InvestigateArgs {
    /// Path to the SQLite store.
    pub store_path: PathBuf,
    /// Local path to the git repository whose worktrees this dispatch uses.
    pub repo_path: PathBuf,
    /// GitHub owner of the pull request.
    pub owner: String,
    /// GitHub repository name.
    pub repo: String,
    /// The pull request number.
    pub pull_request: u64,
    /// The head SHA of the commit the task runs against.
    pub head_sha: String,
    /// The agent that will execute the task.
    pub agent: String,
    /// The task description handed to the agent.
    pub description: String,
    /// Wall-clock bound in whole seconds.
    pub wall_clock_secs: u32,
    /// Output cap in bytes.
    pub max_output_bytes: u64,
    /// Where per-attempt worktrees live. Defaults to a `worktrees` directory next to the
    /// store file, which is where an operator expects to find them next to the state the
    /// pass reads.
    pub worktree_root: Option<PathBuf>,
    /// The absolute program path to spawn. Required for the raw dispatch path; unused
    /// when [`agent_adapter`] is set.
    ///
    /// [`agent_adapter`]: Self::agent_adapter
    pub program: Option<PathBuf>,
    /// Arguments to pass.
    pub args: Vec<OsString>,
    /// The local operator's user id (the store's owner scope).
    pub local_user: String,
    /// The worker id this dispatch runs under.
    pub worker_id: String,
    /// Which adapter to run the task under. Only `"claude-code"` is understood; `None`
    /// keeps the raw-program dispatch path (slice 0029) intact.
    pub agent_adapter: Option<String>,
    /// Absolute path to the Claude Code CLI. Required when [`agent_adapter`] is
    /// `"claude-code"`.
    ///
    /// [`agent_adapter`]: Self::agent_adapter
    pub claude_cli_path: Option<PathBuf>,
    /// Absolute path to a file whose first line is an `ANTHROPIC_API_KEY`. Mutually
    /// exclusive with [`operator_home`].
    ///
    /// [`operator_home`]: Self::operator_home
    pub anthropic_token_path: Option<PathBuf>,
    /// Absolute path to the operator's `$HOME`, used for OAuth/paid-plan auth. Mutually
    /// exclusive with [`anthropic_token_path`].
    ///
    /// [`anthropic_token_path`]: Self::anthropic_token_path
    pub operator_home: Option<PathBuf>,
}

/// Runs the full command: open, reconcile, queue, dispatch, report.
///
/// Writes to the two writable handles passed in, so the test fixture can observe every
/// line this command prints.
///
/// # Errors
///
/// Returns an error if any step before the dispatch fails. A terminal `Failed` state is
/// not an error: the command prints the reason to `out` and returns `Ok`.
pub fn run<W: Write>(args: &InvestigateArgs, out: &mut W) -> Result<RunReport> {
    let owner = UserId::new(&args.local_user)
        .with_context(|| format!("invalid local user id `{}`", args.local_user))?;
    let store = EventStore::open(&args.store_path, owner.clone())
        .with_context(|| format!("opening the store at {}", args.store_path.display()))?;

    let worktree_root: PathBuf = args.worktree_root.as_deref().map_or_else(
        || {
            args.store_path
                .parent()
                .unwrap_or(Path::new("."))
                .join("worktrees")
        },
        Path::to_path_buf,
    );
    let worktrees = AttemptWorktrees::new(&args.repo_path, &worktree_root)
        .with_context(|| format!("preparing worktrees under {}", worktree_root.display()))?;
    let proc_fs = ProcFs::host();

    // Reconcile first, scoped to the repository this command names (ADR-0024, ADR-0028).
    // Every list the pass returns is printed on stdout, which is what closes the ledger
    // bug line that nothing surfaced the pass's outcomes to anybody.
    let scope = ReconciledRepository::new(&args.owner, &args.repo);
    let report = reconcile(&store, &worktrees, &proc_fs, &scope)
        .context("running the startup reconciliation pass")?;
    print_reconciliation(&report, out)?;

    // The event identity is derived from a recorded observation, not invented here: this
    // is the slice's "a task can only be dispatched against state the system actually
    // observed" clause.
    let observed = store
        .latest_for_number(args.pull_request)
        .with_context(|| format!("reading the latest observation for #{}", args.pull_request))?
        .ok_or_else(|| {
            anyhow!(
                "no recorded observation for #{} under owner `{}`; record one with `watch` first",
                args.pull_request,
                args.local_user,
            )
        })?;

    let agent_id =
        AgentId::new(&args.agent).with_context(|| format!("invalid agent id `{}`", args.agent))?;
    let worker_id = WorkerId::new(&args.worker_id)
        .with_context(|| format!("invalid worker id `{}`", args.worker_id))?;
    let attribution = Attribution {
        user: owner,
        worker: worker_id,
        agent: ExecutingAgent::Agent { id: agent_id },
    };
    // The attribution is not part of the event id (invariant 9), so rebuilding the
    // observation here with a local attribution yields the same event id.
    let event_observation = PullRequestObservation::new(attribution.clone(), observed);
    let event_id = event_observation
        .event_id()
        .context("deriving an event id from the observation")?;

    let pr_number = PullRequestNumber::new(args.pull_request)
        .context("the pull request number must be at least 1")?;
    let repository_context =
        RepositoryContext::new(&args.owner, &args.repo, pr_number, &args.head_sha)
            .context("every repository context field must be non-blank")?;
    let description =
        TaskDescription::new(&args.description).context("a task description must be non-blank")?;
    let limits = TaskLimits::new(args.wall_clock_secs, args.max_output_bytes)
        .context("both limits must be non-zero")?;

    // Slice 0029 only grants ReadWorktree, which is the one capability the dispatch
    // enforces. A later rule will choose the set per rule and per task; the command is a
    // fixed shape for now.
    let capabilities = CapabilitySet::new([Capability::ReadWorktree]);

    let mut task = Task::queued(
        &event_id,
        attribution,
        description,
        repository_context,
        capabilities,
        limits,
    )
    .context("every field of the task contract must be present")?;

    let write = store
        .write_task(&task)
        .context("writing the queued task row")?;
    if matches!(
        write,
        contributron_store::TaskWriteOutcome::ContractMismatch
    ) {
        anyhow::bail!(
            "a task row for this event and agent is already stored under a different contract \
             (description, capabilities or limits). First-write-wins keeps the stored row; \
             re-run with matching values, or wait for the earlier attempt to terminate"
        );
    }

    let dispatched = match args.agent_adapter.as_deref() {
        None => {
            let program = args
                .program
                .as_deref()
                .ok_or_else(|| anyhow!("--agent-adapter is unset, so a program path is required"))?;
            dispatch(&store, &worktrees, &proc_fs, &mut task, program, &args.args)
                .context("dispatching the task")?
        }
        Some("claude-code") => dispatch_through_claude(args, &store, &worktrees, &proc_fs, &mut task)
            .context("dispatching the task through the Claude Code adapter")?,
        Some(other) => {
            return Err(anyhow!(
                "unknown --agent-adapter `{other}`; the only supported value is `claude-code`"
            ));
        }
    };

    print_dispatch_outcome(&dispatched, out)?;

    Ok(RunReport {
        reconciliation: report.is_clean(),
        task_was_fresh: matches!(write, contributron_store::TaskWriteOutcome::Fresh),
        terminal_state: dispatched.terminal_state,
    })
}

/// What `run` returns to the caller, for a test to assert over without parsing the printed
/// output.
#[derive(Debug)]
pub struct RunReport {
    /// Whether the reconciliation pass finished clean (nothing to report).
    pub reconciliation: bool,
    /// Whether the queued row was fresh. A duplicate is not an error here: `write_task`
    /// is first-write-wins (ADR-0025), and a re-dispatch of the same `(event_id, agent)`
    /// is addressing the same task row.
    pub task_was_fresh: bool,
    /// The state the task ended in.
    pub terminal_state: TaskState,
}

/// Configures the Claude adapter and runs the task through it.
///
/// Mutually-exclusive flag validation is here rather than on [`InvestigateArgs`] so a
/// library consumer that passes an invalid combination gets a loud error at run time
/// rather than a silent fallback; clap will refuse the combination at parse time too, so
/// the duplication costs nothing at a real CLI invocation.
fn dispatch_through_claude(
    args: &InvestigateArgs,
    store: &EventStore,
    worktrees: &AttemptWorktrees,
    proc_fs: &ProcFs,
    task: &mut Task,
) -> Result<Dispatched> {
    let claude_path = args
        .claude_cli_path
        .clone()
        .ok_or_else(|| anyhow!("--agent-adapter=claude-code needs --claude-cli-path"))?;
    let auth = match (&args.anthropic_token_path, &args.operator_home) {
        (Some(_), Some(_)) => {
            return Err(anyhow!(
                "--anthropic-token-path and --operator-home are mutually exclusive"
            ));
        }
        (None, None) => {
            return Err(anyhow!(
                "--agent-adapter=claude-code needs exactly one of --anthropic-token-path \
                 or --operator-home"
            ));
        }
        (Some(token_path), None) => {
            let worktree_root = worktrees.root().to_path_buf();
            let home_scratch = worktree_root.join(".home-scratch");
            std::fs::create_dir_all(&home_scratch)
                .with_context(|| format!("creating scratch HOME at {}", home_scratch.display()))?;
            AuthConfig::ApiKey {
                token_path: token_path.clone(),
                home_scratch,
            }
        }
        (None, Some(operator_home)) => AuthConfig::OperatorSession {
            operator_home: operator_home.clone(),
        },
    };
    let adapter = ClaudeAdapter::configure(ClaudeConfig {
        claude_path,
        worktree_root: worktrees.root().to_path_buf(),
        auth,
    })
    .context("configuring the Claude Code adapter")?;

    let invocation = adapter.invocation(task);
    let parser =
        |stdout: &[u8], id: &_, attempt| adapter.parse_envelope(stdout, id, attempt);
    let env: BTreeMap<OsString, OsString> = invocation.env.clone();
    let config = DispatchConfig {
        program: &invocation.program,
        args: &invocation.args,
        env: &env,
        stdin: Some(&invocation.stdin),
        parser: Some(&parser),
    };
    dispatch_with_config(store, worktrees, proc_fs, task, &config)
        .map_err(anyhow::Error::from)
}

fn print_reconciliation<W: Write>(
    report: &contributron_worker::reconcile::Reconciliation,
    out: &mut W,
) -> Result<()> {
    // Every outcome is printed. `Reconciliation::is_clean` means "no errors"; what the
    // ledger bug this slice closes was asking for is that EVERY outcome surfaces, so a
    // reclaim with no cleanup failure must not go quiet. The "nothing at all" case is
    // reported after the loop rather than before it.
    let mut printed = 0usize;
    for reclaimed in &report.reclaimed {
        writeln!(
            out,
            "reconcile: reclaimed task={} attempt={} reason={}",
            reclaimed.task_id.as_str(),
            reclaimed.attempt.get(),
            reclaimed.reason,
        )?;
        printed = printed.saturating_add(1);
    }
    for task_id in &report.left_running {
        writeln!(out, "reconcile: left-running task={}", task_id.as_str())?;
        printed = printed.saturating_add(1);
    }
    for task_id in &report.other_repositories {
        writeln!(out, "reconcile: other-repository task={}", task_id.as_str())?;
        printed = printed.saturating_add(1);
    }
    for unclassified in &report.unclassified {
        writeln!(
            out,
            "reconcile: unclassified task={} error={}",
            unclassified.task_id.as_str(),
            unclassified.error,
        )?;
        printed = printed.saturating_add(1);
    }
    for failure in &report.cleanup_failures {
        writeln!(
            out,
            "reconcile: cleanup-failure task={} attempt={} error={}",
            failure.task_id.as_str(),
            failure.attempt.get(),
            failure.error,
        )?;
        printed = printed.saturating_add(1);
    }
    if let Some(error) = &report.prune_failure {
        writeln!(out, "reconcile: prune-failure error={error}")?;
        printed = printed.saturating_add(1);
    }
    if printed == 0 {
        writeln!(out, "reconcile: clean")?;
    }
    Ok(())
}

fn print_dispatch_outcome<W: Write>(dispatched: &Dispatched, out: &mut W) -> Result<()> {
    match &dispatched.terminal_state {
        TaskState::Reported => {
            writeln!(out, "dispatch: reported bytes={}", dispatched.stdout.len())?;
        }
        TaskState::Failed { reason } => {
            writeln!(out, "dispatch: failed reason={reason:?}")?;
        }
        other => writeln!(out, "dispatch: unexpected terminal state {other:?}")?,
    }
    Ok(())
}
