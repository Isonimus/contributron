#!/usr/bin/env node
// Enforces the single-writer half of standing invariant 13 (ADR-0026): a task's state column
// is written at exactly one site, the guarded compare-and-swap in the store.
//
// A test cannot check this. A test exercises the code that runs; the risk here is a *second*
// writer being added, and the most plausible one is a bulk
// `UPDATE tasks SET state = 'lost' WHERE state = 'running'` in startup reconciliation, which
// reads as an obvious simplification of a loop of single-row updates. It cannot name a
// per-row expected attempt and it cannot write the matching task_transitions row in the same
// transaction, so it reintroduces the ABA defect ADR-0026 was written to close. The thing to
// assert is therefore the absence of a second site, which is a question about the corpus
// rather than about behaviour.
//
// Zero dependencies by design, as with scripts/lint-docs.mjs and scripts/lint-secrets.mjs.
//
// Two ways of finding the Rust files, and which one runs is not a detail. Given a git
// repository it scans the tracked corpus, so an untracked scratch file neither greens nor
// reds a local run; the consequence is that a brand new file is invisible until it is at
// least `git add -N`ed. Given a directory that is not a repository it walks it instead, which
// is what the pre-commit hook uses: the hook extracts the commit's own tree into a temp
// directory and checks *that*, because reading the working tree passes on a state no commit
// will ever contain (stele:ADR-0018). Staging a second writer and then fixing it without
// staging the fix is exactly the case that would otherwise green a red commit.
//
//   node scripts/lint-task-state-writer.mjs [repo-root]      (default: cwd)
//
// Exit 1 on any finding.
//
// Negative half, run on 2026-11-25 before this script was wired: appending
// `const BULK: &str = "UPDATE tasks SET state = ?1 WHERE state = ?2";` to
// crates/worker/src/reconcile.rs made the script exit 1, naming that file and line and
// pointing at EventStore::transition_task. Removing the line returned the run to exit 0. A
// check whose failure path has never run is an assumption, not a check.
//
// The staged-versus-working-tree half was reproduced the same day: with that statement staged
// and the working copy clean, a run against the working tree exited 0 while a run against the
// extracted commit tree exited 1 naming it. That is why the hook hands this script the
// extracted tree and not `$root`.

import { readFileSync, readdirSync, statSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { join, resolve, relative, sep } from 'node:path';

const root = resolve(process.argv[2] ?? process.cwd());

// The one site permitted to write the column, as a repository-relative path.
const SOLE_WRITER = 'crates/store/src/lib.rs';

// `UPDATE tasks ... SET ... state` and `INSERT OR REPLACE INTO tasks`, across newlines,
// because the statements in this codebase are written as multi-line string literals. The
// window is bounded so that an `UPDATE tasks` and an unrelated `state` hundreds of lines
// apart are not read as one statement.
const WRITER_PATTERNS = [
  {
    name: 'UPDATE of the tasks state column',
    re: /UPDATE\s+tasks\b[\s\S]{0,600}?\bstate\s*=/g,
  },
  {
    name: 'INSERT OR REPLACE into tasks, which rewrites state without a guard',
    re: /INSERT\s+OR\s+(REPLACE|IGNORE)\s+INTO\s+tasks\b/g,
  },
];

// Directories that never hold reviewable source: build output and dependencies. Walking
// them would be slow and would read vendored code this invariant does not govern.
const SKIPPED_DIRECTORIES = new Set(['.git', 'target', 'node_modules']);

function rustFilesByWalking(directory, found = []) {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      if (!SKIPPED_DIRECTORIES.has(entry.name)) {
        rustFilesByWalking(join(directory, entry.name), found);
      }
    } else if (entry.name.endsWith('.rs')) {
      found.push(relative(root, join(directory, entry.name)).split(sep).join('/'));
    }
  }
  return found;
}

function rustFiles() {
  try {
    const listing = execFileSync('git', ['-C', root, 'ls-files', '-z', '*.rs'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    });
    return listing.split('\0').filter((entry) => entry.length > 0);
  } catch {
    // Not a git repository: the extracted commit tree the hook checks. Walk it.
    return rustFilesByWalking(root);
  }
}

function lineOf(text, index) {
  let line = 1;
  for (let at = 0; at < index; at += 1) {
    if (text[at] === '\n') line += 1;
  }
  return line;
}

const findings = [];
const writers = [];

for (const file of rustFiles()) {
  let source;
  try {
    source = readFileSync(join(root, file), 'utf8');
  } catch (error) {
    findings.push(`cannot read ${file}: ${error.message}`);
    continue;
  }
  for (const pattern of WRITER_PATTERNS) {
    pattern.re.lastIndex = 0;
    let match = pattern.re.exec(source);
    while (match !== null) {
      writers.push({
        file,
        line: lineOf(source, match.index),
        what: pattern.name,
      });
      match = pattern.re.exec(source);
    }
  }
}

for (const writer of writers) {
  if (writer.file !== SOLE_WRITER) {
    findings.push(
      `${writer.file}:${writer.line}: ${writer.what}. Standing invariant 13 (ADR-0026) ` +
        `allows one writer of tasks.state, the guarded compare-and-swap in ${SOLE_WRITER}. ` +
        `Call EventStore::transition_task once per row instead.`,
    );
  }
}

if (writers.length === 0) {
  findings.push(
    `no writer of tasks.state found at all. ${SOLE_WRITER} is supposed to hold the guarded ` +
      `update; if it moved, this script moves with it rather than being deleted. A run over ` +
      `a tree that does not contain the store crate reports this rather than passing ` +
      `vacuously, which is the right diagnosis: a check that silently approves an empty ` +
      `corpus is the hazard, not the file being absent.`,
  );
}

const inSoleWriter = writers.filter((writer) => writer.file === SOLE_WRITER).length;
if (inSoleWriter > 1) {
  findings.push(
    `${SOLE_WRITER} holds ${inSoleWriter} writers of tasks.state. ADR-0026 says the state ` +
      `changes through one guarded statement; a second one inside the store is still a ` +
      `second writer.`,
  );
}

if (findings.length > 0) {
  for (const finding of findings) {
    console.error(`lint-task-state-writer: ${finding}`);
  }
  console.error(`\n${findings.length} finding(s)`);
  process.exit(1);
}

console.log(
  `lint-task-state-writer: ok (one writer of tasks.state, in ${SOLE_WRITER})`,
);
