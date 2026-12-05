# Review finding format — shared contract

Every agent in the `/review` loop reads and writes this format: the LOCAL domain reviewers, the
INTEGRATION reviewer, `@synthesis-reviewer`, `@code-implementator` and `@review-reporter`. Downstream
steps parse it with `awk`/`grep`, so do not improvise headings or field names.

## 1. Per-job report file (LOCAL and INTEGRATION reviewers)

One file per LOCAL job (one file × one domain) and one per INTEGRATION pass. Write it in a **single**
`Write` call, marker included:

    # <domain> — <target>
    <!-- DOMAIN=<domain> TARGET=<target> COUNT=<N> -->

    ### [ ] F1 · <Severity> · <Category>
    ...finding fields...

    ### [ ] F2 · <Severity> · <Category>
    ...

When `COUNT=0` the body is the single line `_No findings._`.

The HTML comment on line 2 is the **completion marker**. A report file without it is treated as
unfinished and is re-run on `--continue`.

## 2. Finding block

    ### [ ] F<N> · <Severity> · <Category>
    **Location:** `crates/core/src/repo.rs:142`
    **Endpoints:** `crates/core/src/repo.rs:142` ↔ `crates/core/src/dispatch.rs:365`
    **Domain:** rust | security | db | coverage | integration
    **Issue:** What is wrong and the concrete consequence — input/state → wrong outcome. One or two sentences.
    **Context:**
    ```rust
    // crates/core/src/repo.rs:138-148
    <exact excerpt as it exists today — enough to locate and understand the problem>
    ```
    **Fix:**
    ```rust
    <the full corrected form of the changed lines — not a diff>
    ```
    **Why:** One sentence of Rust/project reasoning.
    **Out-of-scope:** `<path>` — <what must also change there>

Field rules:

- `**Location:**` — repo-relative `path:line` or `path:start-end`. It is where the fix goes.
- `**Endpoints:**` — INTEGRATION findings only, and mandatory for them: both sides of the relationship.
- `**Context:**` — copied verbatim from the file. Synthesis checks it against the source and drops
  findings whose excerpt cannot be found, so never paraphrase it.
- `**Out-of-scope:**` — optional, LOCAL findings only; at most one line per other path. This is how a
  LOCAL reviewer hands a cross-file consequence to the INTEGRATION pass instead of chasing it.
- Use the fence language of the file (`rust`, `sql`, `toml`, `yaml`).

Fields added later, never by reviewers:

- `**Also at:**` `<location>` (<domain>) — added by synthesis when it merges duplicates.
- `**Carried:**` `<feedback file>` — added by synthesis when it carries an open finding forward.
- `**Applied:**` — added by the implementator when what it did differs from `**Fix:**`.
- `**Blocked:**` — added by the implementator when it could not fix the finding.

`[ ]` = open, `[x]` = fixed. **Only the implementator flips checkboxes.**

## 3. Severity

| Severity | Meaning in this repo |
|:--|:--|
| **Critical** | Data loss or corruption; duplicate or lost webhook delivery; auth bypass on the admin API; signature forgery or non-constant-time verify; secret written to logs; SSRF to internal addresses |
| **High** | Correctness bug on a reachable path (wrong retry/lock/backoff semantics, cursor/sweep gap, panic in library code); migration that breaks rolling deploys; hot-path performance bug |
| **Medium** | Missing error-branch test; idiom or maintainability issue with a real cost; config not validated; docs that now lie |
| **Low** | Polish, naming, minor hardening |

Do not inflate severity to get attention, and do not soften it to be polite. If you cannot describe a
concrete failure scenario, it is not above Medium.

## 4. Categories (this repo)

`Security` · `Correctness` · `Concurrency` · `Performance` · `Idiom` · `Migration` · `Testing` · `Config` · `Integration`

## 5. Synthesized feedback file (`iter-<N>.md`, `final.md`, `final-<K>.md`)

    # Code Review — <pass>

    **Target:** <target as typed, or "diff vs <base>">
    **Scope:** <N> files · mode <full | diff | regression>
    **Date:** <YYYY-MM-DD>

    ## Summary

    - Total findings: <N> (carried: <C>, new: <M>)
    - Critical: <a> | High: <b> | Medium: <c> | Low: <d>

    ## Findings

    <finding blocks, renumbered F1..Fn in priority order>

    ## Dropped

    <optional — one line per finding synthesis discarded, with the reason>

## 6. Counting

Always count open findings with:

    awk '/^### \[ \]/{n++} END{print n+0}' <file>

Never `grep -c … || echo 0` — on a zero-match file `grep -c` prints `0` **and** exits 1, so the
fallback fires and two lines come out, exactly in the "clean" case that decides whether to commit.
