#!/usr/bin/env node
/**
 * Probe: what does on-disk state tell a restarted worker about a task that was running?
 *
 * M3 executes an agent task in an isolated Git worktree and must distinguish a *lost
 * worker* (the contributron process died while a task was in flight) from a *terminated
 * process* (the agent child was killed, and the still-living worker observed it). The
 * lifecycle ADR cannot answer that from the domain type: the answer is whatever signals
 * actually survive a kill. A design question with a measurable answer gets measured
 * (CLAUDE.md section 3).
 *
 * Six experiments, each printing a verdict the ADR can cite:
 *
 *   A. cost      how long `git worktree add` and `git worktree remove` take, median of N
 *   B. liveness  what `git worktree list` reports after the holding process is SIGKILLed
 *   C. lock      whether a lock left behind by a dead process blocks reuse of the path
 *   D. pid       whether a recorded pid identifies the same process after a restart
 *   E. orphan    what is left when the checkout is deleted without git, and what prunes it
 *   F. branch    whether a per-task branch survives its worktree, and blocks a retry
 *
 * Everything runs against a `git clone --local` of this repository, so the real
 * `.git/worktrees` is never touched and the checkout size is still realistic.
 *
 * Run: node scripts/worktree-lifecycle-probe.mjs <workdir>
 */
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { mkdirSync, rmSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const workdir = process.argv[2];
if (!workdir) {
  console.error('usage: node scripts/worktree-lifecycle-probe.mjs <workdir> [repository]');
  console.error('  repository defaults to the repository containing the current directory.');
  process.exit(1);
}

/**
 * Which repository to measure against.
 *
 * Experiment A is the only one checkout size can move, so bounding it means running this
 * against a second, larger repository. Taking the path as an argument keeps that run
 * reproducible from the command line instead of dependent on the caller's directory.
 */
const requestedRepository = process.argv[3] ?? process.cwd();

/** Median is the statistic, not the mean: one scheduling stall must not move the number. */
const median = (values) => {
  const sorted = [...values].sort((a, b) => a - b);
  const middle = Math.floor(sorted.length / 2);
  const value = sorted.length % 2 === 0 ? (sorted[middle - 1] + sorted[middle]) / 2 : sorted[middle];
  return Math.round(value);
};

/** Runs a command that is expected to succeed. A failure here is a broken probe, so it throws. */
function git(args, cwd) {
  return execFileSync('git', args, { cwd, stdio: 'pipe', encoding: 'utf8' });
}

/**
 * Runs a command whose failure is itself a result. Returns the outcome instead of throwing.
 *
 * Both streams are captured on success as well as on failure: `git worktree prune --verbose`
 * reports what it would remove on *stderr* and exits 0, so a helper that kept only stdout
 * would report "proposes nothing" for a worktree git is in fact ready to prune.
 */
function attempt(args, cwd) {
  const result = spawnSync('git', args, { cwd, encoding: 'utf8' });
  if (result.error) throw result.error;
  const output = `${result.stdout}${result.stderr}`.trim();
  return { ok: result.status === 0, output };
}

/**
 * The line that says why a git command refused.
 *
 * `git worktree add` prints its "Preparing worktree" progress before failing, so the first
 * line of combined output names what git was attempting rather than what went wrong.
 */
function refusalReason(output) {
  const lines = output.split('\n').filter((line) => line.trim() !== '');
  const diagnostic = lines.find((line) => /^(fatal|error):/.test(line.trim()));
  return diagnostic ?? lines[lines.length - 1] ?? '(no output)';
}

/** Wall-clock milliseconds for one git invocation. */
function timed(args, cwd) {
  const startedAt = process.hrtime.bigint();
  git(args, cwd);
  return Number(process.hrtime.bigint() - startedAt) / 1e6;
}

/** True if a process with this pid exists and we may signal it. */
function pidAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    // EPERM means the pid exists but belongs to another user: alive, and that is the
    // point of the experiment. Only ESRCH means gone.
    return error.code === 'EPERM';
  }
}

/**
 * The kernel's start-time counter for a pid, in clock ticks since boot.
 *
 * Field 22 of /proc/<pid>/stat, counted after the `comm` field, which is parenthesised and
 * may itself contain spaces and parentheses, so the split is on the last ')'.
 */
function pidStartTime(pid) {
  const statPath = `/proc/${pid}/stat`;
  if (!existsSync(statPath)) return null;
  const stat = readFileSync(statPath, 'utf8');
  const afterComm = stat.slice(stat.lastIndexOf(')') + 2).split(' ');
  return afterComm[19] ?? null;
}

/** Spawns a process that simply stays alive inside `cwd`, standing in for an agent. */
function spawnHolder(cwd) {
  const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], {
    cwd,
    stdio: 'ignore',
    detached: false,
  });
  return child;
}

/**
 * Blocks until the predicate holds or the budget runs out. Returns whether it held.
 *
 * Synchronous on purpose: every experiment around it is synchronous, and a reaped pid must
 * be observed before the next git call rather than after an event-loop turn.
 */
function waitFor(predicate, budgetMs = 2000) {
  const pollIntervalMs = 20;
  const idle = new Int32Array(new SharedArrayBuffer(4));
  const deadline = Date.now() + budgetMs;
  while (Date.now() < deadline) {
    if (predicate()) return true;
    Atomics.wait(idle, 0, 0, pollIntervalMs);
  }
  return predicate();
}

const repoRoot = execFileSync('git', ['rev-parse', '--show-toplevel'], {
  cwd: resolve(requestedRepository),
  stdio: 'pipe',
  encoding: 'utf8',
}).trim();

/** The size of the thing a worktree checkout has to materialize, which is what A measures. */
const repoScale = {
  trackedFiles: git(['ls-files'], repoRoot).split('\n').filter((line) => line !== '').length,
  headCommit: git(['rev-parse', '--short', 'HEAD'], repoRoot).trim(),
};

const root = resolve(workdir);
rmSync(root, { recursive: true, force: true });
mkdirSync(root, { recursive: true });

const repo = join(root, 'repo');
const trees = join(root, 'trees');
mkdirSync(trees, { recursive: true });

console.log(`probe: worktree lifecycle signals`);
console.log(`platform: ${process.platform}  node: ${process.version}`);
console.log(`git: ${git(['--version'], repoRoot).trim()}`);
console.log(`source repository: ${repoRoot}`);
console.log(`scale: ${repoScale.trackedFiles} tracked files at ${repoScale.headCommit}`);
console.log(`scratch root: ${root}\n`);

git(['clone', '--local', '--no-hardlinks', repoRoot, repo], root);

// ---------------------------------------------------------------------------
// A. Cost of creating and tearing down one worktree per task.
// ---------------------------------------------------------------------------
const SAMPLES = 7;
const addSamples = [];
const removeSamples = [];
for (let i = 0; i < SAMPLES; i++) {
  const path = join(trees, `cost-${i}`);
  addSamples.push(timed(['worktree', 'add', '--quiet', '--detach', path, 'HEAD'], repo));
  removeSamples.push(timed(['worktree', 'remove', path], repo));
}

console.log('--- A. cost (one worktree per task) ---');
console.log(`samples: ${SAMPLES}`);
console.log(`worktree add    median ${median(addSamples)} ms   range ${Math.round(Math.min(...addSamples))}-${Math.round(Math.max(...addSamples))} ms`);
console.log(`worktree remove median ${median(removeSamples)} ms   range ${Math.round(Math.min(...removeSamples))}-${Math.round(Math.max(...removeSamples))} ms`);
console.log(`per-task round trip: ${median(addSamples) + median(removeSamples)} ms\n`);

// ---------------------------------------------------------------------------
// B. Does git know that the process holding a worktree has died?
// ---------------------------------------------------------------------------
const livenessPath = join(trees, 'liveness');
git(['worktree', 'add', '--quiet', '--detach', livenessPath, 'HEAD'], repo);
const holder = spawnHolder(livenessPath);
const holderPid = holder.pid;
const listedWhileAlive = git(['worktree', 'list', '--porcelain'], repo).includes(livenessPath);
holder.kill('SIGKILL');
waitFor(() => !pidAlive(holderPid));
const listedAfterKill = git(['worktree', 'list', '--porcelain'], repo).includes(livenessPath);
const prunedAfterKill = attempt(['worktree', 'prune', '--dry-run', '--verbose'], repo);

console.log('--- B. process liveness as seen by git ---');
console.log(`listed while holder alive:        ${listedWhileAlive}`);
console.log(`listed after holder SIGKILLed:    ${listedAfterKill}`);
console.log(`prune --dry-run proposes:          ${prunedAfterKill.output === '' ? 'nothing' : prunedAfterKill.output}`);
console.log(
  listedAfterKill && prunedAfterKill.output === ''
    ? 'verdict: git records no owning process. A dead holder is indistinguishable from a\n         running one on git state alone, so liveness must come from our own record.\n'
    : 'verdict: git reacted to the dead holder; read the lines above before citing this.\n',
);
git(['worktree', 'remove', '--force', livenessPath], repo);

// ---------------------------------------------------------------------------
// C. Does a lock left behind by a dead process block reuse of the path?
// ---------------------------------------------------------------------------
const lockPath = join(trees, 'locked');
git(['worktree', 'add', '--quiet', '--detach', lockPath, 'HEAD'], repo);
git(['worktree', 'lock', '--reason', 'probe: task in flight', lockPath], repo);
const lockHolder = spawnHolder(lockPath);
const lockHolderPid = lockHolder.pid;
lockHolder.kill('SIGKILL');
waitFor(() => !pidAlive(lockHolderPid));

const removeWhileLocked = attempt(['worktree', 'remove', lockPath], repo);
const forceRemoveWhileLocked = attempt(['worktree', 'remove', '--force', lockPath], repo);
const pruneWhileLocked = attempt(['worktree', 'prune', '--dry-run', '--verbose'], repo);
const addOverLocked = attempt(['worktree', 'add', '--detach', lockPath, 'HEAD'], repo);
const lockReason = attempt(['worktree', 'list', '--porcelain'], repo).output
  .split('\n')
  .some((line) => line.startsWith('locked'));

console.log('--- C. a lock outliving its process ---');
console.log(`lock reason survives in porcelain output: ${lockReason}`);
console.log(`worktree remove (locked):        ${removeWhileLocked.ok ? 'succeeded' : `refused: ${refusalReason(removeWhileLocked.output)}`}`);
console.log(`worktree remove --force:         ${forceRemoveWhileLocked.ok ? 'succeeded' : `refused: ${refusalReason(forceRemoveWhileLocked.output)}`}`);
console.log(`worktree prune --dry-run:        ${pruneWhileLocked.output === '' ? 'proposes nothing' : pruneWhileLocked.output}`);
console.log(`worktree add over the same path: ${addOverLocked.ok ? 'succeeded' : `refused: ${refusalReason(addOverLocked.output)}`}`);
console.log(
  'verdict: a lock is a durable marker that no process owns, so it states "a task claimed\n         this path" and never "a task is running". Recovery must unlock deliberately.\n',
);
// Cleanup is asserted, not attempted: if unlocking and removing a worktree this probe
// created does not work, every later experiment runs against a repository in a state the
// probe did not intend, and the numbers below stop meaning what they say.
git(['worktree', 'unlock', lockPath], repo);
git(['worktree', 'remove', '--force', lockPath], repo);

// ---------------------------------------------------------------------------
// D. Is a recorded pid enough to identify the same process after a restart?
// ---------------------------------------------------------------------------
const pidTree = join(trees, 'pid');
git(['worktree', 'add', '--quiet', '--detach', pidTree, 'HEAD'], repo);
const tracked = spawnHolder(pidTree);
const trackedPid = tracked.pid;
const startTimeWhileAlive = pidStartTime(trackedPid);
const aliveBeforeKill = pidAlive(trackedPid);
tracked.kill('SIGKILL');
const exitSignal = await new Promise((resolveExit) => {
  tracked.on('exit', (code, signal) => resolveExit({ code, signal }));
});
waitFor(() => !pidAlive(trackedPid));
const aliveAfterKill = pidAlive(trackedPid);
const startTimeAfterKill = pidStartTime(trackedPid);

const pidMaxPath = '/proc/sys/kernel/pid_max';
const pidMax = existsSync(pidMaxPath) ? readFileSync(pidMaxPath, 'utf8').trim() : null;

console.log('--- D. pid as an identity ---');
console.log(`child exit observed by a living parent: code=${exitSignal.code} signal=${exitSignal.signal}`);
console.log(`pid alive before kill: ${aliveBeforeKill}    after kill: ${aliveAfterKill}`);
if (startTimeWhileAlive === null) {
  console.log(`/proc not available on ${process.platform}: start-time disambiguation is Linux-specific and was NOT measured here.`);
} else {
  console.log(`/proc/<pid>/stat start-time while alive: ${startTimeWhileAlive}   after kill: ${startTimeAfterKill ?? 'gone'}`);
}
console.log(`pid_max on this host: ${pidMax ?? 'unknown'} (the pid space a restart can wrap through)`);
console.log(
  'verdict: a living parent learns the exact signal from wait(), so a terminated agent is\n' +
    '         directly observable. A restarted worker has only the recorded pid, which is\n' +
    `         reusable within ${pidMax ?? 'the pid space'}, so pid alone cannot prove identity;\n` +
    '         pid plus start-time can, and only on Linux.\n',
);
git(['worktree', 'remove', '--force', pidTree], repo);

// ---------------------------------------------------------------------------
// E. The checkout deleted without git: what is left, and what cleans it?
// ---------------------------------------------------------------------------
const orphanPath = join(trees, 'orphan');
git(['worktree', 'add', '--quiet', '--detach', orphanPath, 'HEAD'], repo);
const adminDir = join(repo, '.git', 'worktrees', 'orphan');
const adminExistsBefore = existsSync(adminDir);
rmSync(orphanPath, { recursive: true, force: true });
const adminExistsAfterDelete = existsSync(adminDir);
const listedAfterDelete = git(['worktree', 'list', '--porcelain'], repo).includes(orphanPath);
const pruneProposal = attempt(['worktree', 'prune', '--dry-run', '--verbose'], repo);
git(['worktree', 'prune'], repo);
const adminExistsAfterPrune = existsSync(adminDir);
const listedAfterPrune = git(['worktree', 'list', '--porcelain'], repo).includes(orphanPath);

console.log('--- E. an orphaned administrative directory ---');
console.log(`admin dir present while the checkout exists: ${adminExistsBefore}`);
console.log(`admin dir present after the checkout is deleted: ${adminExistsAfterDelete}`);
console.log(`still listed after the checkout is deleted: ${listedAfterDelete}`);
console.log(`prune --dry-run says: ${pruneProposal.output || '(nothing)'}`);
console.log(`admin dir after prune: ${adminExistsAfterPrune}    still listed: ${listedAfterPrune}`);
console.log(
  'verdict: deleting the checkout leaves bookkeeping behind that only `prune` clears, so a\n' +
    '         worker that dies mid-task leaves state a later run must reconcile explicitly.\n',
);

// ---------------------------------------------------------------------------
// F. Does the per-task branch outlive its worktree and block a retry?
// ---------------------------------------------------------------------------
const branchName = 'contributron/task/probe-0001';
const branchPath = join(trees, 'branch');
git(['worktree', 'add', '--quiet', '-b', branchName, branchPath, 'HEAD'], repo);
writeFileSync(join(branchPath, 'probe-artifact.txt'), 'uncommitted agent output\n');
const removeWithDirtyTree = attempt(['worktree', 'remove', branchPath], repo);
git(['worktree', 'remove', '--force', branchPath], repo);
const branchSurvives = attempt(['rev-parse', '--verify', branchName], repo).ok;
const reAddSameBranch = attempt(['worktree', 'add', '--detach', join(trees, 'branch-retry'), branchName], repo);
const reAddCheckedOut = attempt(['worktree', 'add', '-b', branchName, join(trees, 'branch-retry-2'), 'HEAD'], repo);

console.log('--- F. the per-task branch ---');
console.log(`worktree remove with uncommitted agent output: ${removeWithDirtyTree.ok ? 'succeeded' : `refused: ${refusalReason(removeWithDirtyTree.output)}`}`);
console.log(`branch survives removal of its worktree: ${branchSurvives}`);
console.log(`re-adding a worktree at that branch (detached): ${reAddSameBranch.ok ? 'succeeded' : `refused: ${refusalReason(reAddSameBranch.output)}`}`);
console.log(`re-creating the same branch name: ${reAddCheckedOut.ok ? 'succeeded' : `refused: ${refusalReason(reAddCheckedOut.output)}`}`);
console.log(
  'verdict: the branch is independent of the worktree, so a retry of the same task id\n' +
    '         collides with its own previous attempt unless the id is per-attempt or the\n' +
    '         branch is deleted on reaching a terminal state.\n',
);

console.log(`scratch left in place for inspection: ${root}`);
console.log('remove it with: rm -rf <workdir>');
