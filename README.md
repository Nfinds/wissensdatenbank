<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="docs/img/hero-light.png">
    <img src="docs/img/hero-dark.png" alt="wb, memory for coding agents: one section, not the whole file. 46 % fewer tokens, 28 of 28 answers found.">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/Nfinds/wissensdatenbank/actions/workflows/ci.yml"><img src="https://github.com/Nfinds/wissensdatenbank/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/tested_on-Windows_%C2%B7_Linux-0B0B0C" alt="Tested on Windows and Linux">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-0B0B0C" alt="MIT license"></a>
</p>

**wb** is memory for coding agents: a folder of Markdown notes and one small binary that finds the
section answering the question, with its price in tokens.

- **One section, priced.** Every hit says `~30t`; `--budget` is a hard cap.
- **No server, no account.** Any agent that can run a shell command can use it.
- **Plain files.** Edit, sync and version your notes like any Markdown.

## Get started

```bash
git clone https://github.com/Nfinds/wissensdatenbank && cd wissensdatenbank
cargo install --path crates/wb-cli            # Rust 1.91 or newer
cp -a examples/vault ~/notes && cd ~/notes && wb sync --init
wb context Example                            # where your agent starts
```

Then paste [`examples/AGENT-RULES.md`](examples/AGENT-RULES.md) into your agent's `CLAUDE.md` or
`AGENTS.md`. Tested on Windows and Linux; messages are in German for now.

## Finds more, costs less

| Tokens until the answer | |
|---|---:|
| **`wb search` + `wb read`** | **1,016** |
| `ripgrep`, files ranked by matched terms | 1,896 |
| Glob, grep, read whole files | 2,737 |

28 questions on a vault of over 1,000 notes, held back during development. `wb` had the answer in
its top 3 for all 28 (ripgrep 26, glob and grep 7).

<details>
<summary><b>Commands</b></summary>

| Command | What it does |
|---|---|
| `wb context` | Entry point: one project at a glance, or the list of all projects |
| `wb search` | Search by section, in German and English, tolerant of typos, umlauts and compounds. Hides `superseded` notes (`--all` for history) and tags aging hits |
| `wb read` | Read one note, one section or a line range, never more than the budget |
| `wb new` | Create a note with valid frontmatter and link it in the project overview. Never overwrites |
| `wb log` | Append one line to the journal, safe with several agents at once (commits note and journal when the vault is a Git repo) |
| `wb mv` | Rename or move a note and rewrite every link that points to it |
| `wb flag` | Mark a note `--stale` or `--superseded` (or `--clear`) without rewriting it mid-task |
| `wb check` | Find dead links, broken frontmatter, stale or flagged notes, orphans, oversized notes and suspected secrets |
| `wb sync` | Bring the index up to date. Runs by itself before every read |
| `wb ui`, `wb stats` | The terminal views for people |

Every read command takes `--budget <tokens>` as a hard limit. Whatever is cut off is named by a
`more:` line with the exact command that continues. `--json` gives the same fields for parsers.
`wb` finds your vault through `--vault`, `WB_VAULT`, a [config file](examples/config.toml), or the
nearest folder with a `.wb/` index. Output format, budgets and exit codes:
[`docs/AGENT-GUIDE.md`](docs/AGENT-GUIDE.md).

</details>

<details>
<summary><b>Terminal UI</b></summary>

`wb ui` shows where your knowledge lives, what is active and what is going stale. Keyboard only.

<p align="center"><img src="docs/img/ui-overview.png" width="880" alt="Overview: five projects with twelve weeks of activity, size, age and open points, and a heatmap of 26 weeks"></p>
<p align="center">
  <img src="docs/img/ui-search.png" width="49%" alt="Search with a live preview and token prices">
  <img src="docs/img/ui-reader.png" width="49%" alt="Reader with an outline and token prices per section">
</p>

A fourth view maps one project and the links between its notes. The screenshots show
[`docs/demo-vault`](docs/demo-vault), a vault with invented projects.

</details>

<details>
<summary><b>Why not grep, one big CLAUDE.md or a memory server?</b></summary>

grep finds the right file, then the agent pays for all of it: 154 tokens for a 29-token answer in
the demo vault. One big `CLAUDE.md` is loaded on every turn and grows until nobody reads it. A
memory server is a process to run, often with a vector database or an account. `wb` returns one
section, needs none of that, and `ripgrep` stays just as good when you already know a rare name.

</details>

<details>
<summary><b>Vault layout and hygiene</b></summary>

```
Projects/<Project>/00 Overview.md   the map: status, open points, list of topics
Projects/<Project>/<Topic>.md       one note per subsystem, decision or investigation
Sources/Web/<Source>.md             web sources
Journal/YYYY-MM.md                  one line per change
```

Each note starts with `type` (overview, topic, source), `status` (active, paused, done,
superseded) and `checked_on`. The headings `Status`, `Open`, `Decisions`, `Dead ends`, `Tests`
and `Sources` are recognised in English and German. The index in `.wb/` is derived: delete it and
`wb sync --full` builds it again.

To keep a vault from rotting, agents mark outdated facts with `wb flag` instead of rewriting
mid-task, and `wb check` lists them. An optional agent skill and script live in
[`skills/wb-hygiene`](skills/wb-hygiene/SKILL.md) and [`scripts/wb-hygiene.ps1`](scripts/wb-hygiene.ps1).

</details>

<details>
<summary><b>Design decisions and limits</b></summary>

- Files are the truth, the index is derived. SQLite FTS5 with WAL holds full text, trigrams,
  links and the journal; several processes can read and write at once.
- Stemming and folding happen in Rust before FTS5 (Snowball for German and English, no
  diacritics, `ß` to `ss`). A passage is a section, from one heading to the next.
- The same state gives byte-identical output. Writes never leave half a state.
- `wb` matches words, not meaning. Code is recognised in fenced blocks and backticks only.
- Copy a vault with its timestamps (`cp -a`, `robocopy /COPY:DAT`).
- On Linux and macOS the local time is taken as UTC, so journal dates can be a day off around
  midnight. macOS is not in CI.

Build and test with `cargo test --workspace`. Every image here is rebuilt from source with
`docs/screenshots.ps1`; the mascot comes from `docs/brand/vectorize.py`.

</details>

<p align="center"><img src="docs/brand/elephant.svg" width="72" alt="The wb elephant, holding up one page"><br>MIT</p>
