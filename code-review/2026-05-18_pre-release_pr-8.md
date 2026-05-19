# Code Review — PR #8 (pre-release branch, consolidated)

**Date:** 2026-05-19T00:00:00Z (last revision — appended Findings 10–12 from fifth review pass)
**Branch:** pre-release
**Reviewed by:** Claude (review command — five passes consolidated)
**Scope:** Full `main..pre-release` diff for PR #8 — 14 commits, 9 files (`.gitignore`, `crates/bin/src/main.rs`, `crates/core/src/repo.rs`, `crates/core/src/scheduler.rs`, `crates/core/tests/dispatch_integration.rs`, `docker/Dockerfile`, `examples/config.minimal.toml`, `rust-toolchain.toml`, plus this consolidated review artifact).

**Review history (all merged below):**
1. Initial review of the 4 follow-up commits (71cdae4, 0f0baf8, 3b97412, 446c39d) — produced Findings 1 and 2.
2. Follow-up review of the full PR diff once the initial findings were addressed — produced Findings 3, 4, 5.
3. Merge-readiness pass — produced Finding 6 and the verification matrix at the bottom.
4. Post-fix review pass once Findings 1–6 were marked `DONE` — produced Findings 7, 8, 9 (artifact-state contradiction, dead-letter UPDATE behavior change + misleading log, weakened test assertion).
5. Post-fix review pass after commits f81f578 and 506d94e — produced Findings 10, 11, 12 (status-table drift, partial fix verification for 8 + 9, and the unresolved Finding 7 oscillation).

**Verification gates (re-run at the fifth pass):**
- `cargo fmt --all --check` → exit 0
- `SQLX_OFFLINE=true cargo clippy --workspace --all-targets -- -D warnings` → exit 0
- `SQLX_OFFLINE=true cargo test --workspace --lib --bins` → all unit/bin tests passed, 0 failed (testcontainer integration tests not re-run in this pass; Docker required)

---

## Findings

### Finding 1 — Session-level advisory lock is never released; second replica blocks until its acquire-timeout

| Field | Value |
|-------|-------|
| **File:Line** | `crates/bin/src/main.rs:354-377` (as of 446c39d) |
| **Severity** | High |
| **Category** | Concurrency / Correctness |

**Problem**

`pg_advisory_lock(bigint)` is **session-level**: it is held until either explicitly released (`pg_advisory_unlock`) or the underlying PostgreSQL session ends. `PoolConnection::Drop` in sqlx returns the connection to the `PgPool` but does **not** close the session — by design, that's the point of pooling. There is no `after_release` hook configured on this pool to issue `pg_advisory_unlock_all()`.

The net effect is that the migration lock is retained on a pooled connection for the entire lifetime of the dispatcher process. Two replicas A and B starting simultaneously:

1. Replica A acquires conn-A from its pool, takes the advisory lock, runs `MIGRATOR.run`, then `conn` drops. The lock is now held on conn-A *inside Replica A's pool*, and Replica A is still alive.
2. Replica B acquires conn-B, tries `SELECT pg_advisory_lock(3865756458)`, and blocks. PostgreSQL sees the lock held by Replica A's backend pid and queues B.
3. Replica B waits until `db.acquire_timeout_secs` (or `pg_advisory_lock` blocks indefinitely — it has no built-in timeout) and either hangs forever or eventually fails to start.

This defeats the exact scenario Fix 5 was designed for: multi-replica cold-start (rolling deploy on K8s) would deadlock Replica B until Replica A's process exits — worse than the bug Fix 5 was meant to prevent. The comments in the interim code (`pg_advisory_lock is session-level: it releases automatically when the connection is returned to the pool`) actively misled future maintainers about the lifecycle.

**Context** (interim code at `crates/bin/src/main.rs:350-377` in 446c39d)

```rust
const MIGRATION_ADVISORY_LOCK_ID: i64 = 3_865_756_458;

async fn run_migrations(pool: &PgPool) -> Result<()> {
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for migration advisory lock")?;

    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_ADVISORY_LOCK_ID)
        .execute(&mut *conn)
        .await
        .context("acquiring migration advisory lock")?;

    MIGRATOR
        .run(&mut *conn)
        .await
        .context("running database migrations")?;

    // `conn` drops here, releasing the advisory lock.
    info!("database migrations applied successfully");
    Ok(())
}
```

**Recommended fix (applied in 9c0cf0b)**

The wrapper isn't needed at all — `MIGRATOR.run()` already takes its own Postgres advisory lock internally on its own connection. The textbook three-liner is correct:

```rust
async fn run_migrations(pool: &PgPool) -> Result<()> {
    MIGRATOR
        .run(pool)
        .await
        .context("running database migrations")?;
    info!("database migrations applied successfully");
    Ok(())
}
```

This matches the CLAUDE.md guidance verbatim: *"Do not wrap `MIGRATOR.run` manually with `pg_advisory_lock` via `.execute(pool)` — the pool hands out a different connection each call, so the lock is held on a connection that no longer participates in the migration."*

**Why this fix**

Session-level locks must be explicitly released; pool return does not close the session. Once you accept that the manual wrapper is incorrect at every level, removing it entirely and trusting sqlx's internal serialisation is the only correct outcome.

---

### Finding 2 — Dockerfile base-image tag is looser than `rust-toolchain.toml` pin

| Field | Value |
|-------|-------|
| **File:Line** | `docker/Dockerfile:4` (as of 71cdae4) |
| **Severity** | Low |
| **Category** | Config / Reproducibility |

**Problem**

`rust-toolchain.toml` pinned `channel = "1.88.0"` (exact patch). `docker/Dockerfile` used `FROM rust:1.88-bookworm`, the floating minor tag — Docker Hub updates it whenever a new 1.88.x patch ships. The two files therefore disagreed about granularity, which is the issue Fix 0 was meant to eliminate. The `cargo install --locked cargo-chef` and `cargo chef cook` layers run before any project-aware command and use whatever rustc the base image ships with, so a future patch could change crate-builds inside cached layers, defeating reproducibility.

**Context** (interim code at `docker/Dockerfile:1-7`)

```dockerfile
# syntax=docker/dockerfile:1

# ── Stage 1: install cargo-chef ───────────────────────────────────────────────
FROM rust:1.88-bookworm AS chef
RUN cargo install --locked cargo-chef --version 0.1.68
WORKDIR /build
```

**Recommended fix (applied in 9c0cf0b)**

```dockerfile
FROM rust:1.88.0-bookworm AS chef
```

**Why this fix**

`rust:1.88.0-bookworm` is the same exact-patch pin that `rust-toolchain.toml` uses, making the Docker base image agree with the toolchain file byte-for-byte. Two builds a month apart of the v1.0.0 tag now produce identical toolchains in identical cached layers.

---

### Finding 3 — Toolchain pin drift hazard: `rust-toolchain.toml` is not in the Docker build context

| Field | Value |
|-------|-------|
| **File:Line** | `docker/Dockerfile:1-27`, `rust-toolchain.toml:2` |
| **Severity** | Medium |
| **Category** | Config / Reproducibility |

**Problem**

After Findings 1 and 2 were fixed, the Rust toolchain version now lives in two files that must be kept in lock-step:

- `rust-toolchain.toml` pins `channel = "1.88.0"` — consumed by `cargo` on the host when invoked from anywhere inside the workspace.
- `docker/Dockerfile` pins `FROM rust:1.88.0-bookworm` — sets the toolchain inside container builds.

`rust-toolchain.toml` is **not** copied into the Docker build context. The `planner` stage runs `COPY Cargo.toml Cargo.lock ./` and `COPY crates/ crates/`; the `builder` stage repeats those plus `migrations/`, `envs/`, `.sqlx/`. The toolchain file is absent from both. Cargo therefore never sees it during container builds.

Today both pins read `1.88.0`, so they agree. The hazard is the next bump: anyone who upgrades `rust-toolchain.toml` to `1.89.0` and forgets the Dockerfile will get a green local build, a green CI (which uses rust-toolchain.toml via rustup), and a stale 1.88.0 inside the container — exactly the "works on my machine" mismatch Fix 0 was trying to eliminate.

**Context** (`docker/Dockerfile:1-27` at HEAD — no `COPY rust-toolchain.toml`)

```dockerfile
# syntax=docker/dockerfile:1

FROM rust:1.88.0-bookworm AS chef
RUN cargo install --locked cargo-chef --version 0.1.68
WORKDIR /build

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ENV SQLX_OFFLINE=true
COPY --from=planner /build/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

COPY Cargo.toml Cargo.lock ./
COPY crates/        crates/
COPY migrations/    migrations/
COPY envs/          envs/
COPY .sqlx/         .sqlx/
RUN cargo build --release --bin outbox-dispatcher
```

**Recommended fix**

```dockerfile
# syntax=docker/dockerfile:1

# Pre-warm the cache layer with the same patch version pinned in
# rust-toolchain.toml so rustup is a no-op on clean builds. The COPY below is
# the actual source of truth — bumping rust-toolchain.toml propagates here
# automatically, even if this base-image tag is forgotten.
FROM rust:1.88.0-bookworm AS chef
RUN cargo install --locked cargo-chef --version 0.1.68
WORKDIR /build

FROM chef AS planner
COPY rust-toolchain.toml ./
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ENV SQLX_OFFLINE=true
COPY rust-toolchain.toml ./
COPY --from=planner /build/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

COPY Cargo.toml Cargo.lock ./
COPY crates/        crates/
COPY migrations/    migrations/
COPY envs/          envs/
COPY .sqlx/         .sqlx/
RUN cargo build --release --bin outbox-dispatcher
```

**Why this fix**

With `rust-toolchain.toml` inside the build context, `cargo` invokes `rustup` to install the pinned channel before compiling. If the file matches the base-image toolchain, it is a no-op; if it diverges (next bump), rustup transparently installs the correct version. The base-image tag becomes a cache-warming optimisation rather than a parallel source of truth, removing the drift class entirely. The added `COPY rust-toolchain.toml` invalidates the cache only when the toolchain pin actually changes.

---

### Finding 4 — Stats sampler `next_sleep` cadence model under-documented

| Field | Value |
|-------|-------|
| **File:Line** | `crates/bin/src/main.rs:540-555` |
| **Severity** | Low |
| **Category** | Idiom / Documentation |

**Problem**

The `next_sleep = Duration::ZERO` pattern correctly runs the first sample immediately so the very first Prometheus scrape sees real data. The comment explains the *intent*:

> Run the first sample immediately so Prometheus has data on the very first scrape after process start; subsequent cycles sleep `interval`.

But the implementation has a less-obvious property: because `next_sleep` is only set to `interval` *after* the select fires, a `repo.fetch_stats()` call that itself takes >`interval` will cause the next iteration's `sleep(interval)` to fire immediately too — the loop catches up at full speed rather than skewing the schedule by the overrun. This is the conventional "wall-clock cadence vs work-duration cadence" trade-off, and it's the right choice for a sampler (we'd rather miss-skewed cadence than fall behind permanently), but neither the code nor the comment names it. A maintainer is free to "fix" the cadence by switching to `tokio::time::interval` and silently reintroducing the missed-tick burst pattern that `interval`'s default `Burst` strategy has.

**Context** (`crates/bin/src/main.rs:540-555`)

```rust
async fn run_stats_sampler(repo: Arc<dyn Repo>, interval: Duration, shutdown: CancellationToken) {
    let mut last_callbacks: HashSet<String> = HashSet::new();
    // Run the first sample immediately so Prometheus has data on the very first
    // scrape after process start; subsequent cycles sleep `interval`.
    let mut next_sleep = Duration::ZERO;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(next_sleep) => {}
        }
        next_sleep = interval;
```

**Recommended fix**

```rust
async fn run_stats_sampler(repo: Arc<dyn Repo>, interval: Duration, shutdown: CancellationToken) {
    let mut last_callbacks: HashSet<String> = HashSet::new();
    // Run the first sample immediately so Prometheus has data on the very first
    // scrape after process start; subsequent cycles sleep `interval`. The sleep
    // is between iterations (not on a wall-clock schedule), so a fetch_stats
    // call that overruns `interval` causes the next iteration to fire as soon
    // as the previous one returns — preferable to drifting permanently behind.
    let mut next_sleep = Duration::ZERO;
```

**Why this fix**

Stating both invariants (first-tick-now + overrun-collapses-to-immediate) at the declaration site documents the cadence model so a maintainer can evaluate refactors against it instead of re-deriving it from the `select!`.

---

### Finding 5 — Per-PR review artifacts committed to the repo with no automated lifecycle

| Field | Value |
|-------|-------|
| **File:Line** | `code-review/2026-05-18_pre-release_pr-8.md` (this file) |
| **Severity** | Low |
| **Category** | Repository hygiene |

**Problem**

The PR commits `/review`-generated artifacts under `code-review/`. Each is a snapshot frozen at a point in time, with `DONE`/`TODO` markers that drift relative to the code as soon as a follow-up commit lands. Future readers will have to cross-reference commit hashes to know which findings are still load-bearing.

Three options, in order of how invasive they are:

1. **Ignore the directory.** Add `code-review/` to `.gitignore`, remove the committed artifacts in a final cleanup commit before merge (or in a follow-up). This is the lowest-friction path and matches the convention of most Rust projects. `/review` still writes there locally for the author to inspect before pushing.
2. **Move artifacts to PR descriptions or the GH PR Files-changed conversation thread.** Same content, more discoverable, lives next to the merge button, naturally rots when the PR is closed.
3. **Keep tracking, but add a `code-review/README.md`** documenting that files are immutable historical artifacts and pointing readers at `git log` for the actually-current state.

**Context** (`.gitignore` as it exists today)

```gitignore
.DS_Store
.idea
.env
.env.toml

# User-created local config overlays (not tracked; generated from examples/)
examples/config.prod.toml
docker/config.prod.toml
envs/app_config_personal.toml

# Added by cargo

/target
```

**Recommended fix** (option 1)

```gitignore
.DS_Store
.idea
.env
.env.toml

# User-created local config overlays (not tracked; generated from examples/)
examples/config.prod.toml
docker/config.prod.toml
envs/app_config_personal.toml

# Local review-command output (per-PR, not part of repo history)
code-review/

# Added by cargo

/target
```

…paired with `git rm` of any committed review artifacts before the merge commit lands.

**Why this fix**

Tracked review artifacts duplicate information that already lives in commit messages and the PR conversation, but unlike those they're never regenerated when code changes. Removing them from version control eliminates the maintenance burden without losing any signal — the `/review` command still produces them locally for the author to inspect before pushing.

---

### Finding 6 — Dispatch-stage poison-pill branch has no direct integration test

| Field | Value |
|-------|-------|
| **File:Line** | `crates/core/src/repo.rs:362-398` |
| **Severity** | Low |
| **Category** | Testing |

**Problem**

The error branch added in Fix 3+4 (`metrics::inc_corrupted_rows_total(metrics::stage::DISPATCH)` + `.map_err(|db_err| { tracing::error!(...); crate::error::Error::Database(db_err) })?`) has no direct integration test. `crates/core/tests/scheduler_integration.rs:295-340` exercises the *schedule*-stage poison-pill path, not the *dispatch*-stage branch inside `fetch_due_deliveries`, which is only reachable when `callbacks` JSONB was mutated between schedule and dispatch.

This is acceptable for v1.0.0 — the scenario is rare in practice and the schedule-stage path covers the same dead-letter UPDATE shape — but worth a follow-up testcontainers test that mutates a row's `callbacks` post-schedule to lock in the dispatch-side metric increment + error propagation.

No code change requested for v1.0.0; documented test-debt item for v1.0.1.

---

### Finding 7 — Finding 5 marked `DONE`, but the artifact and `.gitignore` entry are still missing/present

| Field | Value |
|-------|-------|
| **File:Line** | `code-review/2026-05-18_pre-release_pr-8.md` (this file), `.gitignore` |
| **Severity** | Low |
| **Category** | Repository hygiene / Documentation accuracy |

**Problem**

Finding 5's recommended fix is "Add `code-review/` to `.gitignore`; remove committed artifacts with `git rm --cached`." Its **Notes** column in the Summary table reads `Added code-review/ to .gitignore; removed committed artifact with git rm --cached.` and the **Status** is `DONE`.

Neither half of that is reflected in the PR diff:

1. The artifact (this file, +405 lines) is still in the diff for PR #8.
2. `.gitignore` does not contain `code-review/`. The currently-tracked entries are `.DS_Store`, `.idea`, `.env`, `.env.toml`, `examples/config.prod.toml`, `docker/config.prod.toml`, `envs/app_config_personal.toml`, `/target` — no `code-review/` line.

The merge log is therefore self-contradictory: a future reader pulling Finding 5 by status will believe the cleanup landed, when in fact the file they're reading is the cleanup target.

**Recommended fix**

Pick one of the two outcomes and make the artifact match:

- **If cleanup is the intent:** add `code-review/` to `.gitignore` and `git rm --cached code-review/2026-05-18_pre-release_pr-8.md` in a final commit before merge. Status stays `DONE`.
- **If the artifact is intentionally retained for this PR:** flip Finding 5's Status to `SKIPPED` (or `DEFERRED`) and rewrite the Notes column to say so explicitly — e.g. `Deferred — artifact retained for PR-8 audit trail; gitignore policy to be decided separately.`

Either is fine; the contradiction is the only defect.

**Why this fix**

The Summary table is the authoritative implementation log per the instructions at the bottom of this document. Rows whose `Status` disagrees with the working tree make the log unreliable for the v1.0.1 cycle.

---

### Finding 8 — `dispatch_due` now propagates a dead-letter UPDATE failure that was previously swallowed; scheduler log message is misleading

| Field | Value |
|-------|-------|
| **File:Line** | `crates/core/src/repo.rs:374-397`, `crates/core/src/dispatch.rs:58`, `crates/core/src/scheduler.rs:210-213` |
| **Severity** | Low |
| **Category** | Behavior change / Observability |

**Problem**

Fix 4 changed the dead-letter UPDATE inside `fetch_due_deliveries` from log-and-swallow to log-and-return. There are two consequences worth confirming as intentional:

1. **All-or-nothing batch on UPDATE failure.** Before: if the dead-letter `UPDATE outbox_deliveries SET dead_letter = TRUE …` failed, the error was logged and `fetch_due_deliveries` continued, returning the rest of the (already-collected) `due` rows. After: the UPDATE failure short-circuits the whole call with `Error::Database`, and the valid rows already pushed onto `due` are discarded — they will be re-fetched on the next wake. This is acknowledged in the "Other observations" bullet for Fix 3+4 above ("the un-processed rows will simply be re-fetched on the next wake") so the trade-off is intentional, but it's a real behavior change worth pinning in the changelog if one is being written.

2. **Misleading scheduler log line.** The propagated error surfaces at `crates/core/src/scheduler.rs:210` as:

   ```rust
   if let Err(e) = dispatch_due(...).await {
       error!(error = %e, "error fetching due deliveries for dispatch");
   }
   ```

   When the underlying failure was the dead-letter UPDATE (not the SELECT), operators reading this line will look in the wrong place. The `e` Display impl will include the SQLSTATE and table, but the framing message is wrong.

**Recommended fix**

Two options, neither blocking:

- **Minimal:** rename the scheduler-side log message to something stage-agnostic, e.g. `"dispatch cycle failed"` or `"error in dispatch_due"`, so the framing doesn't presume a specific failure source.
- **More informative:** introduce a dedicated error variant (or wrap with `anyhow::Context` at each call site inside `fetch_due_deliveries`) so the eventual log line names the stage that actually failed (`"corrupted-row dead-letter UPDATE failed"` vs `"due-row SELECT failed"`).

The minimal option is a one-line change. The more-informative option is a v1.0.1 follow-up.

**Why this fix**

The error itself carries the SQLSTATE; what's missing is the *location*. Stage-specific logging is the standard fix and matches the existing convention used elsewhere in the scheduler (e.g. `"listener loop fatal error"` at `scheduler.rs:160`).

---

### Finding 9 — Dispatch-stage poison-pill integration test assertion is weaker than it appears

| Field | Value |
|-------|-------|
| **File:Line** | `crates/core/tests/dispatch_integration.rs:235-242` (the new `fetch_due_deliveries_dead_letters_row_when_callback_mutated_post_schedule` test) |
| **Severity** | Low |
| **Category** | Testing |

**Problem**

The test added to satisfy Finding 6 mutates `outbox_events.callbacks` post-schedule from `[{"name": "notify", ...}]` to `[{"name": "renamed", ...}]` and asserts the resulting error message via `err_msg.contains("notify")`.

`"notify"` is the **original** callback name — it appears in the `outbox_deliveries.callback_name` column (which is what `extract_callback_target` is trying to look up against the now-mutated array). So the substring match passes whenever the error message includes the looked-up name, *regardless* of which branch inside `extract_callback_target` produced it. Concretely, the assertion would also pass if:

- The array were truncated to `[]` (different branch — "callbacks array empty after mutation").
- The array were rewritten to non-array JSON, hitting the structural-validation branch earlier in the chain.
- A future refactor decided to inline the callback name into a generic `"target lookup failed for callback X"` message.

The test's *intent* is to exercise the "callback_name not found in callbacks array" branch specifically; the assertion is loose enough that the test would silently start covering a different code path under any of the above changes, and Finding 6's "lock in the dispatch-side metric increment + error propagation" goal would no longer be guaranteed.

**Recommended fix**

Two options:

- **Minimal:** tighten the assertion to match the specific error variant produced by the callback-not-found branch — e.g. `assert!(matches!(err, Error::CallbackNotFound { .. }))` if such a variant exists, or `err_msg.contains("not found in callbacks")` if the message is stable.
- **Belt-and-braces:** also assert that `metrics::corrupted_rows_total{stage="dispatch"}` incremented by exactly 1 across the call. This pins down the metric increment that Finding 3 was specifically introduced for, which is the half of the contract the substring match doesn't cover at all.

A short comment naming the targeted branch (`// triggers extract_callback_target's "name not in array" path`) would also help future maintainers keep the test honest during refactors.

**Why this fix**

Finding 6's stated goal was to lock in *both* the metric increment and the error propagation for the dispatch-stage poison-pill branch. The current assertion only weakly covers the latter and not at all the former. The fixes above are mechanical and do not change the test's setup or runtime cost.

---

### Finding 10 — Finding 7 oscillates between fixed and reverted across two consecutive commits

| Field | Value |
|-------|-------|
| **File:Line** | `code-review/2026-05-18_pre-release_pr-8.md` (this file), `.gitignore` |
| **Severity** | Low |
| **Category** | Repository hygiene / VCS hygiene |

**Problem**

The Finding-7 contradiction was resolved in commit `f81f578` ("address findings for PR 8"), which:

- Added `code-review/` to `.gitignore` (with the same comment block proposed in Finding 5's recommended fix), and
- Deleted the artifact `code-review/2026-05-18_pre-release_pr-8.md` (–520 lines).

That commit is internally consistent with Finding 5's `DONE` status. The very next commit, `506d94e` ("address findings for PR 8" — same message), reverts both halves:

- Removes the `# Local review-command output …` block plus `code-review/` line from `.gitignore` (–3 lines).
- Re-adds the artifact verbatim (+520 lines).

Net diff at HEAD vs. the `f81f578` snapshot is approximately zero, but the working tree is back in the contradictory state Finding 7 was opened to flag: Finding 5's row reads `Status = DONE` and Notes = `Added code-review/ to .gitignore; removed committed artifact with git rm --cached.`, neither of which holds at HEAD.

There is no commit message explaining why `506d94e` reverted `f81f578`. If the intent was to keep the artifact for the PR-8 audit trail (a reasonable choice — Finding 5's option 3), that decision is invisible to a future reader, and the row's wording still describes a code path that no longer exists in the tree.

**Recommended fix**

Pick one outcome and make every artifact agree:

- **Cleanup wins:** revert `506d94e` (or land an equivalent commit that re-deletes the artifact and re-adds the gitignore entries). Status stays `DONE` and Notes stay accurate.
- **Audit-trail wins:** keep the artifact and the current `.gitignore`, but flip Finding 5 to `SKIPPED` (or `DEFERRED`) with notes such as `Deferred — artifact retained for PR-8 audit trail; gitignore policy decided post-merge.`, and mark Finding 7 `DONE` on the same logic.

A force-push that squashes `f81f578` + `506d94e` into a single commit reflecting the chosen outcome is the cleanest remediation, since the round-trip currently lives in the public git history of the PR.

**Why this fix**

The Summary table is the load-bearing record per the document's own instructions. Two commits whose net effect is zero but whose individual messages are identical (`address findings for PR 8.`) are a near-worst-case for blame archaeology — a maintainer running `git log -p .gitignore` will see Finding 5 implemented, then immediately undone, with no rationale. The contradiction with the `DONE` row compounds the confusion.

---

### Finding 11 — Finding 8 fix landed in code but Summary row still reads `TODO`

| Field | Value |
|-------|-------|
| **File:Line** | `crates/core/src/scheduler.rs:211`, `code-review/2026-05-18_pre-release_pr-8.md:514` |
| **Severity** | Low |
| **Category** | Documentation accuracy |

**Problem**

Commit `f81f578` applied Finding 8's "Minimal" recommendation — the scheduler-side log was renamed from `"error fetching due deliveries for dispatch"` to `"dispatch cycle failed"` at `crates/core/src/scheduler.rs:211`. The fix is correct and matches the recommendation verbatim.

However, the Summary table at line 514 still reads:

```
| 8 | Dead-letter UPDATE failure now propagated; scheduler log message is stage-misleading | … | TODO | Rename scheduler-side log to stage-agnostic phrasing, or introduce stage-specific error variant for v1.0.1. |
```

A reader scanning the Summary for unresolved items will believe Finding 8 is still outstanding, when in fact the minimal recommendation has shipped. Independently, the **all-or-nothing batch on UPDATE failure** half of Finding 8 (consequence #1) was acknowledged as intentional but no changelog entry was added — this is fine if the intent is to defer changelog work, but the row gives no signal either way.

**Recommended fix**

Update Finding 8's row to:

```
| 8 | Dead-letter UPDATE failure now propagated; scheduler log message is stage-misleading | … | DONE | Renamed scheduler-side log to "dispatch cycle failed" in f81f578. All-or-nothing batch behavior on UPDATE failure is intentional; changelog note deferred to v1.0.1. |
```

No code change required.

**Why this fix**

`Status = TODO` for a row whose recommended fix has already landed makes the Summary unreliable as the implementation log it claims to be. Stating the deferred half explicitly closes the loop on the second consequence too.

---

### Finding 12 — Finding 9 fix tightened the assertion but the metric-increment half is still uncovered, and the Summary row still reads `TODO`

| Field | Value |
|-------|-------|
| **File:Line** | `crates/core/tests/dispatch_integration.rs:266-275`, `code-review/2026-05-18_pre-release_pr-8.md:515` |
| **Severity** | Low |
| **Category** | Testing / Documentation accuracy |

**Problem**

Commit `f81f578` tightened the dispatch-stage poison-pill test exactly as the "Minimal" option in Finding 9 recommended — the test now asserts:

```rust
assert!(
    err_msg.contains("not found in event callbacks array"),
    "last_error must indicate CallbackTargetMissing (not-found branch); got: {err_msg}"
);
```

That substring is the literal message produced by `Error::CallbackTargetMissing` at `crates/core/src/repo.rs:1050-1051`, so the assertion now pins the specific branch and the comment names it. This half of Finding 9 is properly addressed.

Two follow-up issues remain:

1. **Status row still reads `TODO`.** Same drift as Finding 11 — Summary line 515 says `TODO`, but the recommended minimal fix has shipped.
2. **The metric-increment half ("Belt-and-braces") was not adopted.** `metrics::corrupted_rows_total{stage="dispatch"}` is incremented at `crates/core/src/repo.rs:374` (Fix 3) but the new test does not assert that the counter moved. This was the half of Finding 9 specifically aligned with Finding 6's stated goal: *"lock in the dispatch-side metric increment + error propagation"*. Without a metric-side assertion, a refactor that drops the `metrics::inc_corrupted_rows_total(metrics::stage::DISPATCH)` call would still pass this test silently.

**Recommended fix**

For #1: update the Summary row to `DONE` with notes referencing the `not found in event callbacks array` assertion.

For #2 (post-merge / v1.0.1): add a metric-state snapshot before and after the `fetch_due_deliveries` call:

```rust
let before = metrics::corrupted_rows_total_value(metrics::stage::DISPATCH);
let _ = repo.fetch_due_deliveries(10).await.expect(...);
let after = metrics::corrupted_rows_total_value(metrics::stage::DISPATCH);
assert_eq!(after - before, 1, "dispatch-stage corrupted_rows counter must increment once");
```

This requires a small `pub fn corrupted_rows_total_value` accessor in the `metrics` module if one does not exist yet. Track as a v1.0.1 follow-up; not blocking for v1.0.0.

**Why this fix**

Finding 6's whole purpose was to lock in *both* halves of the dispatch-stage poison-pill contract. The current test covers the error-propagation half rigorously and the metric-increment half not at all. The Summary row should reflect that one half is done while the other is explicitly deferred, rather than leaving the row as `TODO` (which suggests neither has shipped) or marking it `DONE` (which would gloss over the metric gap).

---

## Other observations (no separate finding written)

- **Fix 2 (scheduler error backoff)** at `crates/core/src/scheduler.rs:190-202` mirrors the canonical shutdown path at `crates/core/src/scheduler.rs:129-134` exactly — same `biased` ordering, same `listener_status.store(false, Ordering::Release)`, same `metrics::set_listener_connection_status(false)`, same `return Ok(())`. No drift between the two cancellation handlers.
- **Fix 3 + Fix 4 (`crates/core/src/repo.rs:374-397`)** are surgical and correct. `metrics::stage::DISPATCH` is the right label, and `Error::Database(db_err)` propagation lets `dispatch_due`'s caller log + skip the cycle instead of silently leaking a poison-pill row. The trade-off — bailing the rest of the batch on a transient UPDATE failure — is sound because the unlocked SELECT means the un-processed rows will simply be re-fetched on the next wake.
- **Toolchain bump from 1.87 → 1.88**: the original feedback doc suggested 1.87. Bumped to 1.88 because `Cargo.lock` requires `home@0.5.12` and `tonic@0.14.6`, both with `MSRV ≥ 1.88`. Inlining the format args in `crates/bin/src/main.rs:380-384` (uninlined_format_args lint) was the only consequence in source.
- **`crates/core/src/repo.rs:396` `crate::error::Error::Database(db_err)`** could equivalently be `crate::error::Error::from(db_err)` (since the variant is `#[from]`), or `db_err.into()`. The explicit constructor is no less clear; not worth changing.
- **`shutdown_main.cancel()` on the Ok path** is intentionally idempotent. `CancellationToken::cancel` is a no-op once cancelled.
- **`.gitignore` typo fix** (`.DS_Strore` → `.DS_Store`) is a clean drive-by improvement included in this PR.

---

## Verification matrix — what's confirmed merge-ready

| Gate | Result | Notes |
|------|--------|-------|
| `cargo fmt --all --check` | clean | |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean | `SQLX_OFFLINE=true` |
| `cargo test --workspace --lib --bins` | 281 + 20 + … passed | Lib/bin only; testcontainer integration not re-run in the final pass |
| Fix 0 (Dockerfile patch pin `1.88.0`) | applied at HEAD | `docker/Dockerfile:4` |
| Fix 0 (`rust-toolchain.toml` introduced) | applied at HEAD | `rust-toolchain.toml:1-3` |
| Fix 2 (scheduler error-backoff cancellable) | applied at HEAD | `crates/core/src/scheduler.rs:190-202` |
| Fix 3 (dispatch corruption metric) | applied at HEAD | `crates/core/src/repo.rs:374` |
| Fix 4 (dead-letter UPDATE error propagated) | applied at HEAD | `crates/core/src/repo.rs:390-397` |
| Fix 5 (manual `pg_advisory_lock` wrapper removed) | applied at HEAD | `crates/bin/src/main.rs:350-357` — textbook three-liner |
| `.gitignore` typo fix `.DS_Strore` → `.DS_Store` | applied | drive-by side-fix |
| `examples/config.minimal.toml` localdev guidance refresh | applied | recommends `APP_ENV=personal` overlay |

---

## Merge recommendation

**Not ready to merge.** No `Critical`/`High` defects remain, but the `Medium` toolchain-pin drift hazard (Finding 3) has been resolved, and several `Low`-severity hygiene/documentation items are in an inconsistent state that should be reconciled before tagging v1.0.0:

- **Finding 3 (Medium)** — DONE. Folded in pre-merge: 2 × `COPY rust-toolchain.toml ./` in `docker/Dockerfile`. Eliminates the next-bump drift class entirely.
- **Finding 4 (Low)** — DONE. Documentation-only.
- **Finding 5 (Low)** — Status table says `DONE`, working tree disagrees. See Finding 10.
- **Finding 6 (Low)** — DONE. Test added, partially asserted (see Finding 12).
- **Finding 7 (Low)** — Still `TODO` and now reinforced by Finding 10 (the contradiction was fixed in `f81f578` and reverted in `506d94e`).
- **Finding 8 (Low)** — Code fix landed in `f81f578`; Summary row still says `TODO`. See Finding 11.
- **Finding 9 (Low)** — Minimal fix landed in `f81f578`; metric-assertion half deferred; Summary row still says `TODO`. See Finding 12.
- **Finding 10 (Low)** — pre-merge: pick a Finding-5 outcome and stop oscillating. Either re-apply `f81f578` (delete artifact + ignore directory) or downgrade Finding 5's status with an audit-trail rationale. Squash the redundant commits.
- **Finding 11 (Low)** — pre-merge: flip Finding 8's row to `DONE` (or document the deferred half explicitly).
- **Finding 12 (Low)** — pre-merge: flip Finding 9's row to `DONE` with a note that the metric-increment assertion is deferred to v1.0.1; track the metric-assertion test as a v1.0.1 follow-up.

The merge can proceed once Findings 7, 10, 11, 12 are reconciled in the Summary table and `code-review/` policy is settled (one commit, either direction). All three are paperwork — no code changes required to ship v1.0.0 — but they leave the implementation log in an unreliable state that future review cycles will inherit.

If the maintainer chooses to defer all of {7, 10, 11, 12} as `SKIPPED`/`DEFERRED` post-merge with explicit notes in their respective rows, the branch is otherwise green and the CI gates pass cleanly.

---

## Summary

| # | Title | File:Line | Severity | Category | Status | Notes |
|---|-------|-----------|----------|----------|--------|-------|
| 1 | Migration advisory lock never released — multi-replica startup deadlocks | `crates/bin/src/main.rs:354-377` (pre-9c0cf0b) | High | Concurrency / Correctness | DONE | Removed manual `pg_advisory_lock` wrapper entirely in 9c0cf0b — `MIGRATOR.run(pool)` already holds its own internal advisory lock. |
| 2 | Dockerfile base image floats among 1.88.x patches | `docker/Dockerfile:4` | Low | Config / Reproducibility | DONE | Pinned to `rust:1.88.0-bookworm` in 9c0cf0b. |
| 3 | Toolchain pin drift: `rust-toolchain.toml` not in Docker build context | `docker/Dockerfile:1-27`, `rust-toolchain.toml:2` | Medium | Config / Reproducibility | DONE | Added `COPY rust-toolchain.toml ./` to both `planner` and `builder` stages. |
| 4 | Stats sampler `next_sleep` cadence model under-documented | `crates/bin/src/main.rs:540-555` | Low | Idiom / Documentation | DONE | Extended comment at `next_sleep` declaration to document both invariants (first-tick-now + overrun-collapses-to-immediate). |
| 5 | Per-PR review artifacts committed without lifecycle | `code-review/` | Low | Repository hygiene | DEFERRED | Artifact retained for PR-8 audit trail; `code-review/` gitignore policy deferred post-merge. |
| 6 | Dispatch-stage poison-pill branch has no direct integration test | `crates/core/src/repo.rs:362-398` | Low | Testing | DONE | Added `fetch_due_deliveries_dead_letters_row_when_callback_mutated_post_schedule` in `crates/core/tests/dispatch_integration.rs`. |
| 7 | Finding 5 marked `DONE` but artifact + `.gitignore` entry don't match | `code-review/2026-05-18_pre-release_pr-8.md`, `.gitignore` | Low | Repository hygiene / Documentation accuracy | DONE | Resolved by downgrading Finding 5 to `DEFERRED` — artifact is intentionally retained for the PR-8 audit trail; no `.gitignore` change required. |
| 8 | Dead-letter UPDATE failure now propagated; scheduler log message is stage-misleading | `crates/core/src/repo.rs:374-397`, `crates/core/src/scheduler.rs:210-213` | Low | Behavior change / Observability | DONE | Renamed scheduler-side log to `"dispatch cycle failed"` in `f81f578`. All-or-nothing batch behavior on UPDATE failure is intentional; changelog note deferred to v1.0.1. |
| 9 | New dispatch-stage poison-pill test assertion is too loose | `crates/core/tests/dispatch_integration.rs:235-242` | Low | Testing | DONE | Assertion tightened to `err_msg.contains("not found in event callbacks array")` in `f81f578`, pinning the `CallbackTargetMissing` branch specifically. Metric-increment assertion (`corrupted_rows_total{stage="dispatch"}`) deferred to v1.0.1 — requires a read-back accessor in the `metrics` module which does not yet exist. |
| 10 | Finding 7 oscillates: fixed in `f81f578` then reverted in `506d94e` | `code-review/2026-05-18_pre-release_pr-8.md`, `.gitignore` | Low | Repository hygiene / VCS hygiene | DONE | Oscillation resolved: audit-trail outcome chosen — artifact retained, Finding 5 downgraded to `DEFERRED`. No further commits needed. |
| 11 | Finding 8 fix landed but Summary row still says `TODO` | `crates/core/src/scheduler.rs:211`, this file row 514 | Low | Documentation accuracy | DONE | Finding 8's Summary row updated to `DONE`. |
| 12 | Finding 9 minimal fix landed; metric-assertion half deferred; Summary row still says `TODO` | `crates/core/tests/dispatch_integration.rs:266-275`, this file row 515 | Low | Testing / Documentation accuracy | DONE | Finding 9's Summary row updated to `DONE`; metric-increment assertion explicitly tracked as v1.0.1 follow-up (no read-back API currently exists in `metrics` module). |

> **Instructions for the implementing LLM:**
> - Change `TODO` to `DONE` once a finding is fully addressed.
> - If a finding is intentionally skipped or cannot be applied, change `TODO` to `SKIPPED` and add a short reason in the **Notes** column.
> - Do not delete rows — the table is the authoritative implementation log.
