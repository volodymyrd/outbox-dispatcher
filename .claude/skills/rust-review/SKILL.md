---
name: rust-review
description: Rust idioms, logic correctness, async/Tokio, outbox delivery semantics, config validation, performance, observability and build/CI hygiene checklist for outbox-dispatcher. Used by the review-rust agent inside the /review loop; can also be invoked directly to review one file.
---

# Rust review checklist — outbox-dispatcher

**Owns:** idioms, logic correctness, concurrency, delivery semantics outside SQL, configuration,
performance, observability, build/CI files.
**Defers:** HMAC/auth/SSRF/secrets → `security-audit` · SQL, transactions, migrations, `.sqlx` → `db-review`
· missing tests → `coverage-analysis`. Do not raise findings that belong to another checklist.

Finding format, severity scale and categories: `.claude/review/FINDING_FORMAT.md`.

## Rust idioms

- [ ] No `unwrap()` / `expect()` in library crates (`core`, `http-callback`, `admin-api`) — allowed only in `crates/bin/src/main.rs` startup, in tests, or where an invariant is documented inline (e.g. `HmacSha256::new_from_slice` accepts any key length)
- [ ] No `clone()` that a borrow or an `Arc` would avoid; no cloning large payloads per delivery
- [ ] `?` instead of manual `match` on `Result` / `Option`; `if let` / `let … else` for single-arm matches
- [ ] Iterators over manual `for` + `push`; no `collect()` immediately followed by iteration
- [ ] Library errors use `thiserror`; `crates/bin` uses `anyhow` with `.with_context(|| …)` rather than bare `?`
- [ ] `From` / `Into` impls over ad-hoc conversion functions
- [ ] Integer casts that can truncate or wrap (`as usize`, `as i32`, `as u64` on signed values) are guarded or use `try_from`
- [ ] `#[derive(Debug, Clone)]` only where semantically correct (secret-holding types are `security-audit`'s call)
- [ ] `pub` only where used outside the module/crate
- [ ] Comments only for non-obvious logic (CLAUDE.md) — do not ask for more comments

## Async / Tokio

- [ ] No blocking calls in `async fn` (sync file I/O, `std::thread::sleep`, blocking HTTP, heavy CPU without `spawn_blocking`)
- [ ] No lock held across `.await`; `tokio::sync` primitives in async code
- [ ] Long-running loops (`scheduler`, `timeout_sweep`, `retention`, dispatch workers) use `tokio::select!` with the shutdown/cancellation signal — no unbounded `sleep` that delays shutdown
- [ ] Spawned tasks are either joined, tracked, or deliberately detached with errors logged — no silently dropped `JoinHandle` whose panic disappears
- [ ] Bounded concurrency for dispatch (semaphore / `buffer_unordered`), never unbounded `spawn` per event
- [ ] Graceful shutdown: in-flight deliveries either finish or leave rows in a state the next replica recovers (`locked_until` expiry)

## Delivery semantics (non-SQL parts)

- [ ] `CallbackError` has **only** the `Transient` variant; permanent failure is `max_attempts` exhaustion → dead-letter
- [ ] Backoff index uses `attempt.max(1) as usize - 1` — never `(attempt - 1) as usize` (wraps to `usize::MAX` at `attempt == 0`)
- [ ] ±25 % jitter on every backoff delay
- [ ] `Retry-After` is a **floor**, not an absolute override, and is capped so a receiver cannot park a delivery forever
- [ ] `signing_key_id` resolved at **dispatch** time, not schedule time
- [ ] Time comparisons (`available_at`, `locked_until`, timeouts) use `chrono::DateTime<Utc>`, never naive `SystemTime` mixed with DB time
- [ ] The HTTP call happens only after the claim (`locked_until`) is committed — flag any reordering in `dispatch.rs`
- [ ] Status-code classification (2xx success, everything else transient) is consistent across `client.rs` and `dispatch.rs`

## Configuration & validation

- [ ] No magic numbers or hardcoded strings that belong in config
- [ ] Every new config field is covered by `AppConfig::validate()` (empty strings, zero counts, payload-size minimums, `dispatch_concurrency ≤ database.max_connections`)
- [ ] New fields have defaults in `envs/app_config.toml` and are documented in `README.md` / `docs/deployment.md` (if not, `Out-of-scope` note — integration checks it)
- [ ] Durations are typed (`Duration`, `*_secs: u64`) with units in the field name

## Performance

- [ ] `reqwest::Client` built once and reused, never per delivery
- [ ] No per-event allocation of the full payload when a borrow/`Bytes` suffices
- [ ] No quadratic work over a batch (nested scans, `Vec::contains` in a loop over the same batch)

## Observability

- [ ] All metric names are defined in `crates/core/src/metrics.rs` with the `outbox_` prefix
- [ ] Metric labels have bounded cardinality — never `event_id`, `aggregate_id`, `delivery_id` or a raw URL as a label
- [ ] `tracing` levels per CLAUDE.md: `debug!` request details, `info!` business events, `warn!` denials, `error!` failures; structured fields, not `format!` into the message

## Build / CI / container files (`Cargo.toml`, `.github/workflows/*.yml`, `docker/*`, `docker-compose*.yml`)

- [ ] Member crates use `dep.workspace = true`; new deps added to `[workspace.dependencies]`; sorted (`cargo sort`)
- [ ] No unused or duplicated dependencies; feature flags minimal (`default-features = false` where the workspace does so)
- [ ] Toolchain consistent with `rust-toolchain.toml`
- [ ] CI builds with `SQLX_OFFLINE=true`, runs `fmt --check`, `clippy -D warnings`, tests
- [ ] Dockerfile: pinned base image, non-root runtime user, no secrets baked into layers

## Scope discipline

- Read the target fully before flagging — partial reads produce false positives.
- Do not flag style that matches this codebase's established conventions (CLAUDE.md wins).
- Propose the smallest fix that resolves the finding — no drive-by refactors.

Interactive use (no `output_path`): print findings in the shared format and end with a
severity summary table.
