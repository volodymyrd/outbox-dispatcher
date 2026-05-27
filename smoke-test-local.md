# Local Smoke Tests — outbox-dispatcher

Two layers of local validation before tagging a release:

1. **Automated Rust integration tests** — run from source against a throwaway Postgres container (testcontainers). No manual setup beyond Docker.
2. **Manual walkthrough** — exercises the compiled binary against a persistent local Postgres and a live HTTP receiver, mirroring the production image smoke test described in `TODO/ship-v1.0.0.md`.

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
docker compose up -d
```

Verify it is healthy:

```bash
docker compose ps
```

### Step 2 — Run migrations

```bash
DATABASE_URL=postgres://outbox:outbox@localhost:5434/outbox_dispatcher \
  cargo run -- migrate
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

**Insert the event:**

```bash
psql postgres://outbox:outbox@localhost:5434/outbox_dispatcher
```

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

**Start the dispatcher (new terminal):**

```bash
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

**Verify in Postgres:**

```sql
SELECT callback_name, attempts, dispatched_at, processed_at, last_error
FROM outbox_deliveries
WHERE callback_name = 'smoke_managed';
```

Expected: `dispatched_at` and `processed_at` both non-NULL, `last_error` NULL.

**Verify the receiver** printed the `X-Outbox-*` headers:

```
X-Outbox-Event-Id:       <uuid>
X-Outbox-Delivery-Id:    1
X-Outbox-Callback-Name:  smoke_managed
X-Outbox-Kind:           user.registered@v1
X-Outbox-Mode:           managed
X-Outbox-Attempt:        1
```

Stop the dispatcher with `Ctrl-C`.

### Step 4b — External mode

Same as Step 4a, but change `"mode": "external"` in the INSERT:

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
    "mode": "external"
  }]'::jsonb
);
```

After the dispatcher sends the webhook:

- `dispatched_at` is set; `processed_at` is NULL (external mode waits for caller to confirm).

Confirm completion via direct SQL:

```sql
UPDATE outbox_deliveries
SET processed_at = now()
WHERE callback_name = 'smoke_external'
  AND processed_at IS NULL;
```

Then verify no redelivery: the row should remain terminal (no further attempts).

### Cleanup

```bash
docker compose down        # stop Postgres (keeps data volume)
docker compose down -v     # stop Postgres and wipe data volume (clean slate)
```
