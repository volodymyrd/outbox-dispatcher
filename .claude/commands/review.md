Run an agentic, multi-pass review→fix loop over $ARGUMENTS in **outbox-dispatcher**.

You are the **orchestrator**, running in the main conversation — the only place that can spawn
subagents in parallel (reviewers cannot spawn each other). You do not review or fix code yourself,
except for the narrow recovery steps this document names. Follow it exactly.

## Why the review is split

One reviewer holding many files and a long checklist skims all of them — **attention dilution**. So
every reviewer pass is split into stages with deliberately narrow inputs:

| Stage | Agents | What each agent sees | What it finds |
|:--|:--|:--|:--|
| **LOCAL** | one per *(file × domain)*: `@review-rust`, `@review-security`, `@review-db`, `@review-coverage` | exactly one file and one checklist | everything visible inside that file; cross-file consequences become `**Out-of-scope:**` notes instead of being chased |
| **INTEGRATION** | one `@review-integration` per pass | the file list, the diff and the LOCAL reports — not every file | contract, wiring, data-flow and docs breaks *between* files; resolves every `Out-of-scope` lead |
| **SYNTHESIS** | one `@synthesis-reviewer` per pass | only the reports | one deduplicated, location-checked, ranked feedback file |

Then `@code-implementator` applies fixes, and a **regression pass** re-runs LOCAL only on the files
the implementator touched (focused on its own diff) plus INTEGRATION over the whole scope.
`@review-reporter` writes the durable record under `code-review/`.

## Project profile

| Key | Value |
|:--|:--|
| Packages | `crates/core` → `outbox-dispatcher-core` · `crates/http-callback` → `outbox-dispatcher-http-callback` · `crates/admin-api` → `outbox-dispatcher-admin-api` · `crates/bin` → `outbox-dispatcher` |
| Container-backed tests | `crates/core/tests/*`, `crates/bin/tests/*` — testcontainers image `postgres:16-alpine` |
| Shared finding format | `.claude/review/FINDING_FORMAT.md` |
| Checklists | `.claude/skills/{rust-review,security-audit,db-review,coverage-analysis}/SKILL.md` |
| Durable reports | `code-review/` |
| Sibling repo | `../outbox-publisher-rs` (copies `migrations/0001_initial_schema.sql`, verifies our webhook signatures) |

## Argument parsing

Parse `$ARGUMENTS` before anything else:

| Flag | Sets | Default |
|:--|:--|:--|
| `--base <ref>` | `BASE_REF` | `main` |
| `--iterations N` | `MAX_ITERATIONS` | `1` |
| `--review-only` | `REVIEW_ONLY = true`, `MAX_ITERATIONS = 0` | `false` |
| `--continue` | `CONTINUE_MODE = true` | `false` |
| `--max-files N` | `MAX_FILES` | `40` |

`--review-only` together with `--iterations` → abort with
`error: --review-only and --iterations are mutually exclusive`. What remains after removing flags is
`TARGET`. `MAX_ITERATIONS` bounds implementator passes only — reviewer passes never count.

Examples:

- `/review` — everything changed on this branch vs `main` (committed + uncommitted + untracked), one fix pass, one regression pass
- `/review crates/core/src/dispatch.rs` — that file only; no integration pass (single file)
- `/review crates/core` — every reviewable file in the crate: per-file LOCAL + INTEGRATION
- `/review --review-only` — PR-style review of the branch diff; nothing is edited except the `code-review/` report
- `/review --base v1.0.0 --iterations 2` — diff vs a tag, up to two fix passes
- `/review --continue` — resume the last run from `.claude/.review-cache/`

## Setup

1. `cd "$(git rev-parse --show-toplevel)"`. `CACHE_DIR` = absolute path of `.claude/.review-cache`.
   It must be gitignored — if `git check-ignore -q .claude/.review-cache/x` fails, append
   `.claude/.review-cache/` to `.gitignore` and tell the user.
2. If `CONTINUE_MODE = false`: `rm -rf <CACHE_DIR> && mkdir -p <CACHE_DIR>`, then run Phase 0.
   If `CONTINUE_MODE = true`: go to `## Continue` (it decides where to re-enter).
3. Initialise run state — every variable is read later, none may be left undefined:

   | Variable | Initial | Meaning |
   |:--|:--|:--|
   | `IMPL_ITER` | `0` | implementator passes completed |
   | `K` | `0` | extra cycles granted at the decision gate |
   | `FAILED_JOBS` | empty | `<domain>:<file>` jobs that failed twice (and `integration:<pass>`) |
   | `VERIFY_DEGRADED` | `false` | an implementator pass could not run the tests it needed |
   | `LATEST_FEEDBACK` | unset | newest feedback file — set after every synthesis and every implementator pass |
   | `LAST_IMPL_RESULT` | unset | the last implementator result line |

4. Snapshot the working-tree baseline (the decision gate stages only what this loop changed):
   ```bash
   git status --porcelain -uall | sort > <CACHE_DIR>/baseline.txt
   ```

## Phase 0 — Resolve scope

```bash
cd "$(git rev-parse --show-toplevel)"; C=<CACHE_DIR>
if [ -z "$TARGET" ]; then
  MB=$(git merge-base "$BASE_REF" HEAD) || { echo "error: cannot find merge-base with $BASE_REF"; exit 1; }
  { git diff --name-only --diff-filter=d "$MB"; git ls-files --others --exclude-standard; } | sort -u > $C/raw.txt
  MODE=diff
else
  [ -e "$TARGET" ] || { echo "error: no such path: $TARGET"; exit 1; }
  { git ls-files -- "$TARGET"; git ls-files --others --exclude-standard -- "$TARGET"; } | sort -u > $C/raw.txt
  MODE=full; MB=none
fi
grep -Ev '^(target/|\.sqlx/|\.claude/|\.idea/|code-review/)|\.stderr$|Cargo\.lock$|proptest-regressions' $C/raw.txt \
  | grep -E '\.(rs|sql|toml|ya?ml)$|(^|/)Dockerfile' \
  | while IFS= read -r f; do [ -f "$f" ] && printf '%s\n' "$f"; done > $C/files.txt
if [ "$MODE" = diff ]; then grep -E '\.md$' $C/raw.txt | grep -Ev '^(code-review/|\.claude/)' > $C/docs.txt; else : > $C/docs.txt; fi
wc -l < $C/files.txt
```

- Diff mode with an empty `files.txt`: if `docs.txt` is non-empty say "only docs changed — nothing for
  the reviewers" and stop; otherwise fall back to the most recently modified tracked Rust file
  (`git ls-files '*.rs' | xargs ls -t | head -1`), set `MODE=full`, `MB=none`, and say so.
- Full mode with an empty `files.txt` → abort: `error: nothing reviewable under <TARGET>`.
- More than `MAX_FILES` files → print the list, then abort with
  `error: scope too large (<N> > <MAX_FILES>) — target a crate/directory, use --base <newer-ref>, or raise --max-files`.

`TARGET_SLUG`: `diff` in diff mode; a file's base name without extension; a directory's base name
(`.` → `workspace`).

**Triage** — which LOCAL domains each file gets (cheap greps, done by you):

```bash
C=<CACHE_DIR>
SQLX='sqlx::|query(_as|_scalar)?!|PgPool|PgConnection|Transaction<'
SEC_PATH='signing|auth|keyring|callbacks|client|config|routes|main\.rs'
SEC_TEXT='hmac|secret|bearer|signature|authorization|password|token'
triage() {   # $1 = path → prints "path<TAB>slug<TAB>domains"
  f=$1; slug=$(printf '%s' "$f" | sed -e 's#^crates/##' -e 's#/#__#g'); d=
  case "$f" in
    migrations/*.sql) d=db ;;
    crates/*/src/*.rs)
      d=rust
      { printf '%s' "$f" | grep -qE "$SEC_PATH" || grep -qiE "$SEC_TEXT" "$f"; } && d=$d,security
      grep -qE "$SQLX" "$f" && d=$d,db
      d=$d,coverage ;;
    *.rs) d=rust; grep -qE "$SQLX" "$f" && d=$d,db ;;
    Cargo.toml|crates/*/Cargo.toml|rust-toolchain.toml) d=rust ;;
    *) d=rust,security ;;   # envs/, examples/*.toml, docker/, compose, workflows
  esac
  printf '%s\t%s\t%s\n' "$f" "$slug" "$d"
}
while IFS= read -r f; do triage "$f"; done < $C/files.txt > $C/triage.tsv
```

Persist the scope for `--continue`:

```bash
printf 'MODE=%s\nBASE_REF=%s\nMB=%s\nTARGET=%s\nTARGET_SLUG=%s\nREVIEW_ONLY=%s\nMAX_ITERATIONS=%s\n' \
  "$MODE" "$BASE_REF" "$MB" "$TARGET" "$TARGET_SLUG" "$REVIEW_ONLY" "$MAX_ITERATIONS" > <CACHE_DIR>/scope.env
```

Tell the user the plan in one line, e.g.
`Scope: 14 files (diff vs main) → 31 LOCAL jobs in 6 batches + 1 INTEGRATION pass + synthesis.`
If the job count exceeds **60**, ask with `AskUserQuestion` (header `Large scope`): **Proceed** /
**Drop the coverage domain** (remove `coverage` from `triage.tsv`) / **Stop and narrow the target**.

## Reviewer pass — sub-procedure

"Run a reviewer pass" means `RP(pass, FILES, mode, diff_base, prior_feedback, carry_from)`:

- `pass` — `iter-0` (initial), `iter-<n>` (after implementator pass *n*, mid-loop), `final-<n>` (final regression after pass *n*)
- `FILES` — the files to run LOCAL jobs on
- `mode` — `full` | `diff` | `regression`
- `diff_base` — `MB` in diff mode, the ref in `snap-<n>.txt` in regression mode, `none` in full mode
- `prior_feedback`, `carry_from` — feedback file paths, or `none`

**RP-1 — Jobs.** `mkdir -p <CACHE_DIR>/<pass>/local`. For each file in `FILES`, look up its domains in
`triage.tsv` (drop `coverage` when `mode = regression`; a file with an empty domain list gets no LOCAL
job — INTEGRATION still sees it through `files.txt`). Each *(file, domain)* is one job:

```
subagent_type: review-<domain>
target=<file>
output_path=<CACHE_DIR>/<pass>/local/<slug>.<domain>.md
mode=<mode>
diff_cmd=<git diff <diff_base> -- <file>   |   none>
prior_feedback=<path | none>
```

Skip a job whose `output_path` already contains the completion marker
(`grep -q '^<!-- DOMAIN=' <output_path>`) — that is how an interrupted pass resumes.

**RP-2 — Fan out in batches of at most 6.** Each batch is **one assistant message containing all of
its Agent calls as separate tool-use blocks**. Never spawn jobs one at a time — that defeats the
design. Wait until every agent of a batch has returned its result line before sending the next batch
(apply `## Hang safety`; after each batch apply `## Rate limits`). Each job returns
`DOMAIN=<d> FILE=<path> TARGET=<file> COUNT=<N>`.

**RP-3 — Failures.** A job whose result line is missing/unparseable, or whose output file lacks the
completion marker, is re-invoked once, alone. If it fails again, add `<domain>:<file>` to
`FAILED_JOBS` and continue. `FAILED_JOBS` is never cosmetic: a forced zero is indistinguishable from
"found nothing", so a run with failed jobs can never be reported `clean`.

**RP-4 — Integration.** Run it when `files.txt` has **≥ 2** files (on `final-*` passes: and at least
one file was touched). Skip it if `<pass>/integration.md` already has the completion marker.

```bash
grep -l '^<!-- DOMAIN=.* COUNT=[1-9]' <CACHE_DIR>/<pass>/local/*.md 2>/dev/null > <CACHE_DIR>/<pass>/local-reports.txt
```

```
subagent_type: review-integration
files_list=<CACHE_DIR>/files.txt
local_reports_list=<CACHE_DIR>/<pass>/local-reports.txt
docs_list=<CACHE_DIR>/docs.txt
mode=<mode>
diff_cmd=<git diff <diff_base>   |   none>
prior_feedback=<path | none>
output_path=<CACHE_DIR>/<pass>/integration.md
```

It runs **after** all LOCAL batches — it needs their `Out-of-scope` notes. On failure apply RP-3
(record `integration:<pass>`).

**RP-5 — Synthesis.**

```bash
grep -l '^<!-- DOMAIN=.* COUNT=[1-9]' <CACHE_DIR>/<pass>/local/*.md <CACHE_DIR>/<pass>/integration.md 2>/dev/null > <CACHE_DIR>/<pass>/reports.txt
```

- **Short-circuit:** if `reports.txt` is empty **and** `carry_from` is `none` or has 0 open findings
  **and** `FAILED_JOBS` is empty, write `<CACHE_DIR>/<pass>.md` yourself (the synthesized-file
  structure from the shared format with `Total findings: 0` and `_No findings — every reviewer reported
  zero._`) and treat the pass as `TOTAL=0`. No synthesis call — it is pure cost on an empty input.
- Otherwise spawn `@synthesis-reviewer`:
  ```
  reports_list=<CACHE_DIR>/<pass>/reports.txt
  carry_from=<path | none>
  feedback_path=<CACHE_DIR>/<pass>.md
  pass=<pass>
  target=<TARGET or "diff vs <BASE_REF>">
  scope=<N files · mode <mode>>
  ```
  and parse `FEEDBACK_FILE=… TOTAL=… CRITICAL=… HIGH=… MEDIUM=… LOW=… CARRIED=… DROPPED=…`.
  If the agent finished but the line is malformed, count from the file with the `awk` idiom in the
  shared format (never `grep -c … || echo 0`).

Set `LATEST_FEEDBACK = <CACHE_DIR>/<pass>.md`. That parsed line is the result of the pass.

## Implementator pass — sub-procedure

"Run an implementator pass on `<feedback>`" means, with `n = IMPL_ITER + 1`:

1. **Snapshot** — a dangling commit of the working tree (`git stash create` touches neither the tree
   nor the stash list) plus content hashes, so the touched set is exact even for already-dirty files:
   ```bash
   C=<CACHE_DIR>; n=<n>
   SNAP=$(git stash create); echo "${SNAP:-$(git rev-parse HEAD)}" > $C/snap-$n.txt
   { cat $C/files.txt; git status --porcelain -uall | cut -c4-; } | sort -u \
     | while IFS= read -r f; do [ -f "$f" ] && echo "$(git hash-object "$f") $f"; done > $C/pre-$n.txt
   ```
   (On `--continue` re-entry into an interrupted pass, **keep** the existing `snap-$n`/`pre-$n` — the
   snapshot must predate the edits.)
2. Spawn `@code-implementator` with `feedback_path=<feedback>`. Wait for its **result line** —
   `FEEDBACK_FILE=<path> FIXED=<N> BLOCKED=<M> REMAINING=<K> VERIFY=<…>` — which is the only thing that
   authorizes leaving this step (see `## Hang safety`). Save it: `echo '<line>' > $C/impl-$n.done`.
3. **Touched set:**
   ```bash
   C=<CACHE_DIR>; n=<n>
   { while read -r h f; do [ "$(git hash-object "$f" 2>/dev/null)" != "$h" ] && echo "$f"; done < $C/pre-$n.txt
     git status --porcelain -uall | cut -c4- | sort -u | comm -23 - <(cut -d' ' -f2- $C/pre-$n.txt | sort -u)
   } | sort -u | while IFS= read -r f; do [ -f "$f" ] && echo "$f"; done > $C/touched-$n.txt
   ```
   Run the triage function over reviewable touched files missing from `triage.tsv` and append them
   (the implementator may have edited a caller outside the original scope).
4. `IMPL_ITER = n`, `LATEST_FEEDBACK = <feedback>`, `LAST_IMPL_RESULT = <line>`.
5. If `VERIFY` is `scoped-unit-only:…`, set `VERIFY_DEGRADED = true`. If `REMAINING > 0`, the `VERIFY`
   field is **not** trustworthy — report "NOT verified — implementator returned with blocked findings".

## Loop

### Step 1 — Initial review

`RP(iter-0, files.txt, MODE, MB, none, none)`.

- `TOTAL == 0` → `## Termination`, outcome `clean` (or `incomplete` if `FAILED_JOBS` is non-empty).
- `REVIEW_ONLY = true` → `## Termination`, outcome `reviewed`.

### Step 2 — Fix loop

**Preflight (once).** If any triaged file has the `db` domain or lives under `crates/*/tests/`, run
`docker info >/dev/null 2>&1`. If Docker is down, start it (`open -a OrbStack || open -a Docker`) and
re-check before the implementator's verify needs it. If it stays down, proceed — the implementator
will report `scoped-unit-only` and the run ends `incomplete`.

Let `F = LATEST_FEEDBACK`. While `IMPL_ITER < MAX_ITERATIONS`:

1. Run an implementator pass on `F`.
2. `REMAINING > 0 && FIXED == 0` → stop the loop, outcome `stuck`, go to `## Termination`.
3. `REMAINING == 0` → leave the loop, go to Step 3.
4. `REMAINING > 0 && IMPL_ITER < MAX_ITERATIONS` → if `touched-<IMPL_ITER>.txt` is empty, `F` stays as
   is; otherwise run `RP(iter-<IMPL_ITER>, touched-<IMPL_ITER>, regression, snap-<IMPL_ITER>, F, F)` and
   set `F = <CACHE_DIR>/iter-<IMPL_ITER>.md` (it carries the blocked findings forward plus any regressions).

### Step 3 — Final regression review

`ALL_TOUCHED` = union of every `touched-*.txt`, restricted to paths listed in `triage.tsv`.

- If `ALL_TOUCHED` is empty (the implementator changed nothing reviewable), skip the pass:
  `final-<IMPL_ITER>.md` is a copy of `LATEST_FEEDBACK`.
- Otherwise `RP(final-<IMPL_ITER>, ALL_TOUCHED, regression, snap-1, LATEST_FEEDBACK, LATEST_FEEDBACK)`.
  The diff against `snap-1` covers every implementator edit of the run; carrying `LATEST_FEEDBACK`
  forward keeps blocked findings in the open set, so the final file is the complete answer.

Outcome: `TOTAL == 0` → `clean`; otherwise `residual-blocked`. Then downgrade: `FAILED_JOBS` non-empty
or `VERIFY_DEGRADED` → `incomplete`. Go to `## Termination`.

## Continue

Re-entry for `--continue`. Load `scope.env`, `files.txt`, `triage.tsv`; if any is missing, say
"no previous run found — starting fresh" and run Setup step 2 with `CONTINUE_MODE = false`.
`IMPL_ITER` = number of `impl-*.done` files. Unless the user passed `--iterations`,
`MAX_ITERATIONS = IMPL_ITER + max(1, <scope.env value>)` — `--iterations` counts *additional* passes
when continuing (without this, any finished run makes `--continue` a no-op). Re-take the baseline
only if `baseline.txt` is missing. Then take the **first** matching case:

1. `snap-<n>.txt` exists without `impl-<n>.done` → implementator pass *n* was interrupted (its edits are
   on disk, its `[x]` marks are in the file). Re-run the implementator pass on the same feedback file,
   keeping `snap-<n>`/`pre-<n>`, then continue Step 2.
2. A pass directory `<pass>/` exists without `<pass>.md` → that reviewer pass was interrupted. Re-run
   `RP` for it with the same arguments (completed jobs are skipped by their markers), then continue
   from the step that pass belongs to.
3. The newest feedback file (`ls -t <CACHE_DIR>/iter-*.md <CACHE_DIR>/final-*.md | head -1`) has open
   findings → `LATEST_FEEDBACK` = that file, go to Step 2 (a final file's open findings are the most
   current signal — do not re-run a fresh Step 1 to rediscover them).
4. Otherwise everything is settled → say "nothing left to do" and go to `## Termination` using the
   existing files.

## Hang safety

Every Agent call runs in the background. Right after spawning a batch, an integration/synthesis
agent or the implementator, call `ScheduleWakeup` with `delaySeconds ≈ 270` and a reason naming what
is being watched. The wakeup `prompt` must be a **status check** — e.g.
`"Check whether LOCAL batch 3/6 of iter-0 has returned; if not, heartbeat and reschedule."` — **never**
the bare `/review …` command (if it fires late, it is submitted as a new command and restarts the run).

**The only valid completion signal is the agent's returned result line.** Not `[x]` marks in a
feedback file (the implementator flips them *before* it verifies), not an idle `ps` (the verify chain
has gaps between `cargo` invocations), not an output file existing on disk.

When a wakeup fires:

- Results already arrived → just continue.
- Still running with visible progress (`caffeinate -i bash -c`, `cargo`/`rustc`, report files appearing)
  → **one line to the user**: elapsed time, which agent(s), current phase. Reschedule. Never wait
  silently across several wakeups.
- No progress across 2 consecutive checks → hung: say so, re-invoke that single agent once.

Elapsed time: use `ps -o etimes= -p <pid>` (integer seconds; `etime` `00:26` is 26 *seconds*). The
budget clock is the **agent's** age from `ListAgents`, not the age of its current `cargo` process.

**Implementator budget.** Soft 12 min — keep waiting, mention it in each heartbeat (with the
`docker ps --filter ancestor=postgres:16-alpine -q | wc -l` count if DB tests are in scope). Hard 25 min
(confirmed via `ListAgents`) — ask with `AskUserQuestion` (header `Impl stalled`): **Keep waiting** /
**Abort + orchestrator scoped verify** (`## Abort → scoped verify`) / **Abort + stop** (outcome `stuck`).

If `ScheduleWakeup` is unavailable in this session, rely on completion notifications and check
`ListAgents` whenever one arrives.

## Rate limits

After every batch and every single agent, scan the results for `hit your limit`, `rate_limit_error` or
`429`. If found: write the reset time to `<CACHE_DIR>/RESUME_AT.txt`, stop the watchdog
(`ScheduleWakeup` with `stop: true`), tell the user
`Rate limit hit during <pass> (<done>/<total> jobs). Reset at <time>. Resume with: /review <original arguments> --continue`,
and exit — no further batches, no synthesis, and do **not** delete the cache.

## Abort → scoped verify

Reached when the user aborts a stalled implementator. Its edits are on disk and its `[x]` marks are in
the feedback file — only the verify chain was lost.

1. Run `## Cleanup` first.
2. Map changed paths to packages and test flags exactly as `.claude/agents/code-implementator.md`
   step 6 does, and run that chain yourself wrapped in `caffeinate -i bash -c 'set -e; …'` (background it
   and watch per `## Hang safety` if it exceeds the foreground limit).
3. Green → treat the pass as `FIXED=<[x] count> BLOCKED=0 REMAINING=0 VERIFY=scoped:<pkgs>` (write
   `impl-<n>.done`, compute `touched-<n>.txt`) and continue to Step 3. Red → fix a one-line breakage
   yourself, otherwise go to `## Termination` with outcome `stuck` and show the error.

## Termination

Every exit — `clean`, `reviewed`, `residual-blocked`, `stuck`, `incomplete`, an abort — runs these
steps **in order**:

0. **Stop the watchdog:** `ScheduleWakeup` with `stop: true`. A wakeup outlives the loop; if it fires
   after the report, the run restarts from scratch on unchanged code.
1. **Cleanup** (`## Cleanup`).
2. **Open findings.** `OPEN_FILE = LATEST_FEEDBACK`. Because every reviewer pass carries open findings
   forward, this one file is the complete open set.
   ```bash
   awk '/^### \[ \]/{n++} END{print n+0}' <OPEN_FILE>
   grep -A4 '^### \[ \]' <OPEN_FILE>     # heading + Location (+ Endpoints) + Domain + Issue
   ```
3. **Durable report.** Spawn `@review-reporter` with `feedback_files` = every `iter-*.md` and
   `final-*.md` in creation order, `open_file=<OPEN_FILE>`, `branch=$(git branch --show-current)`,
   `target_slug=<TARGET_SLUG>`, `scope`, `outcome`, `passes`. Parse `REPORT=… FINDINGS=… DONE=… TODO=… SKIPPED=…`.
4. **Final Report** (below) — inline, always with the open findings rendered.
5. **Decision gate** (below). Never commit without an explicit answer.

## Cleanup

Reap verify processes an aborted/hung implementator may have orphaned (it wraps its chain as
`caffeinate -i bash -c '…'`):

```bash
self_pgid=$(ps -o pgid= -p $$ 2>/dev/null | tr -d ' ')
for pid in $(pgrep -f 'caffeinate -i bash -c' 2>/dev/null); do
  pgid=$(ps -o pgid= -p "$pid" 2>/dev/null | tr -d ' ')
  if [ -n "$pgid" ] && [ "$pgid" != "$self_pgid" ]; then
    echo "reaping verify wrapper pid=$pid pgid=$pgid"; kill -TERM -"$pgid" 2>/dev/null
  fi
done
```

Never `pkill cargo`/`rustc`/`caffeinate` broadly — that kills the user's own builds in other terminals
and Claude Code's own keep-awake (`caffeinate -i -t <N>`). Match only the signature above.

If container-backed tests ran this session, remove only **exited** testcontainers:

```bash
docker ps -aq --filter status=exited --filter ancestor=postgres:16-alpine | xargs -r docker rm -f
docker ps -q --filter ancestor=postgres:16-alpine | wc -l
```

If running ones remain, do not remove them — report the count and the one-liner
`docker ps -aq --filter ancestor=postgres:16-alpine | xargs -r -n1 -P4 docker rm -f` for the user.

## Final Report

```markdown
# Review Loop Result

**Target:** <target or "diff vs <BASE_REF>"> · <N> files · mode <MODE>
**Outcome:** <clean | reviewed | residual-blocked | stuck | incomplete>
**Open findings:** <OPEN_COUNT>
**Passes:** <reviewer passes> reviewer (<LOCAL jobs> LOCAL jobs, <I> integration) · <IMPL_ITER>/<MAX_ITERATIONS> implementator<, + K extra cycle(s)>
**Verification:** <scoped: pkg-a, pkg-b — full `cargo test --workspace` still owed on CI
                 | scoped unit tests only — Docker was down, container-backed tests did not run
                 | NOT verified — implementator returned with blocked findings
                 | n/a — review only / nothing compilable changed>
**Report:** <code-review/… path> (<appended | new>)

## Open findings

<!-- OPEN_COUNT == 0 -->
**None — nothing left to fix.**

<!-- OPEN_COUNT > 0: every one, most severe first -->
| # | Severity | Domain | Location | Issue |
|:--|:--|:--|:--|:--|
| F1 | High | integration | `crates/core/src/repo.rs:142` | <the **Issue:** line, one sentence> |

Full detail: `.claude/.review-cache/<OPEN_FILE basename>`

## Fixed this run

<!-- omit if nothing was fixed -->
- **F3** · Medium · `crates/core/src/retry.rs:58` — <one line>

## Passes

| Pass | Role | LOCAL jobs | Total | Crit | High | Med | Low | Fixed | Blocked |
|:--|:--|--:|--:|--:|--:|--:|--:|--:|--:|
| iter-0 | review | 31 + integration | … | | | | | — | — |
| 1 | implementator | — | — | | | | | … | … |
| final-1 | regression | 6 + integration | … | | | | | — | — |
```

Also append, when they apply: `FAILED_JOBS` (domains/files that never got reviewed), Docker-down
caveats, the running-testcontainer count, and the synthesis `DROPPED` count.

## Decision gate

Compute what **this loop** changed — never the raw `git status`, which includes the user's
pre-existing work:

```bash
git status --porcelain -uall | sort > <CACHE_DIR>/after.txt
comm -13 <CACHE_DIR>/baseline.txt <CACHE_DIR>/after.txt   # TOUCHED
comm -12 <CACHE_DIR>/baseline.txt <CACHE_DIR>/after.txt   # PRE-EXISTING — never stage
```

A pre-existing dirty file the implementator edited again keeps the same porcelain line: it is in
`PRE-EXISTING`, but if it appears in any `touched-*.txt` tell the user it now mixes their edits with
the loop's, and stage it only if they say so. Every commit option stages **only** `TOUCHED` paths,
explicitly by path — never `git add -A` / `git add .`. Name the `PRE-EXISTING` paths as deliberately
left unstaged. Commit messages follow repo style (imperative subject ≤ 70 chars, body says why).

If the session cannot prompt, leave everything uncommitted and end with
`/review <original arguments> --continue`. Otherwise ask **one** `AskUserQuestion` (header `Next step`):

**Outcome `reviewed`** — `"<N> findings (<X> critical, <Y> high). Report: <path>. What next?"`
- **Run the fix loop now** → `REVIEW_ONLY = false`, `MAX_ITERATIONS = 1`, go to Step 2.
- **Commit the report** → stage only the report file, commit.
- **Stop here** → leave it uncommitted.

**`OPEN_COUNT == 0`** — `"Final review is clean — 0 open findings. Commit?"`
- **Commit (recommended)** · **Commit and push** (only this option authorizes a push) · **Show the diff first** (then ask again) · **Leave uncommitted**

**`OPEN_COUNT > 0`** — `"<OPEN_COUNT> open finding(s) remain (<X> critical, <Y> high). What next?"`
- **Run another fix cycle** — only if the offer-test below passes; mark it `(recommended)` then.
- **Commit anyway** — restate the open findings in your reply and offer to park them in
  `known_issues/<YYYY-MM-DD>.md` (LOCAL reviewers read that directory and will not re-raise them).
- **Stop here** — leave uncommitted; give the `--continue` command.

### Extra cycle

Granted only at the gate; it does not consume `MAX_ITERATIONS`.

1. `K = K + 1`.
2. Run an implementator pass on `OPEN_FILE`.
3. Run Step 3 (final regression review) — it produces `final-<IMPL_ITER>.md`.
4. Re-run `## Termination` from step 0.

**Offer-test** — offer a cycle only when **all** hold: `K < 2`; the last implementator pass had
`FIXED > 0`; `OPEN_COUNT` strictly decreased since the previous termination (trivially true when
`K = 0`). Otherwise do not offer it: report `stuck`, name the findings that are not moving, and say
plainly that more cycles will burn tokens without changing the outcome — what is left needs a human
decision or the reviewers and implementator disagree about it. (Strict decrease is what stops the
real non-terminating case: fix one, surface one, forever.)

## Cache layout

```
.claude/.review-cache/
├── scope.env  raw.txt  files.txt  docs.txt  triage.tsv   # Phase 0
├── baseline.txt  after.txt                               # decision gate
├── iter-0/local/<slug>.<domain>.md                       # LOCAL reports (completion marker on line 2)
├── iter-0/integration.md                                 # INTEGRATION report
├── iter-0/local-reports.txt  iter-0/reports.txt          # inputs handed to integration / synthesis
├── iter-0.md                                             # synthesized feedback (implementator edits it)
├── snap-1.txt  pre-1.txt  impl-1.done  touched-1.txt     # implementator pass 1
├── iter-1/  iter-1.md                                    # mid-loop regression pass (only with --iterations > 1)
├── final-1/  final-1.md                                  # final regression pass after implementator pass 1
└── RESUME_AT.txt                                         # only after a rate-limit stop
```
