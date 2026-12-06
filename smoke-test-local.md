# Local Smoke Tests — outbox-dispatcher

Two layers of local validation before tagging a release:

1. **Automated Rust integration tests** — run from source against a throwaway Postgres container (testcontainers). No manual setup beyond Docker.
2. **Manual walkthrough** — exercises the compiled binary against a persistent local Postgres and a live HTTP receiver, mirroring the published-image smoke test described in [`RELEASING.md`](RELEASING.md) §5.

---

## 1. Automated Tests (primary gate)

**Prerequisite:** Docker Desktop running.

```bash
cd outbox-dispatcher
cargo test --test e2e_smoke -- --nocapture
```

What the tests verify:

| Test | Wake path | What it catches |
|------|-----------|-----------------|
| `poll_timer_path_managed_delivery` | Poll-timer fires after 500 ms | Regression for the drain-loop stall bug (`try_recv` blocking) |
| `notify_path_managed_delivery` | `pg_notify` wakes scheduler immediately | LISTEN/NOTIFY end-to-end latency |

Both tests:
- Start a fresh Postgres 16 container via testcontainers
- Run migrations
- Mount a wiremock server as the webhook receiver (always returns 200)
- Assert exactly one `POST /webhook` was received
- Assert `outbox_deliveries.processed_at IS NOT NULL` within 15 s

To run the full test suite (unit + integration):

```bash
cargo test --workspace
```

---

## 2. Manual Walkthrough

Use this when you want to exercise the full binary (`cargo run`) from source against the persistent local Postgres, with a real HTTP server.

**Prerequisites:** Docker Desktop running, Python 3.

### Step 1 — Start Postgres

```bash
cd outbox-dispatcher
docker compose down -v
docker compose up -d
```

Verify it is healthy:

```bash
docker compose ps
```

Expected:

```
NAME                IMAGE               STATUS
outbox-postgres     postgres:16         Up (healthy)
```

### Step 2 — Run migrations

`SQLX_OFFLINE=true` is required so the compiler uses the checked-in `.sqlx/` cache
instead of trying to verify queries against the (not-yet-migrated) live database.

```bash
SQLX_OFFLINE=true \
  DATABASE_URL=postgres://outbox:outbox@localhost:5434/outbox_dispatcher \
  cargo run -- migrate
```

**Verify migrations applied:**

```bash
psql postgres://outbox:outbox@localhost:5434/outbox_dispatcher
```

```sql
SELECT version, description, success
FROM _sqlx_migrations
ORDER BY version;
```

Expected:

```
 version |       description       | success
---------+-------------------------+---------
       1 | initial schema          | t
       2 | events created at index | t
(2 rows)
```

```sql
SELECT table_name
FROM information_schema.tables
WHERE table_schema = 'public'
ORDER BY table_name;
```

Expected:

```
    table_name
-------------------
 _sqlx_migrations
 outbox_deliveries
 outbox_events
(3 rows)
```

### Step 3 — Start an HTTP receiver (new terminal, leave running)

```bash
python3 -c "
from http.server import HTTPServer, BaseHTTPRequestHandler
class H(BaseHTTPRequestHandler):
    def do_POST(self):
        n = int(self.headers.get('Content-Length', 0))
        body = self.rfile.read(n)
        print('=== webhook received ===')
        for k, v in self.headers.items():
            print(f'  {k}: {v}')
        print('  body:', body.decode())
        self.send_response(200)
        self.end_headers()
    def log_message(self, *a): pass
HTTPServer(('', 8080), H).serve_forever()
"
```

### Step 4a — Managed mode

**Insert the event** (in the psql session from Step 2):

```sql
INSERT INTO outbox_events (kind, aggregate_type, aggregate_id, payload, callbacks)
VALUES (
  'user.registered@v1',
  'user',
  gen_random_uuid(),
  '{"email": "smoke@example.com"}'::jsonb,
  '[{
    "name": "smoke_managed",
    "url":  "http://localhost:8080/webhook",
    "mode": "managed"
  }]'::jsonb
);
```

Expected:

```
INSERT 0 1
```

**Verify the event is queued and no deliveries exist yet:**

```sql
SELECT id, kind, aggregate_type, created_at
FROM outbox_events
ORDER BY id DESC
LIMIT 1;
```

Expected:

```
 id |        kind         | aggregate_type |          created_at
----+---------------------+----------------+-------------------------------
  1 | user.registered@v1  | user           | 2026-05-27 10:00:00.123456+00
(1 row)
```

```sql
SELECT COUNT(*) FROM outbox_deliveries;
```

Expected:

```
 count
-------
     0
(1 row)
```

(The dispatcher schedules delivery rows on its first cycle — they don't exist yet.)

**Start the dispatcher (new terminal):**

```bash
SQLX_OFFLINE=true \
  RUST_LOG=debug \
  DATABASE_URL=postgres://outbox:outbox@localhost:5434/outbox_dispatcher \
  APP__ADMIN__AUTH_TOKEN=smoke-token \
  APP__DISPATCH__DISPATCH_CONCURRENCY=4 \
  APP__DISPATCH__ALLOW_INSECURE_URLS=true \
  APP__DISPATCH__ALLOW_PRIVATE_IP_TARGETS=true \
  APP__DISPATCH__ALLOW_UNSIGNED_CALLBACKS=true \
  cargo run -- --skip-migrations
```

**Expected log output:**

```
INFO LISTEN connection established channel="outbox_events_new"
INFO scheduler poll-timer fired   (or: received NOTIFY)
INFO webhook accepted             delivery_id=1 status=200 OK
```

**Verify the delivery row is terminal:**

```sql
SELECT callback_name, completion_mode, attempts,
       dispatched_at IS NOT NULL AS dispatched,
       processed_at  IS NOT NULL AS processed,
       dead_letter,
       last_error
FROM outbox_deliveries
WHERE callback_name = 'smoke_managed';
```

Expected:

```
 callback_name  | completion_mode | attempts | dispatched | processed | dead_letter | last_error
----------------+-----------------+----------+------------+-----------+-------------+------------
 smoke_managed  | managed         |        1 | t          | t         | f           |
(1 row)
```

**Verify the HTTP receiver** printed the `X-Outbox-*` headers:

```
=== webhook received ===
  content-type: application/json
  x-outbox-event-id: <uuid>
  x-outbox-delivery-id: 1
  x-outbox-callback-name: smoke_managed
  x-outbox-kind: user.registered@v1
  x-outbox-mode: managed
  x-outbox-attempt: 1
  body: {"delivery_id":1,"event_id":"<uuid>","kind":"user.registered@v1",...}
```

**Verify Prometheus metrics** (dispatcher must still be running):

```bash
curl -s http://localhost:9091/metrics | grep -E '^outbox_(events|deliveries|listener|cycle)'
```

Expected (values may vary, all non-zero):

```
outbox_events_total{kind="user.registered@v1"} 1
outbox_deliveries_total{callback="smoke_managed",mode="managed",result="ok"} 1
outbox_listener_connection_status 1
outbox_cycle_duration_seconds_count 1
```

- `outbox_events_total` — 1 event scheduled
- `outbox_deliveries_total{result="ok"}` — 1 successful HTTP delivery
- `outbox_listener_connection_status` — 1 means LISTEN connection is up
- `outbox_cycle_duration_seconds_count` — at least 1 full scheduler cycle completed

Stop the dispatcher with `Ctrl-C`.

---

### Step 4b — External mode

**Insert a new event** with `"mode": "external"`:

```sql
INSERT INTO outbox_events (kind, aggregate_type, aggregate_id, payload, callbacks)
VALUES (
  'user.registered@v1',
  'user',
  gen_random_uuid(),
  '{"email": "external@example.com"}'::jsonb,
  '[{
    "name": "smoke_external",
    "url":  "http://localhost:8080/webhook",
    "mode": "external",
    "external_completion_timeout_seconds": 300
  }]'::jsonb
);
```

Expected:

```
INSERT 0 1
```

**Start the dispatcher** (same command as Step 4a) and wait for the webhook log line.

**Verify state immediately after webhook delivery** — `dispatched_at` set, `processed_at` still NULL:

```sql
SELECT callback_name, completion_mode, attempts,
       dispatched_at IS NOT NULL AS dispatched,
       processed_at  IS NOT NULL AS processed,
       dead_letter,
       last_error
FROM outbox_deliveries
WHERE callback_name = 'smoke_external';
```

Expected:

```
 callback_name  | completion_mode | attempts | dispatched | processed | dead_letter | last_error
----------------+-----------------+----------+------------+-----------+-------------+------------
 smoke_external | external        |        1 | t          | f         | f           |
(1 row)
```

**Confirm completion** (simulates the external consumer calling back):

```sql
UPDATE outbox_deliveries
SET processed_at = now()
WHERE callback_name = 'smoke_external'
  AND processed_at IS NULL;
```

Expected:

```
UPDATE 1
```

**Verify the row is now terminal** (no further redelivery attempts):

```sql
SELECT callback_name, completion_mode, attempts,
       dispatched_at IS NOT NULL AS dispatched,
       processed_at  IS NOT NULL AS processed,
       dead_letter
FROM outbox_deliveries
WHERE callback_name = 'smoke_external';
```

Expected:

```
 callback_name  | completion_mode | attempts | dispatched | processed | dead_letter
----------------+-----------------+----------+------------+-----------+-------------
 smoke_external | external        |        1 | t          | t         | f
(1 row)
```

**Verify Prometheus metrics** (dispatcher must still be running):

```bash
curl -s http://localhost:9091/metrics | grep -E '^outbox_(events|deliveries|listener|cycle)'
```

Expected (after both 4a and 4b have run):

```
outbox_events_total{kind="user.registered@v1"} 2
outbox_deliveries_total{callback="smoke_managed",mode="managed",result="ok"} 1
outbox_deliveries_total{callback="smoke_external",mode="external",result="ok"} 1
outbox_listener_connection_status 1
outbox_cycle_duration_seconds_count 2
```

- `outbox_events_total` — 2 total events scheduled (managed + external)
- `outbox_deliveries_total{result="ok"}` — one successful delivery per callback
- No `result="transient"` or `result="invalid"` lines should appear

Stop the dispatcher with `Ctrl-C`.

---

### Cleanup

```bash
docker compose down        # stop Postgres (keeps data volume)
docker compose down -v     # stop Postgres and wipe data volume (clean slate)
```
