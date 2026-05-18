# Code Review — PR #8 (pre-release branch, follow-up review)

**Date:** 2026-05-18T18:20:06Z
**Branch:** pre-release
**Reviewed by:** Claude (review command)
**Scope:** Full `main..pre-release` diff for PR #8 — 6 commits, 8 files (`.gitignore`, `code-review/2026-05-18_pre-release_pr-8.md`, `crates/bin/src/main.rs`, `crates/core/src/repo.rs`, `crates/core/src/scheduler.rs`, `docker/Dockerfile`, `examples/config.minimal.toml`, `rust-toolchain.toml`).

---

## Findings

### Finding 1 — Rust version is pinned in two independent files; silent drift hazard

| Field | Value |
|-------|-------|
| **File:Line** | `docker/Dockerfile:4`, `rust-toolchain.toml:2` |
| **Severity** | Medium |
| **Category** | Config / Reproducibility |

**Problem**

The Rust toolchain version now lives in two files that must be kept in lock-step:

- `rust-toolchain.toml` pins `channel = "1.88.0"` — consumed by `cargo` on the host when invoked from anywhere inside the workspace.
- `docker/Dockerfile` pins `FROM rust:1.88.0-bookworm` — sets the toolchain inside container builds.

`rust-toolchain.toml` is **not** copied into the Docker build context. The `planner` stage runs `COPY Cargo.toml Cargo.lock ./` and `COPY crates/ crates/`; the `builder` stage repeats those plus `migrations/`, `envs/`, `.sqlx/`. The toolchain file is conspicuously absent from both. Cargo therefore never sees it during container builds, and the container always uses whatever rustc the base image ships with.

Today both pins read `1.88.0`, so they agree. The hazard is the next bump: anyone who upgrades `rust-toolchain.toml` to `1.89.0` and forgets the Dockerfile will get a green local build, a green CI (which uses rust-toolchain.toml via rustup), and a stale 1.88.0 inside the container — exactly the kind of "works on my machine" mismatch the Fix 0 commit message was trying to eliminate.

**Context** (relevant lines as they exist today)

```dockerfile
# docker/Dockerfile:1-7 — note: no `COPY rust-toolchain.toml ./`
# syntax=docker/dockerfile:1

# ── Stage 1: install cargo-chef ───────────────────────────────────────────────
FROM rust:1.88.0-bookworm AS chef
RUN cargo install --locked cargo-chef --version 0.1.68
WORKDIR /build
```

```toml
# rust-toolchain.toml — single source of truth on the host, ignored by Docker
[toolchain]
channel = "1.88.0"
components = ["rustfmt", "clippy"]
```

**Recommended fix**

Copy `rust-toolchain.toml` into the builder context and let rustup honor it; the base image tag then only governs which toolchain is pre-warmed in the layer cache. The Dockerfile diff is minimal:

```dockerfile
# syntax=docker/dockerfile:1

# Pre-warm with the same patch version pinned in rust-toolchain.toml so the
# rustup install in the next stage is a no-op on a clean build. Keep this tag
# in sync with rust-toolchain.toml; the COPY below is the actual source of truth.
FROM rust:1.88.0-bookworm AS chef
RUN cargo install --locked cargo-chef --version 0.1.68
WORKDIR /build

# ── Stage 2: compute dependency recipe ───────────────────────────────────────
FROM chef AS planner
COPY rust-toolchain.toml ./
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
RUN cargo chef prepare --recipe-path recipe.json

# ── Stage 3: compile dependencies only ───────────────────────────────────────
FROM chef AS builder
ENV SQLX_OFFLINE=true
COPY rust-toolchain.toml ./
COPY --from=planner /build/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

COPY rust-toolchain.toml ./
COPY Cargo.toml Cargo.lock ./
COPY crates/        crates/
COPY migrations/    migrations/
COPY envs/          envs/
COPY .sqlx/         .sqlx/
RUN cargo build --release --bin outbox-dispatcher
```

**Why this fix**

With `rust-toolchain.toml` inside the build context, `cargo` invokes `rustup` to install the pinned channel before compiling. If the file matches the base-image toolchain, it is a no-op; if it diverges, rustup transparently installs the correct version. The base-image tag becomes a cache-warming optimisation rather than a parallel source of truth, removing the drift class entirely. The added `COPY rust-toolchain.toml` invalidates the cache only when the toolchain pin actually changes — same trigger as a Cargo.lock bump — so the layer-cache cost is negligible.

---

### Finding 2 — `next_sleep`'s first-tick-now contract is undocumented if the queue is large

| Field | Value |
|-------|-------|
| **File:Line** | `crates/bin/src/main.rs:540-610` |
| **Severity** | Low |
| **Category** | Idiom / Correctness |

**Problem**

The new `next_sleep = Duration::ZERO` pattern correctly runs the first sample immediately so the very first Prometheus scrape sees real data instead of empty series. The comment explains the *intent* well:

> Run the first sample immediately so Prometheus has data on the very first scrape after process start; subsequent cycles sleep `interval`.

But the implementation has a less-obvious property worth a sentence: because `next_sleep` is only set to `interval` *after* the select fires, a `repo.fetch_stats()` call that itself takes >`interval` (e.g. a heavy `fetch_stats` against a backlogged DB) will cause the next iteration's `sleep(interval)` to fire immediately too — the loop catches up at full speed rather than skewing the schedule by the overrun. This is the conventional "wall-clock cadence vs work-duration cadence" trade-off, and it's the right choice for a sampler (we'd rather miss-skewed cadence than fall behind permanently), but neither the code nor the comment names it.

This is purely a documentation gap; the behaviour is correct.

**Context** (`crates/bin/src/main.rs:540-555`)

```rust
async fn run_stats_sampler(repo: Arc<dyn Repo>, interval: Duration, shutdown: CancellationToken) {
    // Track callbacks seen on the previous tick so we can zero out stale series
    // when a callback drains to zero and disappears from fetch_stats results.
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
        // ...
```

**Recommended fix**

Expand the existing comment to name both contracts in one place:

```rust
async fn run_stats_sampler(repo: Arc<dyn Repo>, interval: Duration, shutdown: CancellationToken) {
    // Track callbacks seen on the previous tick so we can zero out stale series
    // when a callback drains to zero and disappears from fetch_stats results.
    let mut last_callbacks: HashSet<String> = HashSet::new();
    // Run the first sample immediately so Prometheus has data on the very first
    // scrape after process start; subsequent cycles sleep `interval`. The sleep
    // is between iterations (not on a wall-clock schedule), so a fetch_stats
    // call that overruns `interval` causes the next iteration to fire as soon
    // as the previous one returns — preferable to drifting permanently behind.
    let mut next_sleep = Duration::ZERO;
```

**Why this fix**

Stating both invariants (first-tick-now + overrun-collapses-to-immediate) up front saves future maintainers from re-deriving the cadence model — and from "fixing" it by rate-limiting in a way that would actually reintroduce drift.

---

### Finding 3 — Per-PR review artifact committed to the repo with no automated lifecycle

| Field | Value |
|-------|-------|
| **File:Line** | `code-review/2026-05-18_pre-release_pr-8.md` (new file, 185 lines) |
| **Severity** | Low |
| **Category** | Repository hygiene |

**Problem**

The PR commits a self-review artifact (`code-review/2026-05-18_pre-release_pr-8.md`) generated by the previous `/review` invocation. The file is per-PR and frozen in time — it describes the state of the diff *before* commits 563a6fa and 9c0cf0b. The "DONE" markers in its summary table are accurate as of the merge, but the file will not be updated when the code drifts, and future readers will have to cross-reference commit hashes to know which findings are still load-bearing.

Three options, in order of how invasive they are:

1. **Status quo + ignore future artifacts.** Add `code-review/` to `.gitignore` and let the directory stay local-only. (`code-review/2026-05-18_pre-release_pr-8.md` would need to be removed from this PR or in a follow-up.) The `/review` command writes there by convention regardless of whether the directory is tracked.
2. **Move artifacts to PR descriptions or the GH PR Files-changed conversation thread.** Same content, more discoverable, lives next to the merge button, naturally rots when the PR is closed.
3. **Keep tracking, but add a `README.md` to `code-review/`** documenting that files are immutable historical artifacts and pointing readers at `git log` for the actually-current state.

Option 1 is what most Rust projects do for ephemeral review notes; option 3 is reasonable if the directory is being kept on purpose as an audit trail.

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

…and either remove the committed file from this PR or follow up with a delete commit.

**Why this fix**

Tracked review artifacts duplicate information that already lives in commit messages and the PR conversation, but unlike those they're never regenerated when code changes. Removing them from version control eliminates the maintenance burden without losing any signal — the `/review` command still produces them locally for the author to inspect before pushing.

---

## Other observations (no finding written)

- **Fix 5 final form is correct.** `run_migrations` ends up at the textbook three lines (`MIGRATOR.run(pool).await.context(...)?`). The interim manual `pg_advisory_lock` wrapper that the first review of this PR called out was correctly removed in commit 9c0cf0b, and the resulting code matches the CLAUDE.md guidance verbatim: "Do **not** wrap `MIGRATOR.run` manually with `pg_advisory_lock` via `.execute(pool)` — the pool hands out a different connection each call, so the lock is held on a connection that no longer participates in the migration." Clean.
- **Fix 2 (scheduler error backoff)** mirrors the canonical shutdown path at `crates/core/src/scheduler.rs:129-134` — same `biased` ordering, same `listener_status.store(false, Ordering::Release)`, same metric reset, same `return Ok(())`. No drift between the two cancellation handlers.
- **Fix 3 + Fix 4 (`crates/core/src/repo.rs:374-397`)** are surgical and correct. `metrics::stage::DISPATCH` (defined at `crates/core/src/metrics.rs:74-76`) is the right label for the histogram, and `Error::Database(db_err)` propagation lets `dispatch_due`'s caller log + skip the cycle instead of silently leaking a poison-pill row. The trade-off — bailing the rest of the batch on a transient UPDATE failure — is sound because the unlocked SELECT means the un-processed rows will simply be re-fetched on the next wake.
- **`shutdown_main.cancel()` on the Ok path** is intentionally idempotent. `CancellationToken::cancel` is a no-op once the token is cancelled; the comment at `crates/bin/src/main.rs:319-322` documents why this is safe. No issue.
- **`format!("…{db_version}…")` argument inlining at `crates/bin/src/main.rs:380-384`** is the canonical Rust 2021+ form and matches what `cargo fmt` / `clippy::uninlined_format_args` would prefer.
- **Suggested verification before merge:** the mandatory post-change sequence (`cargo fmt --all` + `cargo check --workspace` + `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace`) is clean locally on this branch as of the review. `cargo test --workspace` was not re-run as part of this review pass; worth a final green run before tagging v1.0.0.

---

## Summary

| # | Title | File:Line | Severity | Category | Status | Notes |
|---|-------|-----------|----------|----------|--------|-------|
| 1 | Rust toolchain pinned in both Dockerfile and rust-toolchain.toml; silent drift hazard | `docker/Dockerfile:4`, `rust-toolchain.toml:2` | Medium | Config / Reproducibility | TODO | |
| 2 | Stats sampler `next_sleep` first-tick contract under-documented | `crates/bin/src/main.rs:540-555` | Low | Idiom / Correctness | TODO | |
| 3 | Per-PR review artifact committed to repo with no lifecycle | `code-review/2026-05-18_pre-release_pr-8.md` | Low | Repository hygiene | TODO | |

> **Instructions for the implementing LLM:**
> - Change `TODO` to `DONE` once a finding is fully addressed.
> - If a finding is intentionally skipped or cannot be applied, change `TODO` to `SKIPPED` and add a short reason in the **Notes** column.
> - Do not delete rows — the table is the authoritative implementation log.
