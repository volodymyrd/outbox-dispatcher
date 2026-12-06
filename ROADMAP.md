# Roadmap

Direction for `outbox-dispatcher` after v1.0.0. Items are grouped by intent, not
by release date — priorities shift as users report what they need first. If
something here is important to you, open an issue and say so.

The v1.0 schema and webhook protocol are stable: everything below is additive
unless explicitly called out as a v2 candidate.

---

## Patch — v1.0.1

Bug-fix release; no schema or protocol break (one additive index migration).

- **Commit-order safety.** `outbox_events.id` is allocated at INSERT but a row
  only becomes visible at COMMIT, so an event whose transaction committed after
  a higher-id event was skipped by the scheduler's high-water cursor and never
  scheduled. The scheduler now also runs a lookback sweep that schedules recent
  events behind the cursor that have no delivery rows: once at startup and then
  every `dispatch.schedule_lookback_interval_secs` (default 30), over a window
  of `dispatch.schedule_lookback_secs` (default 600, or twice the worst-case gap
  between sweeps when that is larger; `0` disables). New counter
  `outbox_missed_events_total`. Details: `docs/operations.md`
  (*Commit-order safety*).
- **Retention guard.** The retention worker no longer deletes an event that has
  no delivery rows, so a never-scheduled event is never silently discarded.
- **Cursor recovery.** `recover_cursor` takes the highest event id over the most
  recent 1000 delivery rows instead of the single newest row, so a sweep that
  schedules an older event cannot move the cursor backwards on restart.
- **Migration `0002`.** Adds `idx_outbox_events_created_at` (built
  `CONCURRENTLY`). Run `migrate` before deploying 1.0.1; see
  `docs/deployment.md` (*Upgrading to 1.0.1*).
- **Cloud Run docs.** The deployment guide no longer claims free-tier
  compatibility or scale-to-zero: the dispatcher is a long-running worker and
  needs `--min-instances=1` with CPU always allocated.

---

## Minor — v1.1.0

Additive feature release; no schema or protocol break, and `managed` stays the
default.

- **External schema mode.** An application that owns its database migrations
  (typically with sqlx) could not share a database with the dispatcher: both
  record versions in `_sqlx_migrations`, so the dispatcher refused to start on
  the application's timestamped versions and `migrate` failed on versions it did
  not know. New `database.schema_mode` (`"managed"`, the default, or
  `"external"`; env override `APP__DATABASE__SCHEMA_MODE`). In `external` mode
  the application copies the SQL printed by `outbox-dispatcher migrations dump`
  into its own migrations; the dispatcher never reads or writes
  `_sqlx_migrations`, refuses `migrate`, and at startup (`run` and `rescan`)
  verifies that every object it relies on exists, failing with one error that
  lists everything missing. Details: `docs/deployment.md` (*Sharing the
  application's database*).

---

## Near term — v1.1

Code-review carry-overs from the v1.0 ship and the highest-value polish items.

### Operational hardening

- **Bounded shutdown drain.** Explicit `shutdown_grace`-bounded drain of
  in-flight `dispatch_due` futures on `SIGTERM`. Today, `buffer_unordered`
  already drains the current batch before the scheduler re-checks the
  cancellation token; this is the residual to make the grace period a
  first-class configuration knob.
- **Poison-pill documentation for the sweep stage.** The external-completion
  sweeper is a single `UPDATE … FROM jsonb_array_elements(...)` — there is no
  per-row code path to skip-and-meter. Document the failure mode explicitly so
  operators know what `stage="sweep"` would (and would not) surface.

### Receiver ergonomics

- **Receiver-recipe libraries.** Reference helpers for the
  `processed_at = COALESCE(processed_at, now())` external-completion update and
  for constant-time signature verification, in:
  - Rust (`outbox-publisher-rs` — separate repo)
  - Java / JDBC
  - Go / `database/sql`
  - Node / `pg`
- **mdBook documentation site** built from `docs/`. Same content as today, but
  cross-linked, searchable, and versioned per release tag.

### Distribution

- **`outbox-dispatcher-core` on crates.io.** Gated on stabilising the public
  API surface (`Repo`, `Callback`, `CallbackTarget`, `EventForDelivery`,
  `CallbackError`). Until that lands, embedders should depend on a git rev.

### Quality gates

- **End-to-end DB-role privilege test.** Prove at the database layer that an
  `outbox_receiver` role with column-level `GRANT UPDATE (processed_at)` cannot
  flip `dead_letter`, `attempts`, `dispatched_at`, etc. — the documented
  invariant in `docs/deployment.md` should be backed by a test.
- **Chaos / load / soak harnesses.**
  - Chaos: kill mid-dispatch, drop the DB connection mid-cycle, hang the
    receiver past timeout, crash an external receiver between ack and
    complete, induce JSONB corruption.
  - Load: sustain 100 events/sec for 1h with 3+ callbacks per event; verify
    lag, RSS, and connection counts.
  - Soak: 1-week staging run with synthetic traffic; verify no leaks, lag
    stable, retention worker keeping up.
- **Formal security review.** Checklist pass on HMAC implementation, signing
  key resolution, column-level `GRANT` enforcement, admin token comparison,
  TLS verification flag wiring, and the receiver-recipe constant-time idioms
  in each language.

---

## Mid term — v1.x

Features that extend the v1 contract without breaking it.

### Observability

- **Per-callback latency SLOs.** Configurable buckets for
  `outbox_dispatch_duration_seconds` and an "SLO breach" gauge per callback.
- **Tracing span naming.** Rename per-dispatch spans to `dispatch.{callback}`
  to match §12.3 of the original TDD (currently spans inherit the calling
  module's name).
- **Admin API `GET /v1/callbacks` summary.** A roll-up endpoint that returns
  per-callback counts (pending / external-pending / dead-lettered /
  processed-last-1h) in one call, so dashboards don't have to scrape stats and
  walk `dead_letters` separately.

### Delivery

- **Pluggable transport.** The `Callback` trait already abstracts the wire
  protocol. Ship a second built-in implementation (e.g. NATS or gRPC) so the
  trait isn't theoretical.
- **Per-callback rate limiting.** Token-bucket per callback name to protect
  slow receivers; the bucket size is the only new config knob.
- **`X-Outbox-Replay: true` header on admin-retry deliveries.** So receivers
  can distinguish a normal dispatcher retry (network flake) from an
  operator-driven replay (often signals an upstream bug they should log).

### Operations

- **Hot-reload of dispatch defaults.** SIGHUP already re-reads the signing
  keyring; extend it to `dispatch.max_attempts`, `dispatch.backoff`,
  `dispatch.handler_timeout`. Database connection settings remain
  restart-only.
- **Built-in archival mode.** Optional alternative to `retention` that copies
  rows to a configured archival sink (S3, GCS) before deleting them, instead
  of dropping them on the floor.
- **`outbox-dispatcher doctor` subcommand.** Connects to the database, checks
  the dispatcher's role privileges, verifies the keyring against
  `outbox_events` historical references, and reports drift.

### Scaling

v1 already scales horizontally via `locked_until` + `FOR UPDATE SKIP LOCKED`
(run N replicas, no per-replica config) and vertically via
`dispatch.dispatch_concurrency` + `dispatch.batch_size`. `outbox_lag_seconds`
is the "add a replica" signal. The items below address scaling gaps that
those primitives don't solve.

- **Per-callback fairness and starvation guards.** Today a flood of deliveries
  for one callback can monopolize the worker pool and starve others. Add a
  per-callback concurrency cap (token-bucket sized as a share of
  `dispatch_concurrency`) plus a fair-share scheduler over the due-set so no
  single callback can pin every worker. Natural neighbor to the per-callback
  rate limiting already listed under *Delivery*: the same knob, with a
  default that protects the dispatcher rather than the receiver.
- **Table partitioning for `outbox_events` and `outbox_deliveries`.** Pure
  storage scale, only relevant when the tables grow into the ~100M+ row
  range. Plan: range partitioning on `created_at` for both tables (drop-old
  becomes a partition detach instead of a row-by-row delete), keep the
  partial indexes per partition. Ship a documented migration that's safe to
  run on a live table, plus a config flag so partition creation can be
  managed by the dispatcher itself or by an external tool like
  `pg_partman`.

---

## Long term — under consideration

Direction-setting ideas that would change the v1 contract. Each of these is
explicitly opt-in; no v1 user is on the hook for them.

- **Callback templates** (TDD §18). Reintroduces partial routing into
  dispatcher config. Useful only when JSONB row size or per-event callback
  duplication becomes a real cost — re-evaluate when a user reports it.
- **`metadata` column promotion.** Promote a configured metadata key into its
  own indexed column for fast filtering. Workaround today: a Postgres
  functional index, no dispatcher change required.
- **Multi-database fan-out from one dispatcher process.** Currently one
  dispatcher binds to one database; this is a deliberate simplicity choice.
  Multi-DB needs a strong motivating use case before it's worth the complexity.
- **Exact commit-order safety (v2 candidate).** v1.0.1 closes the commit-order
  gap with a time-bounded lookback sweep: an event is scheduled if its
  publishing transaction commits within `schedule_lookback_secs` (minus the gap between sweeps). An exact
  guarantee would stamp each event with its writer's transaction id (an `xid8`
  column defaulting to `pg_current_xact_id()`), keep the cursor on `(xid, id)`,
  and only schedule events whose transaction id is below the snapshot horizon
  (`pg_snapshot_xmin(pg_current_snapshot())`), i.e. only once every earlier
  transaction has finished. No event could then be missed however long its
  transaction runs. The trade-off: the horizon is held back by *any* long-running
  or idle-in-transaction write in the database, so one stuck transaction stalls
  delivery of every newer event until it ends. It also needs a schema change
  (new column and index), hence v2.
- **Schema v2 migration tooling.** The "tag changes that need v2" list is
  empty today. When it's not, the migration path itself becomes a feature.

---

## Out of scope

These have been considered and consciously declined for the foreseeable future
(see the v1 TDD §18 for full rationale):

- Acting as a generic message broker (Kafka / RabbitMQ replacement).
- Workflow / saga orchestration beyond the existing external-completion mode.
- Cross-service pub/sub. The dispatcher is fan-out from one source database.
- Non-Postgres backends. `LISTEN/NOTIFY`, `FOR UPDATE SKIP LOCKED`, JSONB, and
  partial indexes are all load-bearing.

---

## How to influence the roadmap

Open an issue describing the problem you're trying to solve (not the feature
you want — the underlying need). The fastest path to a "near term" listing is
a use case that's hitting a real wall today plus a willingness to test the
change against your workload.
