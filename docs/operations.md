# Operations Guide

Day-to-day runbook for `outbox-dispatcher` operators.

## Admin API

All protected endpoints require `Authorization: Bearer <ADMIN_TOKEN>`.

Base URL: `http://your-dispatcher:9090`

### Health and readiness

```bash
# Liveness — always 200 if the process is alive
curl http://dispatcher:9090/health

# Readiness — checks DB ping, LISTEN status, scheduler heartbeat
curl http://dispatcher:9090/ready
```

`/ready` returns `503` with `{"status":"not_ready"}` if any of the following is true:
- The database ping fails.
- The LISTEN/NOTIFY connection to Postgres is down.
- The scheduler has not completed a cycle within `2 × poll_interval`.

Use `/health` for liveness probes and `/ready` for readiness probes.

### Stats

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
     http://dispatcher:9090/v1/stats
```

Returns aggregate counts of pending, dispatched, processed, and dead-lettered deliveries, plus the age of the oldest pending delivery.

### Dead letters

List deliveries that have exhausted all retry attempts:

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
     "http://dispatcher:9090/v1/dead-letters?limit=50"
```

Filter by callback name:

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
     "http://dispatcher:9090/v1/dead-letters?callback_name=welcome_email&limit=50"
```

Paginate using `before` (the `id` of the last row from the previous page):

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
     "http://dispatcher:9090/v1/dead-letters?before=12345&limit=50"
```

The response includes a `next_cursor` field. If `null`, there are no more pages.

### External pending

List external-mode deliveries that have been dispatched but not yet completed by the receiver:

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
     "http://dispatcher:9090/v1/external-pending?limit=50"
```

Filter rows older than a threshold (seconds):

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
     "http://dispatcher:9090/v1/external-pending?older_than_secs=3600"
```

### Event detail

Fetch a full event row with all of its delivery rows:

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
     "http://dispatcher:9090/v1/events/<event_uuid>"
```

Useful for diagnosing why a particular event was not delivered, inspecting `last_error`, etc.

## Delivery operations

### Retry a dead-lettered delivery

Resets `attempts`, `dead_letter`, `dispatched_at`, `processed_at`, `locked_until`, and `completion_cycles` to their initial state. The row re-enters the pending queue immediately.

```bash
curl -X POST \
     -H "Authorization: Bearer $ADMIN_TOKEN" \
     http://dispatcher:9090/v1/deliveries/<delivery_id>/retry
```

Returns:
- `200 {"ok": true}` — queued for retry.
- `404` — delivery not found.
- `409` — delivery is currently locked (in flight). Wait for the lock to expire and retry.

### Complete an external delivery

Marks a delivery as fully processed without redelivery. Equivalent to the receiver writing `processed_at` directly.

```bash
curl -X POST \
     -H "Authorization: Bearer $ADMIN_TOKEN" \
     http://dispatcher:9090/v1/deliveries/<delivery_id>/complete
```

Returns `200 {"ok": true}` or `404`.

### Abandon a delivery

Dead-letters a delivery immediately, regardless of remaining attempts. Use when you know the receiver will never succeed (e.g., the callback URL is decommissioned).

```bash
curl -X POST \
     -H "Authorization: Bearer $ADMIN_TOKEN" \
     http://dispatcher:9090/v1/deliveries/<delivery_id>/abandon
```

Returns `200 {"ok": true}` or `404`.

## Metrics (Prometheus)

Scrape endpoint: `http://dispatcher:9091/metrics` (no auth)

### Key metrics

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `outbox_events_total` | Counter | `kind` | Events observed by the scheduler |
| `outbox_missed_events_total` | Counter | — | Events the lookback sweep scheduled after the cursor had already passed them (their publishing transaction committed out of id order) — see [Commit-order safety](#commit-order-safety) |
| `outbox_deliveries_total` | Counter | `callback`, `mode`, `result` | All delivery outcomes (`result` ∈ `ok`/`transient`/`timeout`/`invalid`/`external_reset`) |
| `outbox_dispatch_duration_seconds` | Histogram | `callback`, `mode` | HTTP round-trip duration |
| `outbox_lag_seconds` | Gauge | — | Age of the oldest pending delivery |
| `outbox_pending_deliveries` | Gauge | `callback`, `mode` | Current pending delivery count |
| `outbox_external_pending_deliveries` | Gauge | `callback` | External deliveries awaiting completion |
| `outbox_external_pending_seconds` | Histogram | `callback` | Age distribution of external-pending rows |
| `outbox_dead_letters_total` | Counter | `callback` | Deliveries reaching dead-letter state |
| `outbox_external_timeout_resets_total` | Counter | `callback` | External completions that timed out and were reset |
| `outbox_completion_cycles_exhausted_total` | Counter | `callback` | External deliveries dead-lettered after max cycles |
| `outbox_signing_key_resolution_failures_total` | Counter | `signing_key_id`, `callback` | Unknown signing key at dispatch time |
| `outbox_invalid_callbacks_total` | Counter | `reason` | Schedule-time invalid callbacks |
| `outbox_payload_size_rejections_total` | Counter | `kind` | Events rejected for exceeding `payload_size_limit_bytes` |
| `outbox_retention_deletions_total` | Counter | `reason` | Rows deleted by the retention worker (`reason` ∈ `processed`/`dead_letter`) |
| `outbox_retention_cycle_duration_seconds` | Histogram | — | Retention worker cycle duration |
| `outbox_retention_oldest_event_age_seconds` | Gauge | — | Age of oldest terminal event still on disk (NaN when none) |
| `outbox_corrupted_rows_total` | Counter | `stage` | Poison-pill rows dead-lettered and failed background passes (`stage` ∈ `schedule`/`dispatch`/`sweep`/`retention`/`lookback`) |
| `outbox_cycle_duration_seconds` | Histogram | — | Scheduler loop duration (use `_count` as a liveness counter) |
| `outbox_listener_connection_status` | Gauge | — | LISTEN connection up (1) or down (0) |

### Alerting recommendations

| Alert | Condition | Severity |
|-------|-----------|----------|
| Dead letters accumulating | `rate(outbox_dead_letters_total[5m]) > 0` | Warning |
| High dispatch lag | `outbox_lag_seconds > 300` | Warning |
| Listener down | `outbox_listener_connection_status == 0` (with `for: 2m` in the rule) | Critical |
| Scheduler stalled | `rate(outbox_cycle_duration_seconds_count[1m]) == 0` (set window ≥ 2 × `poll_interval_secs`) | Critical |
| Signing key drift | `rate(outbox_signing_key_resolution_failures_total[5m]) > 0` | Warning |
| Corrupted rows | `rate(outbox_corrupted_rows_total[5m]) > 0` | Warning |

## Common issues

### Dead letters appearing for a callback

1. Check `last_error` via the admin API:
   ```bash
   curl -H "Authorization: Bearer $ADMIN_TOKEN" \
        "http://dispatcher:9090/v1/dead-letters?callback_name=my_callback"
   ```
2. Common errors:
   - `signing_key_id 'foo' not registered` — the key is missing from `[signing_keys]`. Add it and restart the dispatcher.
   - `HTTP 5xx …` — the receiver is returning errors. Check receiver logs.
   - `callback timeout` — the receiver is too slow. Increase `timeout_seconds` in the callback definition or optimize the receiver.
   - `invalid_callback: …` — the callback JSON in `outbox_events.callbacks` failed structural validation. Fix the publisher.

3. Retry once the underlying issue is resolved:
   ```bash
   curl -X POST -H "Authorization: Bearer $ADMIN_TOKEN" \
        http://dispatcher:9090/v1/deliveries/<id>/retry
   ```

### Signing key rotation

1. Generate a new secret and update the env var (or Kubernetes secret).
2. Add the new key id to `[signing_keys]` in config (or update the existing entry to point to the new env var).
3. Restart the dispatcher. The new key takes effect on the next delivery attempt.
4. Publishers can start writing the new key id immediately after the dispatcher config is updated.
5. Keep the old key id in `[signing_keys]` (pointing to the old secret) until all in-flight deliveries using it have completed.

> Removing a key id while deliveries still reference it will cause those deliveries to retry with `signing_key_id 'foo' not registered` until they dead-letter.

### Backfill after a gap

If the dispatcher was down and events were written during the outage, deliveries are created automatically when the scheduler catches up. No manual action is needed — the cursor advances through the backlog on the next cycle.

To trigger an immediate backfill from a specific timestamp:

```bash
outbox-dispatcher rescan --since 2026-04-01T00:00:00Z
```

Events that committed out of id order *recently* are rescheduled automatically by the lookback sweep (see [Commit-order safety](#commit-order-safety)); `rescan` is for anything older than `schedule_lookback_secs`.

### Stuck external-mode delivery

If a receiver never wrote `processed_at` and the delivery is not auto-redelivered (no `external_completion_timeout_seconds` was set):

```bash
# Option 1: mark it complete (do not redeliver)
curl -X POST -H "Authorization: Bearer $ADMIN_TOKEN" \
     http://dispatcher:9090/v1/deliveries/<id>/complete

# Option 2: reset it for redelivery
curl -X POST -H "Authorization: Bearer $ADMIN_TOKEN" \
     http://dispatcher:9090/v1/deliveries/<id>/retry
```

### Corrupted row in `outbox_events.callbacks`

The dispatcher logs at `error` and increments `outbox_corrupted_rows_total{stage="schedule"}` when it encounters a row whose `callbacks` JSONB is structurally malformed (not a non-empty array, or contains an element that cannot be deserialized).

The row is skipped; the cursor advances. Such a row never gets delivery rows, so while it is still inside the lookback window the sweep (see [Commit-order safety](#commit-order-safety)) re-examines it and logs it again on each run until it ages out. To inspect it:

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
     "http://dispatcher:9090/v1/events/<event_uuid>"
```

Removal of the corrupted row is an operator decision — the dispatcher never deletes events.

### Startup refused: "the outbox schema is incomplete"

Only with `database.schema_mode = "external"`. The dispatcher checked the application's database and found objects missing or unusable; the single error lists all of them (see [Schema ownership](#schema-ownership)).

1. A migration of the current release has most likely not been added to, or not yet run by, the application. Compare with the SQL printed by `RUST_LOG=off outbox-dispatcher migrations dump` and add what is missing, then restart.
2. An index reported as `INVALID` is either a `CREATE INDEX CONCURRENTLY` that is still running (check `SELECT * FROM pg_stat_progress_create_index;`: if a build is listed, wait for it to finish and restart the dispatcher) or the leftover of a failed one. Re-running the application's migration does not repair a failed build, because the migration is already recorded. Rebuild it by hand in a session with `SET statement_timeout = 0; SET lock_timeout = 0;`, as two separate statements: `DROP INDEX CONCURRENTLY IF EXISTS <name>;` then the index's `CREATE INDEX` statement from `RUST_LOG=off outbox-dispatcher migrations dump`, with `CONCURRENTLY` added on a live table. See [Migration 0002 and `CREATE INDEX CONCURRENTLY`](deployment.md#migration-0002-and-create-index-concurrently).
3. If tables are reported as missing although they exist, they are probably in a schema that is not on the `search_path` of the dispatcher's database role (the dispatcher resolves names the way its own queries do, through the `search_path`).

## Commit-order safety

`outbox_events.id` is allocated at INSERT, but a row only becomes visible at COMMIT, so publishers can commit out of id order. Transaction A inserts id 99 and stays open; transaction B inserts id 100 and commits; the scheduler schedules 100 and moves its cursor to 100; then A commits. A cursor-only scheduler would never see event 99.

The scheduler therefore also runs a **lookback sweep**. It schedules events with `id <=` the cursor that were created within the last `schedule_lookback_secs` (compared on database time) and still have no `outbox_deliveries` rows, through the same path as new events. It runs once at startup, right after the cursor is recovered (covering transactions that were in flight across a restart or deploy), and then every `schedule_lookback_interval_secs`. Scheduling is idempotent, so overlapping sweeps on several replicas are harmless.

**Guarantee.** An event is scheduled if its publishing transaction commits within `schedule_lookback_secs` minus the longest gap between two consecutive sweeps of the event's `created_at`, as long as each sweep's backlog stays under `4 × schedule_batch_size` events. `created_at` is the transaction start (the column's `DEFAULT now()`), so the window bounds the whole publishing transaction, not just the INSERT; publishers must leave `created_at` at its default. The sweep is checked only when the scheduler loop wakes (NOTIFY or the poll timer) and runs inline before the dispatch step of the same cycle, which waits for every in-flight webhook. Consecutive sweeps can therefore be up to `schedule_lookback_interval_secs + poll_interval_secs` plus one dispatch cycle apart (bounded by `ceil(batch_size / dispatch_concurrency) × 300`, the per-callback `timeout_seconds` ceiling), and a cycle whose scheduling step fails skips the sweep. Size `schedule_lookback_secs` with that margin.

Outside the window the event is not scheduled automatically: a publishing transaction that stays open longer than the lookback, or no dispatcher running between the commit and the end of the window. Nothing is lost. Retention never deletes an event that has no delivery rows, so it stays in `outbox_events` until you recover it with a rescan from a timestamp before its `created_at`:

```bash
outbox-dispatcher rescan --since 2026-04-01T00:00:00Z
```

### Configuration

```toml
[dispatch]
# schedule_lookback_secs = 2470        # lookback window; unset = max(600, 2 x worst-case sweep gap) = 2470 with the default settings; 0 disables the sweep (max 604800 = 7 days)
schedule_lookback_interval_secs = 30   # how often the sweep runs; must be >= 5; schedule_lookback_secs must exceed interval + poll_interval_secs + the dispatch cycle
```

| Key | Default | Meaning |
|-----|---------|---------|
| `dispatch.schedule_lookback_secs` | `600` (or twice the worst-case sweep gap if larger) | How far back, by `created_at`, the sweep looks. `0` disables the sweep, startup run included. |
| `dispatch.schedule_lookback_interval_secs` | `30` | How often the sweep runs while enabled. Must be >= 5, and `schedule_lookback_interval_secs + poll_interval_secs + ceil(batch_size / dispatch_concurrency) × 300` (the per-callback `timeout_seconds` ceiling) must be < `schedule_lookback_secs`. |

Both can be overridden with `APP__DISPATCH__SCHEDULE_LOOKBACK_SECS` / `APP__DISPATCH__SCHEDULE_LOOKBACK_INTERVAL_SECS` and take effect after a restart. Set the window above your longest publishing transaction.

### Cost and monitoring

- Each sweep reads the events created inside the lookback window and checks each for delivery rows, so its cost grows with the number of events in the window (events per second × `schedule_lookback_secs`), per replica, once per interval, and once per poll interval while a capped sweep's backlog drains. It is served by the `idx_outbox_events_created_at` index (migration `0002`). If publishers write thousands of events per second, use a shorter window and a longer interval.
- A sweep schedules at most four batches of `schedule_batch_size` events, so the scheduler heartbeat behind `/ready` is not starved; a larger backlog drains over successive sweeps (a capped sweep is logged at `warn`, and the next one runs after `poll_interval_secs` instead of `schedule_lookback_interval_secs`).
- `outbox_missed_events_total` counts, per replica, the events that replica's sweep scheduled, and each one is logged at `info` with its `event_id` and `id`. When the sweeps of several replicas overlap, the same event can be counted (and logged) once per replica, so compare rates rather than absolute counts. A few are expected under concurrent publishers; a sustained rate points at long-running or idle-in-transaction publishers.
- A failed sweep is logged at `error` (`error during lookback sweep`) and counted in `outbox_corrupted_rows_total{stage="lookback"}`; the scheduler keeps running and retries on the next interval (after `poll_interval_secs`, backing off up to the interval on repeated failures, while a capped sweep's backlog is still draining).

## Retention

The retention worker is disabled by default. Enable it in config:

```toml
[retention]
enabled = true
processed_retention_days = 7    # delete fully-processed events after 7 days
dead_letter_retention_days = 30  # delete dead-lettered events after 30 days
cleanup_interval_secs = 3600     # run hourly
batch_limit = 1000               # max rows per cycle
```

The worker deletes `outbox_events` rows whose deliveries are all in a terminal state (all `processed_at != NULL`, or all `dead_letter = TRUE`) older than the configured retention window. ON DELETE CASCADE removes the corresponding `outbox_deliveries` rows.

An event must have at least one delivery row to be eligible: an event that was never scheduled is never deleted, so a missed event cannot be silently discarded (see [Commit-order safety](#commit-order-safety)).

Monitor via `outbox_retention_deletions_total{reason}` and `outbox_retention_oldest_event_age_seconds`.

## Schema ownership

`database.schema_mode` says who owns and migrates the outbox tables.

| Key | Default | Meaning |
|-----|---------|---------|
| `database.schema_mode` | `managed` | `managed`: the dispatcher runs its embedded migrations at startup (unless `--skip-migrations`) and refuses to start on a database whose `_sqlx_migrations` history is ahead of the binary. `external`: the application owns and migrates the tables; the dispatcher never reads or writes `_sqlx_migrations`, verifies at startup that every object it needs exists, and refuses the `migrate` subcommand. |

Valid values are `managed` and `external` (lowercase). Override with `APP__DATABASE__SCHEMA_MODE`; a change takes effect after a restart. How to set up external mode, how to run migration `0002` and how to upgrade: [Sharing the application's database](deployment.md#sharing-the-applications-database-external-schema-mode).

## Config changes

Config changes require a restart. There is no hot-reload mechanism; rolling the
dispatcher one replica at a time is the safe path for multi-replica deployments.
`[signing_keys]`, `[dispatch]`, and `[observability]` settings all take effect
after the restart.

For signing-key rotation specifics, see §Signing key rotation above.
