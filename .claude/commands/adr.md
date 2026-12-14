---
description: Scaffold a new Architecture Decision Record with frontmatter pre-filled
argument-hint: <short title of the decision>
---

Create a new ADR recording a decision that later work must obey — a mechanism, data
format, or boundary. An ADR asserts *"on date X we chose Y because Z"*: a historical
claim that stays true forever (stele:ADR-0001). If you are recording a **feature work-unit**
rather than a durable decision, use `/slice` instead.

Steps:

1. Compute the next free id: the highest ordinal across **both** `adr/` and `slices/` plus
   one, zero-padded to four digits. ADRs and slices share one id space — rule 2 fails on a
   duplicate id whichever directory it sits in. Do not reuse or renumber.
2. Choose the `type`: `architecture` for a durable decision, `slice` for a feature unit,
   `batch` only if it genuinely bundles several unrelated decisions that cannot map 1:1.
3. Write `adr/NNNN-<kebab-title>.md` opening with the stele:ADR-0002 frontmatter block:

   ```
   ---
   id: 'NNNN'
   title: "<title>"
   type: architecture
   status: accepted
   date: <today, YYYY-MM-DD>
   supersedes: []
   superseded_by: []
   governs:
     - <glob of a file this decision governs>
   ---
   ```

   `governs:` is optional and names the files the decision governs (stele:ADR-0030). An edit
   to a matching file is told to read the decision first, which is the point: a decision
   nobody opens at the moment of change is obeyed only by whoever remembers it. Leave it
   out, or write `governs: []`, for a decision that governs no file.

   - Each entry is a glob relative to the repo root, matched by Node's `path.matchesGlob`:
     `*` stays inside one directory, `**` crosses any number of them.
   - One glob per line. No braces or commas: write `src/a/**` and `src/b/**` as two entries.
   - Every glob must match a tracked file. The pre-commit hook fails the commit on one that
     matches nothing, since a dead glob delivers the decision to no edit and says nothing.
   - To draft the list, stage the files that implement the decision and run
     `node scripts/seed-governs.mjs --staged`, then widen each path to a glob or trim it. A
     list nobody edits governs only what this commit touched, never a file written later.

4. Body sections: `## Context` (the forces and the observed problem — cite data, not
   estimates), `## Decision`, `## Consequences`.
5. If this decision **supersedes** an existing ADR: add its id to this ADR's `supersedes`,
   set the old ADR's `status: superseded` and add this id to its `superseded_by`, and in
   the body state *why the old reasoning was wrong* — that record is the point. Both
   directions must match or rule 4 fails. Never edit the old ADR's prose body; only its
   status/supersession fields may change.
6. If the decision defers something, record it as one line in `LEDGER.md` citing this ADR.
   Do not track it anywhere else.
7. Regenerate the index (`node scripts/build-index.mjs`) and run the linter
   (`node scripts/lint-docs.mjs`); both must be green before you are done.

Title argument: $ARGUMENTS
