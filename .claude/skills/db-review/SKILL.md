---
name: db-review
description: Database checklist for outbox-dispatcher — sqlx macros and offline cache, transactions, session-bound Postgres state, claim/lock semantics, commit-order safety of the cursor and lookback sweep, retention invariants, migrations and rolling-deploy safety. Used by the review-db agent inside the /review loop; can also be invoked directly.
---

# DB review checklist — outbox-dispatcher

Apply when the target is a migration, or uses `sqlx::query!`/`query_as!`/`query_scalar!`, `PgPool`,
`PgConnection` or a `Transaction`. Schema truth lives in `migrations/` — read it, don't guess column
types or indexes.

**Owns:** SQL correctness, transactions, locking/claiming, cursor & sweep invariants, retention,
migrations, `.sqlx` cache, index use.
**Defers:** generic Rust idioms → `rust-review` · secrets/auth → `security-audit` · missing tests → `coverage-analysis`.

Finding format, severity scale and categories: `.claude/review/FINDING_FORMAT.md` (category `Correctness`,
`Concurrency`, `Performance` or `Migration`).

## sqlx usage

- [ ] All queries use compile-time macros (`query!`, `query_as!`, `query_scalar!`) — raw `sqlx::query("…")` only for one-off statements the macros cannot express (e.g. `pg_advisory_lock`, `LISTEN`), never with interpolated input
- [ ] `fetch_optional` for 0-or-1 rows; `fetch_one` only when a row is guaranteed
- [ ] Nullable columns surface as `Option<T>` (or are forced with `"col!"` only when the SQL guarantees non-null)
- [ ] Any query change implies `.sqlx/` regeneration — if the target changes a macro, add an `Out-of-scope: .sqlx/` note

## Transactions & session state

- [ ] Multi-step mutations wrapped in one transaction (`pool.begin()` → … → `tx.commit()`); no partial writes on mid-failure
- [ ] Advisory locks, `SET LOCAL`, `LISTEN` acquired and released on the **same** `PgConnection` (`pool.acquire()` once, reuse `&mut conn`) — never `.execute(pool)` in pieces
- [ ] No `MIGRATOR.run()` wrapped in a manual `pg_advisory_lock` (sqlx locks internally on its own connection)
- [ ] Transactions are short: no HTTP call, sleep or unbounded loop while a transaction is open

## Claiming & delivery semantics

- [ ] `locked_until` is set **and committed** before the HTTP call — prevents duplicate dispatch across replicas
- [ ] Claim query uses `FOR UPDATE SKIP LOCKED` (or an equivalent atomic `UPDATE … RETURNING`) so replicas never claim the same row
- [ ] Completion/failure updates are guarded by the claim (e.g. `WHERE id = $1 AND locked_until = $2` / attempt check) so a slow replica cannot overwrite a newer attempt
- [ ] `attempt` increments exactly once per real attempt; dead-letter transition happens at `max_attempts`
- [ ] Time comparisons use DB time (`now()`) consistently, or app `DateTime<Utc>` consistently — not mixed within one invariant

## Commit-order safety (cursor + lookback sweep)

- [ ] Every scheduling path writes **at least one** delivery row per event, and every delivery insert is `ON CONFLICT DO NOTHING` (the lookback sweep relies on this to be idempotent)
- [ ] `schedule_missed_events` selects `id <= cursor`, `created_at` within `dispatch.schedule_lookback_secs` (DB time), with **no** delivery rows, and routes through the same `schedule_event` path as the fast path
- [ ] `recover_cursor` derives from the max event id over the newest delivery rows (the sweep inserts rows for *older* events) — not from `MAX(outbox_events.id)`
- [ ] Retention deletes an event only when it has a delivery row (otherwise the sweep could never schedule it)

## Query performance

- [ ] No N+1: related rows fetched with JOIN / CTE / `= ANY($1)`; bulk inserts via `UNNEST`
- [ ] `WHERE`/`ORDER BY` on due-delivery and sweep queries match an index in `migrations/`
- [ ] `LIMIT` always paired with a deterministic `ORDER BY`
- [ ] Batch sizes bounded by config, not by table size

## Migrations (`migrations/*.sql`)

- [ ] Filename `NNNN_description.sql` (sqlx integer prefix, **not** Flyway `V001__`), strictly increasing
- [ ] A file starting with the exact line `-- no-transaction` is required for `CREATE INDEX CONCURRENTLY` (and such a file contains nothing that needs a transaction)
- [ ] Rolling-deploy safe: additive first (nullable column / default), no `NOT NULL` without default on a populated table, no rename/drop a running older replica still reads
- [ ] Idempotent where reasonable (`IF NOT EXISTS`)
- [ ] Downgrade guard in `validate_schema` treats SQLSTATE `42P01` on `_sqlx_migrations` as "no migrations applied"
- [ ] A new migration file implies `touch crates/bin/src/main.rs` in incremental builds (no `build.rs`) — `Out-of-scope` note if relevant
- [ ] Any change to `0001_initial_schema.sql`-level contracts (columns the publisher writes) needs an `Out-of-scope: ../outbox-publisher-rs/tests/fixtures/0001_initial_schema.sql` note

## Scope discipline

- If the target has no SQL / DB code, produce zero findings — do not invent scope.
- Only flag findings inside a migration file when the target **is** that migration file.

Interactive use (no `output_path`): print findings in the shared format, then a severity table and
the top 3 fixes.
