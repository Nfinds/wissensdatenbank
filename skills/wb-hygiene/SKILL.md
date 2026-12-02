---
name: wb-hygiene
description: >-
  Runs the full knowledge base hygiene workflow for a local `wb` vault: health audit,
  targeted project cleanup, resolving stale or flagged notes, automated lifecycle hygiene
  (auto-pause inactive projects, auto-supersede unaddressed flags), and backup verification.
  Use when the user invokes `/wb-hygiene` or asks to audit, clean up, prune, or refresh
  their `wb` knowledge base.
---

# Knowledge Base Hygiene (`wb-hygiene`)

Keep your `wb` Markdown vault clean, accurate, and low-noise by separating fast-changing project state from timeless knowledge and enforcing a strict write/read hygiene lifecycle.

---

## Modes (choose automatically from the user's request)

| Mode | When to use | Steps |
|---|---|---|
| **1. Full Hygiene *(default)*** | User calls `/wb-hygiene` or asks to clean up the vault | Step A (Audit) → Step B (Auto-Hygiene) → Step C (Resolve flags & stale notes in active projects) → Step D (Verify & report) |
| **2. Audit only** | User asks for a health check or status report | Step A only (read-only), followed by concrete recommendations |
| **3. Single project** | User asks to clean up project `<Name>` | `wb context <Name>` + `wb check Projects/<Name>/` → Step C for that project only |
| **4. Reset backlog (`Bankruptcy`)** | Initial cleanup or large backlog (> 10 stale active projects) | Run `scripts/wb-hygiene.ps1 -Mode Bankruptcy -DryRun` first, review, then run without `-DryRun` |

---

## Step A — Diagnose & Audit (Read-Only)

Run both checks first:

```powershell
pwsh -File scripts/wb-hygiene.ps1 -Mode Audit
wb check
```

Review the output in priority order:
1. **Open stale flags (`warn flagged-stale`):** Highest priority — facts already observed to be wrong.
2. **`stale` in active projects:** Only active projects are reported (paused/done/superseded projects are ignored).
3. **Aging bullets (`> 45d`)** in `## Status` / `## Stand` / `## Open` of active `00 Overview.md` files.
4. **High topic counts (`> 25 topics`):** Candidate for consolidation rather than splitting further.

---

## Step B — Automated Lifecycle Hygiene

Run the metadata hygiene pass (uses a 5-minute idle guard by default; pass `-Force` when explicitly invoked by the user):

```powershell
pwsh -File scripts/wb-hygiene.ps1 -Mode AutoHygiene -Force
```

What this automates safely:
1. Sets unpinned `active` projects with no activity for `> 45 days` to `status: paused` (projects with `pinned: true` in frontmatter are never auto-paused).
2. Sets notes with `flagged_stale` older than `30 days` to `status: superseded` (removed from default `wb search`, preserved in Git and `--all`).
3. Sets expired `volatility: high` notes (`> 30 days` or past `expires_on`) to `status: superseded`.
4. Runs `wb sync` and creates a clean Git commit (`chore(wb): AutoHygiene ...`) if the vault is a Git repository.

---

## Step C — Targeted Cleanup in Active Projects

Work through findings without unnecessary rewrites:

1. **Resolve `flagged-stale` notes:**
   - Read the note and verify the flagged claim against current code, config, or logs.
   - If still relevant: fix the text, run `wb flag "<note>" --clear`, and only bump `checked_on` if the **entire** note was verified.
   - If obsolete: run `wb flag "<note>" --superseded --reason "<short reason>"`.
2. **Keep `00 Overview.md` lean (State vs. Knowledge):**
   - Keep current status + open points together under **30–40 lines**.
   - Delete completed open items (history lives in Git and `Journal/`).
   - Prefix top-level bullets with `[YYYY-MM-DD]` and prune or refresh bullets older than 45 days.
   - Move timeless decisions, architecture notes, and dead ends into a topic note (`volatility: low`).
3. **Apply the 3-question Write Gate:**
   - *Repeat test:* Would a fresh agent in 4 weeks lose > 10 minutes or hit the same trap without this note? (No → delete/skip.)
   - *Code-truth test:* Is this already readable in one command from code, Git log, or config? (Yes → don't duplicate it in the vault.)
   - *Routing:* Current state → `00 Overview.md`; timeless decision/lesson → `topic` note.
4. **Log each cleaned note:**
   - `wb log -n "<note address>" "<one sentence: what was cleaned or superseded>"` (selectively commits only that note + journal if the vault uses Git).

---

## Step D — Final Verification & Summary

```powershell
wb check
```

Report concisely:
- Before/after counts (`active`/`paused`, `stale`, `flagged-stale`, `open`).
- Which notes were updated, superseded, or paused.
- Any 1–2 judgment calls left for the user (e.g., marking a finished project `done`).
