<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="docs/img/hero-light.png">
    <img src="docs/img/hero-dark.png" alt="wb, memory for coding agents: one section, not the whole file. 46 % fewer tokens, 28 of 28 answers found, 16 native wb mcp tools.">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/Nfinds/wissensdatenbank/actions/workflows/ci.yml"><img src="https://github.com/Nfinds/wissensdatenbank/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/tested_on-Windows_%C2%B7_Linux-0B0B0C" alt="Tested on Windows and Linux">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-0B0B0C" alt="MIT license"></a>
</p>

**wb** is local memory for coding agents: a folder of plain Markdown notes and one ~7 MB Rust binary
that finds the exact section answering the question — priced in tokens, via CLI or native `wb mcp`.

- **One section, priced.** Every hit says `~30t`; `--budget` is a hard cap, and batch `wb read` packs multiple sections into one call.
- **Hybrid lexical search &amp; graph.** Exact `"phrases"`, negation (`-term`), code tokens (`C#`, `C++`, `.NET`), DE↔EN synonyms, German compounds, typo recovery, plus `links`, `graph`, `related`, and `recent`.
- **CLI or native MCP (`wb mcp`).** 16 stdio JSON-RPC tools with zero extra dependencies, zero network crates, and no daemon or vector DB.
- **Plain files, guarded writes.** Atomic `wb patch`/`wb fm` with unified `--dry-run` diffs, a 44-pattern pre-write secret gate, and selective Git commits inside `.wb-lock`.

## Get started

```bash
git clone https://github.com/Nfinds/wissensdatenbank && cd wissensdatenbank
cargo install --path crates/wb-cli            # Rust 1.91 or newer
cp -a examples/vault ~/notes && cd ~/notes && wb sync --init
wb context Example                            # where your agent starts
```

Then paste [`examples/AGENT-RULES.md`](examples/AGENT-RULES.md) into your agent's `CLAUDE.md` or
`AGENTS.md` — or connect `wb mcp` directly to Claude Code, Codex, Cursor, or Antigravity (config
below). Tested on Windows and Linux; some CLI hints are in German for now.

## Finds more, costs less

| Tokens until the answer | |
|---|---:|
| **`wb search` + `wb read`** | **1,016** |
| `ripgrep`, files ranked by matched terms | 1,896 |
| Glob, grep, read whole files | 2,737 |

28 questions on a vault of over 1,000 notes, held back during development. `wb` had the answer in
its top 3 for all 28 (`ripgrep` 26, glob and grep 7).

<details>
<summary><b>Native MCP server (<code>wb mcp</code>)</b></summary>

`wb mcp` runs a synchronous, zero-dependency UTF-8 JSON-RPC 2.0 stdio server directly from the
single `wb` binary (no network crates, per-request `ReadView` scoping so WAL checkpoints never
stall, automatic pre-read sync in ~2–3 ms).

```json
{
  "mcpServers": {
    "wb": {
      "command": "wb",
      "args": ["mcp", "--vault", "/path/to/notes"]
    }
  }
}
```

- **Read tools (10):** `wb_context`, `wb_search`, `wb_read` (batch `addresses`), `wb_links`, `wb_graph`, `wb_related`, `wb_recent`, `wb_list`, `wb_check`, `wb_handoff`
- **Write tools (6, omitted &amp; blocked under `--read-only`):** `wb_new`, `wb_log`, `wb_flag`, `wb_patch`, `wb_fm`, `wb_mv` — all protected by `.wb-lock` and the pre-write secret gate
- **Resources:** active project overviews (`wb://Projects/<Project>/00 Overview.md`) with strict path-traversal containment

</details>

<details>
<summary><b>Commands</b></summary>

| Command | What it does |
|---|---|
| `wb context` | Project briefing (status, open items, topics, findings, recent journal) with `--topics-offset`/`--topics-limit` |
| `wb search` | Dual-table BM25F + RRF + MMR search with `"phrases"`, `-negation`, `AND`/`OR`, `title:`/`tag:`/`since:`/`until:` filters, code tokens, DE↔EN synonyms, compounds &amp; OSA typo fix |
| `wb read` | Read one or multiple notes/sections (`Note#1,2`, `--tail N`, `--outline`, `--part`, `--lines`), sharing one hard `--budget` |
| `wb links`, `wb graph`, `wb related` | Backlinks with context lines (`--in`/`--out`/`--depth 1..3`), unlinked mentions (`--unlinked`), PageRank hubs, islands, shortest paths, and TF-IDF + co-citation similarity |
| `wb recent`, `wb list` | Chronological activity feed (`--since 7d`, alias `wb journal`) and filter-only note listing (`--tag`, `--flagged`, `--stale`, alias `wb ls`) |
| `wb handoff` | One-command session briefing (state, open items, findings, dirty Git files, recent journal) for handing off between agents |
| `wb new`, `wb patch`, `wb fm` | Atomic locked note creation (`--body`/`--stdin`, `--volatility`, `--tag`), section/string patching (`--expect-hash`, `--dry-run` diffs), and lossless frontmatter edits — all guarded by the 44-pattern secret gate |
| `wb log`, `wb mv`, `wb flag` | Concurrent-safe journal logging (repeatable `-n`, `--agent`), link-rewriting moves (`--dry-run`, wikilinks + relative `.md` links), and non-destructive `--stale`/`--superseded --replaced-by` flagging |
| `wb check` | Dead links &amp; broken `#heading` anchors, frontmatter, stale/flagged/expired notes, orphans, secrets, plus `--rule`, `--severity`, `--duplicates` (SimHash + Jaccard), and `--deep` |
| `wb mcp` | Native stdio MCP server exposing all read/write commands and `wb://` resources |
| `wb sync` | Incremental SQLite WAL index sync (runs automatically before every read) |
| `wb ui`, `wb stats` | Interactive 6-view terminal UI and configurable project statistics (`--all`, `--sort`, `--status`, `--findings-only`) |

Every read command enforces `--budget <tokens>` as a hard cap and emits executable `more:` lines
for anything cut off. Global `--format <agent|json|json-utf8|jsonl|paths|human>` lets scripts pick
ASCII `--json` (safe on Windows PowerShell 5.1), UTF-8 JSON, JSONL, or bare paths. Output format,
budgets and exit codes: [`docs/AGENT-GUIDE.md`](docs/AGENT-GUIDE.md).

</details>

<details>
<summary><b>Terminal UI</b></summary>

`wb ui` shows where your knowledge lives, what is active, what needs triage, and what changed
recently. Keyboard only, 6 views: **1 Overview**, **2 Project**, **3 Search** (`Ctrl-S` status
filter), **4 Graph**, **5 Findings** (severity-sorted with jump-to-line), and **6 Journal**.

<p align="center"><img src="docs/img/ui-overview.png" width="880" alt="Overview: five projects with twelve weeks of activity, size, age and open points, and a heatmap of 26 weeks"></p>
<p align="center">
  <img src="docs/img/ui-search.png" width="49%" alt="Search with a live preview and token prices">
  <img src="docs/img/ui-reader.png" width="49%" alt="Reader with an outline and token prices per section">
</p>

The screenshots show [`docs/demo-vault`](docs/demo-vault), a vault with invented projects.

</details>

<details>
<summary><b>Why not grep, one big CLAUDE.md or a memory server?</b></summary>

`grep` finds the right file, then the agent pays for all of it: 154 tokens for a 29-token answer in
the demo vault. One big `CLAUDE.md` is loaded on every turn and grows until nobody reads it. A
hosted or vector memory server adds an extra process, database, or cloud account. `wb` returns one
section (or serves 16 MCP tools straight over stdio from one binary), needs none of that, and
`ripgrep` stays just as good when you already know a rare identifier.

</details>

<details>
<summary><b>Vault layout and hygiene</b></summary>

```
Projects/<Project>/00 Overview.md   the map: status, open points, list of topics
Projects/<Project>/<Topic>.md       one note per subsystem, decision or investigation
Sources/Web/<Source>.md             web sources
Journal/YYYY-MM.md                  one line per change (virtual ## YYYY-MM-DD sections)
```

Each note starts with `type` (`overview`, `topic`, `source`), `status` (`active`, `paused`, `done`,
`superseded`), and `checked_on`, plus optional `volatility` (`low`/`normal`/`high`), `expires_on`,
`tags`, `aliases`, and `pinned`. Headings (`Status`, `Open`, `Decisions`, `Dead ends`, `Tests`,
`Sources`) are recognised in English and German. The SQLite WAL index in `.wb/` is derived: delete
it and `wb sync --full` rebuilds it.

To keep a vault from rotting, agents mark outdated facts non-destructively with `wb flag` (without
overwriting `state:`), `wb search`/`read`/`context` surface `[FLAGGED-STALE]` and `[SUPERSEDED]`
badges end-to-end, and `wb check --duplicates` / `--deep` surfaces drift. An optional agent skill
and script live in [`skills/wb-hygiene`](skills/wb-hygiene/SKILL.md) and
[`scripts/wb-hygiene.ps1`](scripts/wb-hygiene.ps1).

</details>

<details>
<summary><b>Design decisions, third-party crates and limits</b></summary>

- **Files are the truth, the index is derived.** SQLite FTS5 with WAL (Schema v4) stores unbiased
  dual-table full text (`note_fts` + `sec_fts` with separate `body_exact`/`body_stems`), trigrams,
  tags, heading breadcrumbs, link graph + context lines, and journal entries.
- **CommonMark AST &amp; guarded writes.** `pulldown-cmark` parses fenced and 4-space indented code
  blocks, `# C#` headings, and relative `.md` links cleanly. All 6 write commands share `.wb-lock`,
  pre-write secret scanning (`aho-corasick`), unified diffs (`similar`), and selective Git commits.
- **Deterministic &amp; offline.** Same vault state gives byte-identical output. Zero network crates,
  zero copyleft dependencies; permissive crate notices live in
  [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).
- **Lexical by default.** `wb` bridges common DE↔EN terms, German compounds, and typos without an
  LLM or embedding weights; paraphrases with no shared concepts still benefit from filters (`-p`,
  `--tag`, `wb related`).
- Copy a vault preserving timestamps (`cp -a`, `robocopy /COPY:DAT`). On Linux and macOS local time
  falls back to UTC around midnight; CI tests Windows and Linux.

Build and test with `cargo test --workspace`. Every image here is rebuilt from source with
`docs/screenshots.ps1`; the sculptural icon comes from `docs/brand/vectorize.py`.

</details>

<p align="center"><img src="docs/brand/elephant.svg" width="76" alt="The wb elephant, holding up one emerald section"><br>MIT</p>
