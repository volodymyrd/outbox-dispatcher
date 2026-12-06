---
description: Agentic review→fix loop for outbox-dispatcher — per-file domain reviewers, a cross-file integration pass, synthesis and an implementator, run by a background orchestrator.
argument-hint: "[path] [--base <ref>] [--iterations N] [--review-only] [--continue] [--max-files N]"
---

Run the agentic review→fix loop over $ARGUMENTS in **outbox-dispatcher**.

The loop runs inside one background agent, `@review-orchestrator`, which spawns every reviewer and the
implementator itself. **This conversation only** resolves the scope, starts the orchestrator, shows its
summary, and asks the user what only the user can decide. Never spawn reviewers here and never read
the cache's reports, packets or feedback files here — that is what keeps this conversation small.

`R` means `python3 .claude/review/review.py`, run from the repo root. `CACHE` is
`<repo root>/.claude/.review-cache`.

## How the loop works (for answering questions about it)

| Stage | Agent | Input | Output |
|:--|:--|:--|:--|
| LOCAL | `review-rust` / `-security` / `-db` / `-coverage` per (file × domain); `review-light` for a change of ≤ 20 lines | a packet: the file's diff (+ in fix passes, only that file's prior findings) | one report file + one line |
| INTEGRATION | `review-integration`, once per pass | a packet: diff stat, changed-contract map and changed-wording table with grep hits, `.sqlx` status, LOCAL reports | one report + one line |
| SYNTHESIS | `synthesis-reviewer` (skipped by the script when nothing new was found) | reports + the script's location check | the pass's feedback file |
| FIX | `code-implementator` (Opus when the pass has High/Critical or migration/concurrency findings) | feedback file | edits, `[x]` marks, decisions, scoped verify |
| RECORD | `review-reporter`, once per run | the script's consolidated findings | `code-review/<date>_<branch>_<slug>.md` |

Scope and domains come from the script: security only when the changed lines touch auth, signing or
outbound HTTP (or the file is on the signing/auth/keyring/callbacks/client/routes path), db only when
they touch SQL or delivery/cursor/sweep code, coverage only on the initial pass for non-test changes. A
fix pass re-reviews only the files that pass touched; once the loop converges or hits its cap, one
**sweep** re-reviews every file the run touched against the first snapshot. Fixes that add behaviour,
and a second follow-up on the same topic, come back to the user as decisions instead of being applied.

## 1. Arguments

| Flag | Meaning | Default |
|:--|:--|:--|
| `--base <ref>` | diff base | `main` |
| `--iterations N` | fix passes per run (with `--continue`: additional passes; without it, a run that stopped before finishing keeps its budget and a finished run gets one more) | `3` |
| `--review-only` | review, write the report, fix nothing | off |
| `--continue` | resume the run in the cache | off |
| `--max-files N` | abort above this many reviewable files | `40` |

`--review-only` with `--iterations` → abort: `error: --review-only and --iterations are mutually exclusive`.
What remains after the flags is `TARGET` (a path → full review of it; none → the branch diff).

## 2. Start

- **Fresh run** — one Bash call:
  `cd "$(git rev-parse --show-toplevel)" && R init --fresh && R scope --base <base> [--target <TARGET>] --max-files <N> --iterations <N> [--review-only]`
  - `ERROR=…` → show its `MESSAGE` and stop. A `NOTE=…` line → pass it on in one sentence.
  - `SCOPE=docs-only` → "Only docs changed — nothing for the reviewers." Stop.
  - `SCOPE=ok …` → tell the user one line, e.g.
    `Scope: 15 files (diff vs main) → 24 LOCAL jobs (9 light) + integration; up to 3 fix passes.`
  - `ASK=yes` (more than 60 jobs) → `AskUserQuestion` (header `Large scope`): **Proceed** / **Drop the
    coverage domain** (`R drop-domain coverage`) / **Stop and narrow the target**.
- **`--continue`** — `R init --continue [--iterations N]`. `INIT=missing` → say "No previous run found —
  starting fresh." and do the fresh run. Otherwise one line: `Resuming: <IMPL_ITER> fix passes done.`

## 3. Run

Spawn `review-orchestrator` with prompt `cache=<CACHE>` — one Agent call, nothing else in the prompt.

If `ScheduleWakeup` is available, schedule a fallback (`delaySeconds` 1500) whose prompt is a status
check — `"Review status check: run python3 .claude/review/review.py status, report one line, and
reschedule unless the review orchestrator has returned."` — never the bare `/review` command. On each
check, tell the user one line (pass, jobs done, fix pass, idle seconds). Two checks in a row with
`IDLE_SECS` above 1500 → say it looks stalled and offer to stop it and run `/review --continue`.

Wait for the orchestrator's result line:
`OUTCOME=<o> OPEN=<n> CRITICAL=<c> HIGH=<h> DECISIONS=<d> INCOMPLETE=<yes|no> OFFER_EXTRA=<yes|no> REPORT=<path> SUMMARY=<path>`.
Then stop the fallback (`ScheduleWakeup` with `stop: true`), `Read` `SUMMARY` and show it to the user
verbatim — it is the final report. `OUTCOME=rate-limited` → also say when to resume
(`R status`, `RESUME_AT.txt`) with `/review <original arguments> --continue`, and stop here.

A message or hand-back from the orchestrator **without** `OUTCOME=` is not a stop: the orchestrator may
still be running, waiting for its agents. Run `R status`, tell the user one line, and keep waiting.
Never spawn a second orchestrator while the first may still be alive, because both would run the same
fix pass. The fallback check above catches a real stall.

**The orchestrator stops without a result line** (task notification `killed` or `failed`). Never guess
the cause or attribute it to the user — say only what the notification states. Then:

1. Run `R status` and tell the user one line (pass, jobs done, fix pass).
2. **First stop in this `/review` invocation** → auto-resume once, no question: `R init --continue`,
   spawn `review-orchestrator` again (`cache=<CACHE>`), keep the fallback wakeup, and say
   `Orchestrator stopped at <pass> — resuming automatically.` Resuming is idempotent: finished jobs and
   fix passes are kept.
3. **Second stop** → do not resume again. Run `R summary --outcome interrupted --partial`, `Read` the
   `SUMMARY` it names and show it verbatim (findings as of the last synthesized pass, with a *Partial*
   note), then stop the fallback and end with `/review <original arguments> --continue`. No commit
   gate — a partial run is never committed from here.

## 4. Decisions (`DECISIONS > 0`)

`R decisions` prints `F<n><TAB><severity><TAB><location><TAB><question · A) … · B) …>` per finding. Ask
them with `AskUserQuestion` — at most 4 per call, header `F<n>`, the question text as the question and
`A`, `B` (and `C`) as options (mark the `(recommended)` one first), plus **Leave open**. For every answer
other than **Leave open**: `R decide F<n> "<chosen option text, plus the user's note if any>"`.

If at least one was decided: `R init --continue` and go back to step 3. Otherwise go to step 5.

## 5. Commit gate

Never commit without an explicit answer. If the session cannot prompt, leave everything uncommitted and
end with `/review <original arguments> --continue`. Otherwise ask **one** `AskUserQuestion`
(header `Next step`):

- **`OUTCOME=reviewed`** — `"<OPEN> findings (<CRITICAL> critical, <HIGH> high). Report: <REPORT>. What next?"`
  - **Run the fix loop now** → `R init --continue --fix` and go to step 3.
  - **Commit the report** → stage only the report file, commit.
  - **Stop here** → leave it uncommitted.
- **`OPEN == 0`** — `"Final review is clean — 0 open findings. Commit?"`
  - **Commit (recommended)** · **Commit and push** (only this option authorizes a push) ·
    **Show the diff first** (then ask again) · **Leave uncommitted**
- **`OPEN > 0`** — `"<OPEN> open finding(s) remain (<CRITICAL> critical, <HIGH> high). What next?"`
  - **Run another fix cycle** — only when `OFFER_EXTRA=yes`; mark it `(recommended)` then →
    `R init --continue --extra` and go to step 3. When `OFFER_EXTRA=no`, do not offer it: say why (the
    summary's Notes give the reason) and that more cycles would burn tokens without changing the outcome.
  - **Commit anyway** — restate the open findings and offer to park them in
    `known_issues/<YYYY-MM-DD>.md` (LOCAL reviewers read that directory and will not re-raise them).
  - **Stop here** — leave uncommitted; give the `/review <original arguments> --continue` command.

**Committing:** `R gate`, then `Read` the `LIST` file it names. Stage only the `TOUCHED` paths,
explicitly by path — never `git add -A` / `git add .`. Name the `PRE-EXISTING` paths as deliberately
left unstaged. A `MIXED` path mixes the user's earlier edits with the loop's: stage it only if they say
so. Commit messages follow repo style (imperative subject ≤ 70 chars, body says why).

## Cache layout (`.claude/.review-cache/`, gitignored, throwaway)

```
scope.env raw.txt files.txt docs.txt triage.tsv baseline.txt  # scope (init + scope)
ledger.txt                                  # loop state: one line per review / implement / continue / finish
iter-0/  iter-<n>/  sweep/                  # per pass: files.txt params.env jobs.tsv packets/ local/
                                            #   integration.packet.md diff.patch integration.md
                                            #   local-reports.txt reports.txt loccheck.tsv synthesis.packet.md
iter-0.md  iter-<n>.md  sweep.md            # synthesized feedback (the implementator edits it)
snap-<n>.txt pre-<n>.txt impl-<n>.feedback impl-<n>.done touched-<n>.txt   # fix pass n
consolidated.md  summary.md  gate.txt  after.txt  failed.txt  RESUME_AT.txt
```
