# Outbox Dispatcher

## Project

**outbox-dispatcher** — a standalone Rust microservice that turns a Postgres outbox table into a reliable HTTP delivery
service. v1.0.0 shipped 2026-05-28 (multi-arch Docker image + Linux/macOS binaries).

User-facing entry points:
- [`README.md`](README.md) — what it is, quick start, configuration, webhook protocol.
- [`ROADMAP.md`](ROADMAP.md) — what's planned for v1.1+.
- [`RELEASING.md`](RELEASING.md) — canonical release flow.
- [`docs/deployment.md`](docs/deployment.md), [`docs/operations.md`](docs/operations.md),
  [`docs/webhook-protocol.md`](docs/webhook-protocol.md) — operator + receiver docs.

## Workspace layout

```
outbox-dispatcher/
├── Cargo.toml                    # workspace root
├── migrations/
│   ├── 0001_initial_schema.sql   # V1 schema (both tables, indexes, pg_notify trigger)
│   └── 0002_events_created_at_index.sql  # created_at index for the lookback sweep (no-transaction)
├── crates/
│   ├── core/          (outbox-dispatcher-core)        — library: Repo trait, PgRepo, schema types, retry, config
│   ├── http-callback/ (outbox-dispatcher-http-callback) — HTTP webhook delivery + HMAC signing
│   ├── admin-api/     (outbox-dispatcher-admin-api)   — axum admin HTTP server
│   └── bin/           (outbox-dispatcher)             — binary: wires everything, migration runner
```

## Mandatory After Every Code Change

Run in this order after **every** edit — fix all issues before moving on:

```bash
cargo fmt --all
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

If a `Cargo.toml` dependency was added or removed:

```bash
cargo sort --workspace
```

## Key source files

| File                                  | Purpose                                                                |
|---------------------------------------|------------------------------------------------------------------------|
| `crates/core/src/repo.rs`             | `Repo` trait definition + full `PgRepo` impl                           |
| `crates/core/src/schema.rs`           | Public data types (`RawEvent`, `CallbackTarget`, `DueDelivery`, …)     |
| `crates/core/src/schema_check.rs`     | `REQUIRED_SCHEMA` list + external-mode schema verification             |
| `crates/core/src/error.rs`            | `Error` enum + `Result<T>` alias for the core crate                    |
| `crates/core/src/retry.rs`            | `compute_next_available_at` (backoff + jitter)                         |
| `crates/core/src/callbacks.rs`        | `parse_callbacks`, structural validation, SSRF denylist                |
| `crates/core/src/dispatch.rs`         | Dispatch loop (`dispatch_due`, `dispatch_one`)                         |
| `crates/core/src/scheduler.rs`        | LISTEN/NOTIFY-driven main loop, cursor recovery, lookback sweep        |
| `crates/core/src/timeout_sweep.rs`    | External-completion timeout sweeper                                    |
| `crates/core/src/retention.rs`        | Opt-in retention worker                                                |
| `crates/core/src/metrics.rs`          | Prometheus metric helpers (all `outbox_*` names live here)             |
| `crates/http-callback/src/signing.rs` | HMAC-SHA256 `sign` + constant-time `verify`                            |
| `crates/http-callback/src/client.rs`  | reqwest webhook client                                                 |
| `crates/admin-api/src/routes.rs`      | Admin HTTP routes (`/v1/...`, `/health`, `/ready`)                     |
| `crates/admin-api/src/auth.rs`        | Bearer-token middleware via `subtle` constant-time compare             |
| `crates/bin/src/main.rs`              | CLI entry point, migration runner, service bootstrap                   |
| `migrations/0001_initial_schema.sql`  | Complete V1 schema                                                     |
| `migrations/0002_events_created_at_index.sql` | `created_at` index used by the lookback sweep                  |

## Local database (Docker)

```bash
docker compose up -d                    # start Postgres on port 5434
docker compose down                     # stop
```

Credentials are in `.env.toml` (gitignored):
`DATABASE_URL=postgres://outbox:outbox@localhost:5434/outbox_dispatcher`

## Configuration

Config is loaded in three layers (highest priority last wins):

| File | Required | Purpose |
|------|----------|---------|
| `envs/app_config.toml` | Yes | Base defaults for all envs |
| `envs/app_config_{APP_ENV}.toml` | No | Per-env overrides (`APP_ENV` defaults to `local`) |
| `.env.toml` | No | Local secrets — gitignored, never commit |

`APP_ENV` selects the environment layer (`local` / `dev` / `prod`).
Set `database.url` via `.env.toml` or the `DATABASE_URL` env var.

## Running locally

```bash
DATABASE_URL=postgres://outbox:outbox@localhost:5434/outbox_dispatcher cargo run -- migrate
DATABASE_URL=postgres://outbox:outbox@localhost:5434/outbox_dispatcher cargo run
DATABASE_URL=postgres://outbox:outbox@localhost:5434/outbox_dispatcher cargo run -- --skip-migrations
RUST_LOG=off cargo run -- migrations dump   # print embedded SQL to stdout (RUST_LOG=off drops the log lines)
cargo run -- rescan --since 2026-01-01T00:00:00Z   # idempotent backfill
RUST_LOG=debug cargo run                # verbose logging
```

## sqlx offline mode

The `.sqlx/` directory contains cached query metadata and is checked into version control.
Builds without `DATABASE_URL` use it automatically (`SQLX_OFFLINE=true`).

After adding or changing any sqlx query macro, regenerate the cache:

```bash
DATABASE_URL=postgres://outbox:outbox@localhost:5434/outbox_dispatcher cargo sqlx prepare --workspace
```

## Integration tests

Integration tests use `testcontainers` to spin up a real Postgres instance per test — no manual
setup needed, but Docker must be running.

```bash
cargo test --test '*'
```

## Key design notes

- Migration filename format: `NNNN_description.sql` (sqlx integer prefix, **not** Flyway `V001__`).
- `Repo` trait is object-safe (`Arc<dyn Repo>`). All methods are `async` via `async-trait`.
- `CallbackError` has **only** the `Transient` variant — no permanent failures. Receivers cannot fail-fast.
- `signing_key_id` is resolved at **dispatch time**, not schedule time (tolerates deploy skew).
- `locked_until` prevents duplicate dispatch across replicas; committed before the HTTP call.
- **sqlx offline mode**: `.sqlx/` cache is checked in; builds work without `DATABASE_URL`. Regenerate after any query change with `cargo sqlx prepare --workspace`.
- **Commit-order safety**: `outbox_events.id` is allocated at INSERT but visible at COMMIT, so the high-water cursor can pass an id whose transaction commits later. `schedule_missed_events` (startup + every `dispatch.schedule_lookback_interval_secs`) schedules events with `id <= cursor`, `created_at` within `dispatch.schedule_lookback_secs` (DB time) and no delivery rows, through the same `schedule_event` path as the cursor fast path. This relies on every scheduling path writing at least one delivery row and on all delivery inserts being `ON CONFLICT DO NOTHING`. Retention therefore requires an event to have a delivery row before deleting it, and `recover_cursor` takes the max event id over the newest 1000 delivery rows (a sweep inserts delivery rows for *older* events).
- **No-transaction migrations**: a migration whose file starts with the exact line `-- no-transaction` runs outside a transaction (sqlx checks `starts_with`). `0002` needs it for `CREATE INDEX CONCURRENTLY`. New migration files are not tracked by `sqlx::migrate!` on stable (no `build.rs`), so `touch` the file with the macro (e.g. `crates/bin/src/main.rs`) after adding one in an incremental build.
- **Migration locking**: `run_migrations` takes `MIGRATION_ADVISORY_LOCK_ID` on one **detached** connection (closed afterwards, so the session lock never lingers in the pool) and runs `MIGRATOR.run(&mut *conn)` on that same connection. Acquire it by polling `pg_try_advisory_lock`, never a blocking `pg_advisory_lock`: a parked waiter holds a snapshot that `CREATE INDEX CONCURRENTLY` (0002) waits on, which deadlocks the build. Never take the lock via `.execute(pool)` — the pool hands out a different connection each call. After migrating, still under the lock, startup rebuilds `idx_outbox_events_created_at` automatically if it is INVALID or missing (`DROP INDEX CONCURRENTLY IF EXISTS` then `CREATE INDEX CONCURRENTLY`, two statements). The migration session sets both `statement_timeout = 0` and `lock_timeout = 0`: CONCURRENTLY waits on older transactions through lock waits that `lock_timeout` would cancel, leaving an INVALID index. If another session is building an index (`pg_stat_progress_create_index`), the rebuild is skipped with a warning instead of dropping that build. `DELETE FROM _sqlx_migrations` is only for downgrade steps.
- **Downgrade guard**: `validate_schema` queries `_sqlx_migrations`; treat Postgres SQLSTATE `42P01` (undefined_table) as "no migrations applied" so `--skip-migrations` works on a fresh DB. It runs in `managed` mode only.
- **External schema mode** (`database.schema_mode = "external"`, default `"managed"`): the application owns and migrates the outbox tables, typically inside its own sqlx history, so the dispatcher must never touch `_sqlx_migrations` (no migrations at startup, no `validate_schema`, `migrate` refused). `prepare_schema` in `main.rs` picks the path; in external mode `find_missing_objects` (`crates/core/src/schema_check.rs`) verifies every object in `REQUIRED_SCHEMA` through runtime catalog queries (no `.sqlx/` change) and the startup fails with one error listing everything missing. Names resolve through `search_path`, like the dispatcher's own unqualified queries.
- **Every new migration must also update `REQUIRED_SCHEMA`** in `crates/core/src/schema_check.rs` (tables, columns, unique keys, foreign keys, indexes, triggers, functions the migration adds, renames or drops). `required_schema_covers_everything_the_migrations_create` (`crates/core/tests/external_schema_integration.rs`) fails when the list and the migrations drift apart. Release notes and `docs/deployment.md` (*Upgrades in external mode*) must name the new migration, since external-mode users copy it into their own migrations.
- **HMAC body bytes**: feed the raw payload to HMAC via `mac.update(body)`. Never `String::from_utf8_lossy(body)` (mutates non-UTF-8 with U+FFFD) or `format!("{ts}.{body}")` (allocates the full payload). Stream `format!("{ts}.")` then `body`.
- **Retry index guard**: clamp with `attempt.max(1) as usize - 1` before indexing the backoff schedule — `(attempt - 1) as usize` silently wraps to `usize::MAX` if `attempt == 0` and pegs to the longest backoff.
- **Session-bound state**: advisory locks, `SET LOCAL`, and `LISTEN` are tied to the underlying `PgConnection`. Acquire from `pool.acquire()` and reuse the same `&mut conn` for the whole sequence — never `.execute(pool)` in pieces.
- **Dispatch concurrency**: `dispatch.dispatch_concurrency` must be ≤ `database.max_connections`; validated at startup.

## Change checklist (lessons from the 1.0.1 review: 66 findings)

- **Risky changes need failure cases before code.** For migrations, locks, startup, and concurrency: first write down
  what happens on each of these, then give each one a test or a documented recovery:
  - a timeout (`statement_timeout` / `lock_timeout`);
  - the process killed mid-step;
  - the previous version still running (rolling deploy);
  - two replicas starting at once;
  - a re-run after a partial failure.
- **Recovery text must work from the state the failure leaves behind.** Example: "drop the index and re-run the
  migration" is wrong, because sqlx has already recorded the migration, so a re-run does nothing. Write the exact
  SQL that fixes the state.
- **One source of truth for config facts.** Defaults and validation rules live in `config.rs` (the field doc plus
  `validate`) and in the `docs/operations.md` config table. Other docs link to that table rather than repeating
  numbers. After changing a key, run `grep -rn '<key>' --include='*.md' --include='*.toml' .` and fix every hit.
  Commented-out example values in `envs/` and `examples/` must pass validation too.
- **`.sqlx/` cache:** after `cargo sqlx prepare --workspace`, run `git status --short .sqlx`, then `git add` the
  new files and `git rm` the removed ones. An untracked cache entry passes locally but breaks CI.
- **Tests in `crates/bin/src/main.rs`** run only under `cargo test --workspace` or `--bins`, not under
  `--test '*'`. Run the full workspace command before handing off.
- **Review fixes stay minimal.** A review fix must not add behaviour, such as a new default or an automatic repair,
  unless the owner decides it. Each addition triggers another round of findings.

## Code Conventions

### Comments

- Use comments sparingly — only for complex or non-obvious logic; self-documenting code is preferred.

### Errors

- Use `thiserror` for all error types in library crates (`core`, `http-callback`, `admin-api`).
- Use `anyhow` in `crates/bin` for startup-flow errors; attach context with `.with_context(|| ...)` rather than bare `?`.

### Async / Tokio

- No blocking calls inside `async fn` — no sync file I/O, no `std::thread::sleep`, no blocking HTTP clients.
- Never hold a lock across an `.await` point.
- Use `tokio::sync` primitives in async code, not `std::sync::Mutex` / `RwLock`.

### Database

- All queries use SQLx compile-time macros (`sqlx::query!`, `sqlx::query_as!`, `sqlx::query_scalar!`). The one exception is the startup schema guards (`validate_schema` in `main.rs`, `crates/core/src/schema_check.rs`): they read catalogs and `_sqlx_migrations` with runtime `sqlx::query*` calls, so `.sqlx/` does not change for them.

### Logging

- Use `tracing` macros: `debug!` for request details, `info!` for business events, `warn!` for permission denials,
  `error!` for failures.

### Testing

- Unit tests use `mockall` (mock traits via `#[automock]`).
- Target >90% coverage per module.
- Test both happy path AND all error branches.
- No live DB in unit tests — mock the repo trait.
