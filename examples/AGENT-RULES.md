# Knowledge base `wb`: rules for agents

Paste this block into `CLAUDE.md`, `AGENTS.md` or your agent's instruction file and adjust the vault path.

## Knowledge base `wb` (vault `<path to vault>`)

Notes are Markdown files in the vault: `Projects/<Project>/00 Overview.md` (current status + open
points, max. 30–40 lines for status+open), topic notes (`type: topic`, timeless knowledge),
`Sources/Web/` (web sources), and `Journal/YYYY-MM.md`. Read with `wb`, not with glob, grep or
whole-file reads over the vault (exception: read *one* note file right before editing it).

### Look up first (every task except small talk; max. 5 read commands)

1. `wb context --cwd <working folder>` or `wb context <Project>`; then at most 3 matching topic
   notes with `wb read "<address>"` (supports batch reading multiple addresses under one `--budget`).
2. Targeted: `wb search <2–4 terms> [-p <Project>] --prefix Projects/ [-k open|state|decisions|lessons|evidence|sources|paths]`
   (supports `"phrases"`, `-negation`, `tag:`, `since:`/`until:`), then at most 3 hits with `wb read "<address>"`.
   `wb search` hides `superseded` notes/projects by default (`--all` for history) and flags `[FLAGGED-STALE]` / aging hits.
   Also use `wb links`, `wb related`, `wb recent --since 7d`, and `wb handoff` (or connect natively via `wb mcp`).
3. **Trust & Mark-Only rule:** Notes are hints, not proof — verify against current files/logs before
   acting. If you hit a demonstrably wrong old fact mid-task, do **not** rewrite the note inline;
   run `wb flag "<note>" --stale --reason "<why>"` (or `--superseded`) and continue.

### Document afterwards (3-question Write Gate)

Only write a finding to a note if it passes both filters:
1. **Repeat test:** Would a fresh agent in 4 weeks lose > 10 minutes or hit the same trap without
   this note? (No → no note, at most one `wb log` line.)
2. **Code-truth test:** Is the fact already readable in one command from code, Git log, or config?
   (Yes → do not duplicate it in the vault; at most a path reference in `00 Overview.md`.)
3. **Routing (State vs. Knowledge):**
   - *Current status / open task:* `00 Overview.md` only, via in-place replace (delete obsolete
     state and completed items; prefix top-level bullets with `[YYYY-MM-DD]`).
   - *Decision / dead end / environment quirk:* update an existing topic note (listed by
     `wb context`) or create one with `wb new "<Title>" -p <Project> -s active`. Tag short-lived
     notes with `volatility: high`.
- **No greenwashing:** Only bump `checked_on: YYYY-MM-DD` when the whole note was verified — not on
  partial edits. No secrets or tokens.
- **Finish:** `wb log -n "<note address>" "<one sentence: what, where, result>"` (selectively commits
  only that note + journal if the vault is a Git repo). After `wb new` or `wb mv`, run `wb check`.
- **Hygiene skill:** Use `skills/wb-hygiene/SKILL.md` (and `scripts/wb-hygiene.ps1`) for periodic
  audits, resolving flagged notes, and auto-pausing inactive projects.

Exit codes: 0 ok, 1 nothing found, 2 wrong call or ambiguous, 3 vault/index not reachable, 4 read-only.
