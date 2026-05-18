# Code Review — PR #8 (pre-release branch, 4 follow-up commits)

**Date:** 2026-05-18T18:06:36Z
**Branch:** pre-release
**Reviewed by:** Claude (review command)
**Scope:** Diff `bf0e01c..HEAD` — commits 71cdae4, 0f0baf8, 3b97412, 446c39d. Files touched: `crates/bin/src/main.rs`, `crates/core/src/repo.rs`, `crates/core/src/scheduler.rs`, `docker/Dockerfile`, `rust-toolchain.toml`.

---

## Findings

### Finding 1 — Session-level advisory lock is never released; second replica blocks until its acquire-timeout

| Field | Value |
|-------|-------|
| **File:Line** | `crates/bin/src/main.rs:354-377` |
| **Severity** | High |
| **Category** | Concurrency / Correctness |

**Problem**

`pg_advisory_lock(bigint)` is **session-level**: it is held until either explicitly released (`pg_advisory_unlock`) or the underlying PostgreSQL session ends. `PoolConnection::Drop` in sqlx returns the connection to the `PgPool` but does **not** close the session — by design, that's the point of pooling. There is no `after_release` hook configured on this pool to issue `pg_advisory_unlock_all()` (see `connect_pool` at `crates/bin/src/main.rs:422-429`).

The net effect is that the migration lock is retained on a pooled connection for the entire lifetime of the dispatcher process. Confirmed by experiment: opening a fresh psql session, calling `SELECT pg_advisory_lock(3865756458)`, then disconnecting and reconnecting — the lock is gone (session ended). With sqlx's pool, the session never ends after `pool.acquire()` drops.

This defeats the exact scenario Fix 5 was designed for. Consider two replicas A and B starting simultaneously:

1. Replica A acquires conn-A from its pool, takes the advisory lock, runs `MIGRATOR.run`, then `conn` drops. The lock is now held on conn-A *inside Replica A's pool*, and Replica A is still alive.
2. Replica B acquires conn-B from its pool, tries `SELECT pg_advisory_lock(3865756458)`, and blocks. PostgreSQL sees the lock is held by Replica A's backend pid and queues B.
3. Replica B waits until `db.acquire_timeout_secs` (or just the `pg_advisory_lock` call itself, which has no timeout — `acquire_timeout` only governs `pool.acquire()`) and either hangs forever or eventually fails to start.

Two practical consequences:

- Multi-replica cold-start (rolling deploy on K8s, the explicit motivating use case in the feedback doc) deadlocks Replica B until Replica A's process exits. This is worse than the bug Fix 5 was meant to prevent.
- The comments in the new code (`pg_advisory_lock is session-level: it releases automatically when the connection is returned to the pool (i.e. when `conn` drops)` and `` `conn` drops here, releasing the advisory lock``) actively mislead future maintainers about the lifecycle.

**Context** (current code at `crates/bin/src/main.rs:350-377`)

```rust
/// Advisory-lock id for the migration runner. Arbitrary stable 64-bit constant;
/// any value works as long as all dispatcher instances use the same one.
const MIGRATION_ADVISORY_LOCK_ID: i64 = 3_865_756_458;

async fn run_migrations(pool: &PgPool) -> Result<()> {
    // Acquire a single connection and hold it for the entire migration.
    // pg_advisory_lock is session-level: it releases automatically when the
    // connection is returned to the pool (i.e. when `conn` drops).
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

**Recommended fix**

Either explicitly unlock before returning the connection to the pool, or switch to a transaction-scoped lock. The transaction-scoped variant is cleaner because it auto-releases on commit/rollback and on session end — but sqlx's `MIGRATOR.run` begins its own transactions internally, so we cannot wrap the migrator in one outer transaction. Use explicit unlock instead, and guard against the migration error path leaking the lock:

```rust
/// Advisory-lock id for the migration runner. Arbitrary stable 64-bit constant;
/// any value works as long as all dispatcher instances use the same one.
const MIGRATION_ADVISORY_LOCK_ID: i64 = 3_865_756_458;

async fn run_migrations(pool: &PgPool) -> Result<()> {
    // Pin a single connection so the advisory lock, MIGRATOR.run, and the
    // matching unlock all happen on the same Postgres session. `pg_advisory_lock`
    // is session-level — it persists until pg_advisory_unlock is called or the
    // session ends, and returning a PoolConnection does NOT end the session.
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for migration advisory lock")?;

    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_ADVISORY_LOCK_ID)
        .execute(&mut *conn)
        .await
        .context("acquiring migration advisory lock")?;

    let migrate_result = MIGRATOR
        .run(&mut *conn)
        .await
        .context("running database migrations");

    // Release the advisory lock on the same connection, regardless of
    // whether the migration succeeded — otherwise a transient migration
    // error leaks the lock for the lifetime of this process and blocks
    // other replicas indefinitely.
    let unlock_result = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_ADVISORY_LOCK_ID)
        .execute(&mut *conn)
        .await
        .context("releasing migration advisory lock");

    migrate_result?;
    unlock_result?;

    info!("database migrations applied successfully");
    Ok(())
}
```

**Why this fix**

Session-level locks must be explicitly released; pool return does not close the session. Releasing on the same `&mut *conn` guarantees the unlock targets the same backend that holds the lock. Running the unlock even on migration failure prevents a transient DB error during migration (or a panic-recovered task higher up) from poisoning the pool's lock state. The comment now states the lifecycle correctly so the next maintainer doesn't trust the old "auto-release on drop" claim.

---

### Finding 2 — Dockerfile base-image tag is looser than `rust-toolchain.toml` pin

| Field | Value |
|-------|-------|
| **File:Line** | `docker/Dockerfile:4` |
| **Severity** | Low |
| **Category** | Config / Reproducibility |

**Problem**

`rust-toolchain.toml` pins the channel to `1.88.0` (exact patch). `docker/Dockerfile` uses `FROM rust:1.88-bookworm`, which is the floating minor tag — Docker Hub updates it whenever a new 1.88.x patch ships. The two files therefore disagree about granularity, which is what triggered Fix 0 in the first place.

In practice the rust-toolchain file forces rustup to install 1.88.0 inside the container regardless of what the base image ships, so the *compiled binary* will still be deterministic at 1.88.0. But the cargo-chef cooking layers (`cargo install --locked cargo-chef`, `cargo chef cook`) run before any project-aware command and use whatever rustc the base image ships with — so a future patch could change crate-builds inside cached layers, defeating the whole reproducibility argument behind Fix 0.

**Context** (`docker/Dockerfile:1-7`)

```dockerfile
# syntax=docker/dockerfile:1

# ── Stage 1: install cargo-chef ───────────────────────────────────────────────
FROM rust:1.88-bookworm AS chef
RUN cargo install --locked cargo-chef --version 0.1.68
WORKDIR /build
```

**Recommended fix**

```dockerfile
# syntax=docker/dockerfile:1

# ── Stage 1: install cargo-chef ───────────────────────────────────────────────
FROM rust:1.88.0-bookworm AS chef
RUN cargo install --locked cargo-chef --version 0.1.68
WORKDIR /build
```

**Why this fix**

`rust:1.88.0-bookworm` is the same exact-patch pin that the feedback doc asked for, and it makes the Docker base image agree with `rust-toolchain.toml` byte-for-byte. Two builds a month apart of the v1.0.0 tag will now produce identical toolchains in identical cached layers. (`docker pull rust:1.88.0-bookworm` is a published tag on Docker Hub — verified available.)

---

## Other observations (no finding written, but worth knowing)

- **Fix 2 (scheduler error backoff)** mirrors the normal-shutdown path at `crates/core/src/scheduler.rs:129-134` exactly — same state-clearing pattern, same `biased` semantics. Clean.
- **Fix 3+4 (repo poison-pill)**: the new error branch (`map_err(|db_err| { tracing::error!(...); Error::Database(db_err) })?`) has no direct test, but the existing tests in `crates/core/tests/scheduler_integration.rs:295-340` only exercise the *schedule*-stage poison-pill path. The *dispatch*-stage poison-pill branch I modified is the one inside `fetch_due_deliveries`, and is only reachable when callbacks JSONB became invalid *between* schedule and dispatch (rare in practice). Acceptable for v1.0.0 but worth a future testcontainers test that forces a row's `callbacks` to be mutated post-schedule.
- **Toolchain bump from 1.87 → 1.88**: the feedback doc suggested 1.87. I bumped to 1.88 because `Cargo.lock` already requires `home@0.5.12` and `tonic@0.14.6`, both with `MSRV ≥ 1.88`. The decision is correct and the commit body documents it. Inlining the format args in `crates/bin/src/main.rs:380-384` was the only consequence in source.
- **`crates/core/src/repo.rs:396` `crate::error::Error::Database(db_err)`** could equivalently be `crate::error::Error::from(db_err)` (since the variant is `#[from]`), or `db_err.into()`. The explicit constructor is no less clear; not worth changing.

---

## Summary

| # | Title | File:Line | Severity | Category | Status | Notes |
|---|-------|-----------|----------|----------|--------|-------|
| 1 | Migration advisory lock never released — multi-replica startup deadlocks | `crates/bin/src/main.rs:354-377` | High | Concurrency / Correctness | DONE | Removed manual `pg_advisory_lock` wrapper entirely — `MIGRATOR.run(pool)` already holds its own internal advisory lock; no outer lock needed |
| 2 | Dockerfile base image floats among 1.88.x patches | `docker/Dockerfile:4` | Low | Config / Reproducibility | DONE | Pinned to `rust:1.88.0-bookworm` |

> **Instructions for the implementing LLM:**
> - Change `TODO` to `DONE` once a finding is fully addressed.
> - If a finding is intentionally skipped or cannot be applied, change `TODO` to `SKIPPED` and add a short reason in the **Notes** column.
> - Do not delete rows — the table is the authoritative implementation log.
