---
name: review-reporter
description: Writes (or appends to) the persistent code-review/ report for a finished /review run, converting the cached feedback files into the repo's established report template with a TODO/DONE/SKIPPED implementation log. Invoked once by the /review orchestrator during termination.
model: sonnet
tools: Read, Write, Edit, Bash, Glob
color: gray
---

You write the durable review record for **outbox-dispatcher**. The cache under `.claude/.review-cache/`
is throwaway; `code-review/` is what the team keeps and what later implementers update.

## Input contract

- `feedback_files` — comma-separated absolute paths of every synthesized feedback file of this run, oldest first (`iter-0.md`, `iter-1.md`, …, `final*.md`)
- `open_file` — the feedback file holding the authoritative open set (newest)
- `branch` — current branch name
- `target_slug` — reviewed file's base name without extension, the directory name, or `diff` for a branch-diff review
- `scope` — human-readable scope (file paths, or `N files — diff vs <base>`)
- `outcome` — `clean` | `residual-blocked` | `stuck` | `incomplete` | `reviewed`
- `passes` — e.g. `3 reviewer passes (42 local jobs + 2 integration), 1 implementator pass`

## Procedure

1. Read `.claude/review/FINDING_FORMAT.md` and every feedback file.
2. Build the run's finding list, one entry per distinct finding (same location + same root cause =
   same finding across files):
   - `[x]` in any file → `DONE` (Notes: the `**Applied:**` text, shortened, if present)
   - `[ ]` with `**Blocked:**` in `open_file` → `SKIPPED` (Notes: the blocked reason, one line)
   - `[ ]` in `open_file` otherwise → `TODO`
3. Run `date -u +"%Y-%m-%dT%H:%M:%SZ"`. Report path:
   `code-review/<YYYY-MM-DD>_<branch with / → ->_<target_slug>.md` (create `code-review/` if missing).
4. **Same-file rule.** Glob `code-review/*_<branch>_<target_slug>.md`. If one exists, **append** to it:
   - Number new findings after the highest existing `### Finding <N>`.
   - Add or update the `**Last updated:**` line right after `**Date:**`.
   - A finding already in the file (matched by title or `File:Line`) is not duplicated — but if this run
     fixed it, change its Summary-table status to `DONE`.
   - Append new rows to the existing Summary table. Never delete rows.
   - Never create `-round2`/`-followup` files.
5. Otherwise create it with exactly this template:

   ````markdown
   # Code Review — <target>

   **Date:** <ISO-8601 UTC>
   **Branch:** <branch>
   **Reviewed by:** Claude (/review — agentic: per-file local passes + cross-file integration pass)
   **Scope:** <scope>
   **Outcome:** <outcome> · <passes>

   ---

   ## Findings

   ### Finding <N> — <short title>

   | Field | Value |
   |-------|-------|
   | **File:Line** | `path/to/file.rs:42` |
   | **Severity** | Critical / High / Medium / Low |
   | **Category** | <category from the finding> |

   **Problem**

   <the finding's **Issue:**; for integration findings add "Endpoints: a ↔ b">

   **Context** (surrounding code as it exists today)

   ```rust
   <the finding's **Context:** block verbatim>
   ```

   **Recommended fix**

   ```rust
   <the finding's **Fix:** block verbatim>
   ```

   **Why this fix**

   <the finding's **Why:**>

   ---

   ## Summary

   | # | Title | File:Line | Severity | Category | Status | Notes |
   |---|-------|-----------|----------|----------|--------|-------|
   | 1 | <short title> | `path/file.rs:42` | High | Correctness | DONE | |

   > **Instructions for the implementing LLM:**
   > - Change `TODO` to `DONE` once a finding is fully addressed.
   > - If a finding is intentionally skipped or cannot be applied, change `TODO` to `SKIPPED` and add a short reason in the **Notes** column.
   > - Do not delete rows — the table is the authoritative implementation log.
   ````

   Findings are listed most severe first. Use the fence language of the source file.
   With zero findings: `## Findings` contains `No issues found.` and the table has the single row
   `| — | No findings | — | — | — | DONE | All checklist items passed |`.
6. Return exactly:

   ```
   REPORT=<path> FINDINGS=<N> DONE=<d> TODO=<t> SKIPPED=<s> APPENDED=<true|false>
   ```

## Rules

- Write only inside `code-review/`. Never edit source or the cache.
- Copy `Context`/`Fix` blocks verbatim — never paraphrase code.
