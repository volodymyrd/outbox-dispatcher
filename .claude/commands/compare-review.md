---
description: Compare the latest /review run with the pre-redesign baseline — token cost per agent type, findings yield, passes — and propose concrete improvements to the review workflow.
argument-hint: "[--since YYYY-MM-DD | <session-id> ...]"
---

Compare the latest `/review` run of **outbox-dispatcher** with the baseline and propose improvements.
Arguments: $ARGUMENTS (empty = the latest run: the newest fresh `/review` session plus its `--continue`
sessions).

## 1. Measure (one Bash call)

`python3 .claude/review/usage.py --compare $ARGUMENTS`

It prints the run-vs-baseline table, a per-agent-type table (agents, turns per agent, cost, share,
findings, cost per finding, baseline cost, model) and a `Signals` list. The cost unit is
Opus-input-equivalent tokens; the baseline is the 2026-12-05/06 run (26.26M, 204 agents, 8 fix passes,
66 findings). Do not read transcripts or cache files yourself unless step 3 needs one specific fact.

`no /review session found` → tell the user to run `/review` first, and stop.

## 2. Report

Show the two tables as printed, then 3–5 bullets on what changed and why: total cost, orchestration
share, cost per finding, number of fix passes, and whether quality held (new findings by severity,
the sweep's finds, open findings at the end). Say plainly when a number is not comparable, e.g. the
change under review was much smaller or larger than the baseline's.

## 3. Propose improvements

For each signal, and for any agent type whose cost per finding is far above the others, propose one
concrete change: the file to edit, the exact rule or number to change, and the expected effect.
The levers are:

| Symptom | Where to change it |
|:--|:--|
| A domain with many jobs and 0 findings | routing regexes `SEC_HUNK` / `DB_HUNK` / `LIGHT_MAX` in `.claude/review/review.py` |
| High turns per agent | the agent's "First turn" / batching rules in `.claude/agents/<agent>.md`; `maxTurns` |
| Orchestration share above 15% | `review-orchestrator.md` effort or model; fewer, larger batches |
| Many fix passes or round ≥ 2 chains | the escalation rule (step 3) and consistency gate (step 5) in `code-implementator.md` |
| The sweep found things | keep it; if it found nothing in several runs, consider making it opt-in |
| Failed jobs | `maxTurns` too low, or the agent's input contract |

Rank proposals by expected saving. Never propose a cut that would lose a domain that produced High or
Critical findings in this run. Do not edit any file — end by asking which proposals to apply.
