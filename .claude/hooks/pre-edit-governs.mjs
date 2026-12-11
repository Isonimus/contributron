#!/usr/bin/env node
// PreToolUse delivery: before the first edit to a file an in-force decision governs, deny
// once and name the decisions to read (stele:ADR-0030). The retry always passes.
//
// It is delivery, not a gate, and not enforcement. It reads nothing of the edit and cannot
// block the same edit twice, so its only effect is order: read, then write. Deleting this
// file weakens no invariant; the git hook and CI enforce exactly what they did before
// (stele:ADR-0027).
//
// Why a deny, measured 2026-11-09 against Claude Code 2.1.236 (stele:ADR-0030): context
// added by `additionalContext` arrives with the tool result, after the write, and 9 of 9
// violating writes landed; a deny blocked the write and the model read the decision and
// retried compliantly 9 of 9. Exit 2 also worked, but tells the model its hook broke.
//
// Wire it with project-scope `.claude/settings.json` entries:
//
//   "PreToolUse":   [{ "matcher": "Edit|Write|NotebookEdit", "hooks": [{ "type": "command",
//     "command": "node \"$CLAUDE_PROJECT_DIR/.claude/hooks/pre-edit-governs.mjs\"" }] }]
//   "SessionStart": [{ "matcher": "compact|clear", "hooks": [{ "type": "command",
//     "command": "node \"$CLAUDE_PROJECT_DIR/.claude/hooks/pre-edit-governs.mjs\"" }] }]
//
// One file handles both events because both own one store: the PreToolUse half writes the
// delivered set and the SessionStart half clears it, and splitting them would put the
// store's layout in two places.

import { existsSync, mkdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { isAbsolute, join, relative, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

import { governingDecisions } from '../../scripts/lint-docs.mjs';

/**
 * Byte ceiling on one deny's reason (stele:ADR-0030 decision 6): about eight boxel
 * decisions at p90 title length, 87 bytes. Past it the reason names the count and the
 * query rather than growing, because a reason that lists thirty decisions is one nobody
 * reads, and ADR bodies (about 10 KB each in boxel) are never inlined at all.
 */
export const REASON_CAP_BYTES = 1024;

/** Where delivered sets live: per machine and per session, so outside the repo, where a
 *  file would need a `.gitignore` entry in every repo running the layer. */
export const DEFAULT_STORE = join(tmpdir(), 'stele-governs');

/** The context that has read nothing yet when the payload names no subagent. Measured
 *  2026-12-10: the main thread's payload carries no `agent_id`, a subagent's does. */
const MAIN_CONTEXT = 'main';

/** Session and agent ids come from the client, and decision ids from records a cloned repo
 *  wrote; all three become path segments, so anything else is refused rather than built into
 *  a path. Measured client ids are a UUID and 17 hex digits; record ids are four digits. */
const SAFE_SEGMENT = /^[A-Za-z0-9-]+$/;

/** `SessionStart` sources after which the context no longer holds what it read. A resume
 *  is not one: the resumed context still holds its transcript. */
const CLEARING_SOURCES = ['compact', 'clear'];

const ALLOW = Object.freeze({ exitCode: 0, stdout: '', stderr: '' });

/** Exit 1 with stderr is the non-blocking error: the operator sees it and the tool runs.
 *  Taken whenever the delivered set cannot be kept, since a deny that cannot be recorded
 *  would repeat on every retry forever (stele:ADR-0030 decision 6). */
const cannotRecord = (why) => ({
  exitCode: 1,
  stdout: '',
  stderr: `pre-edit-governs: edit allowed without delivering its decisions: ${why}\n`,
});

/**
 * The directory holding one context's delivered set, or null when an id is unsafe.
 *
 * Keyed by session and context, not session alone: a subagent's hook sees its parent's
 * `session_id` (measured 2026-12-10), so a session key would let a subagent that never read
 * a decision edit past it on its parent's delivery, which is the stele:ADR-0030 incident moved
 * one level down.
 */
function contextDir(payload, store) {
  const session = payload?.session_id;
  const context = payload?.agent_id ?? MAIN_CONTEXT;
  if (typeof session !== 'string' || !SAFE_SEGMENT.test(session)) return null;
  if (typeof context !== 'string' || !SAFE_SEGMENT.test(context)) return null;
  return join(store, session, context);
}

/** One shell word for any path, so the command the overflow notice names runs as written
 *  when the path holds a space or a quote. */
const shellQuoted = (text) => `'${text.replaceAll("'", "'\\''")}'`;

/** The reason text, capped at REASON_CAP_BYTES. Each decision is one line of id, title and
 *  path; the notice that replaces the overflow names the query that lists them all. */
export function denyReason(decisions, rootRelative) {
  const head = `${rootRelative} is governed by ${decisions.length} decision(s) not yet read in this `
    + 'context. Read each file below before editing it, then retry the edit; the retry is allowed.';
  const lines = decisions.map((d) => `- ADR-${d.id} "${d.title}" (${d.path})`);
  const notice = (omitted) => `\n- and ${omitted} more: \`node scripts/lint-docs.mjs --governing ${shellQuoted(rootRelative)}\``;
  const bytes = (kept) => Buffer.byteLength(`${head}\n${lines.slice(0, kept).join('\n')}`)
    + (kept < lines.length ? Buffer.byteLength(notice(lines.length - kept)) : 0);

  let kept = lines.length;
  while (kept > 0 && bytes(kept) > REASON_CAP_BYTES) kept--;
  return `${head}\n${lines.slice(0, kept).join('\n')}${kept < lines.length ? notice(lines.length - kept) : ''}`;
}

/** The edit's target. `NotebookEdit` names it `notebook_path`; the others `file_path`. */
const targetOf = (payload) => payload?.tool_input?.file_path ?? payload?.tool_input?.notebook_path;

function preToolUse(payload, root, store) {
  const target = targetOf(payload);
  // Only an absolute path says where the file is; the edit tools require one. Anything
  // else, or a file outside the repo, is not something a decision here can govern.
  if (typeof target !== 'string' || !isAbsolute(target)) return ALLOW;
  const rootRelative = relative(root, target);
  // Climbing is a whole first segment: `..env` is a file in the root, not a way out of it.
  if (rootRelative === '' || rootRelative.split(sep)[0] === '..' || isAbsolute(rootRelative)) return ALLOW;

  const decisions = governingDecisions(root, rootRelative);
  if (decisions.length === 0) return ALLOW;

  const dir = contextDir(payload, store);
  if (dir === null) return cannotRecord('the hook payload carries no usable session or agent id');
  const unsafe = decisions.find((d) => !SAFE_SEGMENT.test(d.id));
  if (unsafe) return cannotRecord(`${unsafe.path} has an id unusable as a file name: ${JSON.stringify(unsafe.id)}`);

  const undelivered = decisions.filter((d) => !existsSync(join(dir, d.id)));
  if (undelivered.length === 0) return ALLOW;

  // Recorded before denying, so the retry passes. An empty marker per decision because
  // creating a file is atomic, so two parallel edits cannot corrupt the set. Recording at
  // deny time has a known hole: a second edit in the same parallel batch sees the marker and
  // passes before the first deny was read. Closing it means recording delivery when the
  // decision is read instead, which changes stele:ADR-0030 decision 6 (LEDGER.md).
  try {
    mkdirSync(dir, { recursive: true });
    for (const d of undelivered) writeFileSync(join(dir, d.id), '');
  } catch (cause) {
    return cannotRecord(`cannot write the delivered set at ${dir}: ${cause.message}`);
  }

  return {
    exitCode: 0,
    stdout: JSON.stringify({
      hookSpecificOutput: {
        hookEventName: 'PreToolUse',
        permissionDecision: 'deny',
        permissionDecisionReason: denyReason(undelivered, rootRelative),
      },
    }),
    stderr: '',
  };
}

/** Drops the compacted or cleared context's record, and only that one: a parent's
 *  compaction leaves a subagent's context, and what it read, intact. Prints nothing,
 *  because `SessionStart` stdout is injected into the model's context. */
function sessionStart(payload, store) {
  if (!CLEARING_SOURCES.includes(payload?.source)) return ALLOW;
  const dir = contextDir(payload, store);
  if (dir === null) return cannotRecord('the hook payload carries no usable session or agent id');
  try {
    rmSync(dir, { recursive: true, force: true });
  } catch (cause) {
    return cannotRecord(`cannot clear the delivered set at ${dir}: ${cause.message}`);
  }
  return ALLOW;
}

/**
 * What to do about one hook payload, as `{ exitCode, stdout, stderr }`.
 *
 * Separated from stdin and `process.exit` so it is testable against scratch repos and a
 * scratch store, like `post-tool-lint.mjs`.
 */
export function evaluate({ payload, root, store = DEFAULT_STORE }) {
  switch (payload?.hook_event_name) {
    case 'PreToolUse': return preToolUse(payload, root, store);
    case 'SessionStart': return sessionStart(payload, store);
    default: throw new Error(`unexpected hook event ${JSON.stringify(payload?.hook_event_name)}`);
  }
}

/** The repo root, from the hook contract, as `post-tool-lint.mjs` reads it. */
function projectRoot(payload) {
  const root = process.env.CLAUDE_PROJECT_DIR || payload?.cwd;
  if (!root) throw new Error('neither CLAUDE_PROJECT_DIR nor a `cwd` in the hook payload');
  return root;
}

function main() {
  if (process.stdin.isTTY) {
    console.error('pre-edit-governs: expects a PreToolUse or SessionStart hook payload on stdin.');
    return 1;
  }
  let result;
  try {
    const payload = JSON.parse(readFileSync(0, 'utf8'));
    result = evaluate({ payload, root: projectRoot(payload) });
  } catch (cause) {
    // Exit 1, never 2: a fault here is ours or the client's, and a blocking exit would turn
    // it into a refused edit the model is told to work around.
    console.error(`pre-edit-governs: ${cause.message}`);
    return 1;
  }
  if (result.stdout) process.stdout.write(result.stdout);
  if (result.stderr) process.stderr.write(result.stderr);
  return result.exitCode;
}

// realpath, not a string compare on argv[1]: through a symlink the naive form silently
// does nothing (stele:ADR-0015).
if (process.argv[1] && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  process.exit(main());
}
