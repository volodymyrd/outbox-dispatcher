# Deployment Guide

This guide covers running `outbox-dispatcher` in production.

## Prerequisites

- Postgres 14 or later
- Docker (recommended) **or** a pre-built binary from the [releases page](https://github.com/volodymyrd/outbox-dispatcher/releases)

## Quick start with Docker Compose

```bash
# Generate secrets
export ADMIN_TOKEN="$(openssl rand -hex 32)"
export MY_HMAC_SECRET="$(openssl rand -base64 48)"

# Copy and edit the production config (must live next to the compose file)
cp examples/config.production.toml examples/config.prod.toml
# Edit examples/config.prod.toml: set [signing_keys] entries, tune [dispatch], etc.

# Start Postgres + dispatcher (first run builds the image locally — ~3 min)
docker compose -f examples/docker-compose.with-postgres.yml up -d --build

# Check readiness
curl http://localhost:9090/ready
```

## Configuration layers

Config is loaded in this order — later entries win:

| Source | Path | Required |
|--------|------|----------|
| Base defaults | `envs/app_config.toml` (baked into image) | Yes |
| Env override | `envs/app_config_${APP_ENV}.toml` | No |
| Local secrets | `.env.toml` | No |
| Env vars | `APP__*` / `DATABASE_URL` / `ADMIN_TOKEN` | No |

`APP_ENV` defaults to `local`; set to `prod` in production.

### Required settings

| Setting | How to set |
|---------|-----------|
| `database.url` | `DATABASE_URL` env var |
| `admin.auth_token` | `ADMIN_TOKEN` env var |
| Signing secrets | One env var per key, named in `[signing_keys]` |

### Signing keys

Add a stanza per key id that publishers reference in their `callbacks` JSONB:

```toml
# envs/app_config_prod.toml
[signing_keys]
"payments-v1"       = { secret_env = "PAYMENTS_HMAC_SECRET" }
"notifications-v1"  = { secret_env = "NOTIFICATIONS_HMAC_SECRET" }
```

Generate a secret (must decode to ≥ 32 bytes):

```bash
openssl rand -base64 48   # 48 random bytes → 64 base64 chars
```

Export it before starting the process:

```bash
export PAYMENTS_HMAC_SECRET="<base64 value>"
```

## Database setup

The dispatcher runs migrations automatically on startup. To run them manually (e.g. pre-deploy verification):

```bash
DATABASE_URL=postgres://... outbox-dispatcher migrate
```

To skip migrations and start directly (useful when migrations are managed externally):

```bash
outbox-dispatcher --skip-migrations
```

## Running the binary directly

```bash
export DATABASE_URL="postgres://outbox:outbox@localhost:5432/outbox_dispatcher"
export ADMIN_TOKEN="$(openssl rand -hex 32)"
export APP_ENV=prod

outbox-dispatcher
```

Verbose logging:

```bash
RUST_LOG=debug outbox-dispatcher
```

## Exposed ports

| Port | Purpose |
|------|---------|
| `9090` | Admin HTTP API (requires `Authorization: Bearer <ADMIN_TOKEN>`) |
| `9091` | Prometheus `/metrics` scrape endpoint (unauthenticated) |

## Health and readiness

| Endpoint | Auth | Purpose |
|----------|------|---------|
| `GET /health` | None | Liveness: always returns `200 "ok"` if the process is alive |
| `GET /ready` | None | Readiness: checks DB connectivity, LISTEN status, and scheduler heartbeat |

Readiness returns `503` if:
- The database ping fails
- The `LISTEN` connection to Postgres is down
- The scheduler has not completed a cycle within `2 × poll_interval`

## Scaling and multi-replica deployment

Multiple replicas can run against the same database safely. The `locked_until` mechanism prevents duplicate delivery:

- Each dispatcher locks a delivery row before invoking the webhook.
- Concurrent dispatchers skip rows already locked.
- If a replica crashes mid-call, the lock expires after `handler_timeout + lock_buffer` and the row becomes eligible for retry.

Recommendations:
- Keep `dispatch_concurrency` ≤ `database.max_connections` per replica to avoid pool starvation.
- Set `database.max_connections` to a value that fits within Postgres's `max_connections` budget, divided by replica count.

## Cloud Run

`outbox-dispatcher` is a long-running worker, not a request-driven service. The `LISTEN` loop, the poll timer, delivery dispatch and the sweeps all run in the background, outside any HTTP request. Cloud Run can host it only as an always-on instance:

- **`--min-instances=1`.** An instance that Cloud Run has scaled to zero does nothing: nothing is listening for new events and nothing is dispatching or retrying deliveries.
- **CPU always allocated (`--no-cpu-throttling`, instance-based billing).** With the default request-based billing, CPU is throttled whenever the instance is not serving a request, which stalls the `LISTEN` loop, the poll timer and in-flight dispatch.

```bash
gcloud run deploy outbox-dispatcher \
  --image <your-image> \
  --min-instances=1 \
  --no-cpu-throttling
```

An always-running instance with always-allocated CPU is billed continuously, so this deployment does not fit Cloud Run's free tier.

Key settings for the config file:

```toml
[database]
max_connections = 5        # keep the pool small: every instance holds its own connections
acquire_timeout_secs = 5

[dispatch]
dispatch_concurrency = 4   # stay comfortably below max_connections

[admin]
bind = "0.0.0.0:8080"      # Cloud Run routes traffic to $PORT (default 8080)
```

Cloud Run injects a `$PORT` env var (default `8080`). `outbox-dispatcher` does
not read `$PORT` directly — set `admin.bind = "0.0.0.0:8080"` (or pass
`APP__ADMIN__BIND=0.0.0.0:8080`) so the admin listener matches.

## Kubernetes

A minimal Deployment:

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: outbox-dispatcher
spec:
  replicas: 2
  selector:
    matchLabels:
      app: outbox-dispatcher
  template:
    metadata:
      labels:
        app: outbox-dispatcher
      annotations:
        prometheus.io/scrape: "true"
        prometheus.io/port: "9091"
    spec:
      containers:
        - name: dispatcher
          image: ghcr.io/volodymyrd/outbox-dispatcher:latest
          env:
            - name: APP_ENV
              value: prod
            - name: DATABASE_URL
              valueFrom:
                secretKeyRef:
                  name: outbox-dispatcher-secrets
                  key: database-url
            - name: ADMIN_TOKEN
              valueFrom:
                secretKeyRef:
                  name: outbox-dispatcher-secrets
                  key: admin-token
          ports:
            - containerPort: 9090
              name: admin
            - containerPort: 9091
              name: metrics
          livenessProbe:
            httpGet:
              path: /health
              port: admin
            initialDelaySeconds: 5
            periodSeconds: 10
          readinessProbe:
            httpGet:
              path: /ready
              port: admin
            initialDelaySeconds: 10
            periodSeconds: 10
          volumeMounts:
            - name: config
              mountPath: /app/envs/app_config_prod.toml
              subPath: app_config_prod.toml
              readOnly: true
      volumes:
        - name: config
          configMap:
            name: outbox-dispatcher-config
```

## Upgrading

1. Pull the new image (or binary).
2. The dispatcher validates that the database schema version is not newer than the binary. If it is, startup is refused — upgrade the binary first.
3. Deploy the new binary/image. Migrations run automatically on startup.
4. For zero-downtime: run old and new replicas concurrently during rollout. The schema is forward-compatible within a major version.

### Upgrading to 1.0.1

1.0.1 fixes a scheduling gap: an event whose publishing transaction committed after a higher-id event could be skipped by the scheduler's cursor and never delivered (see [Commit-order safety](operations.md#commit-order-safety)). It adds migration `0002`, an index on `outbox_events (created_at)` used by the new lookback sweep. The two new `[dispatch]` keys have defaults: an unset `schedule_lookback_secs` is 600, or twice the worst-case gap between sweeps (`schedule_lookback_interval_secs + poll_interval_secs + ceil(batch_size / dispatch_concurrency) × 300`, the per-callback `timeout_seconds` ceiling) when that is larger, so an existing config keeps validating. An explicit `schedule_lookback_secs` must exceed that gap or 1.0.1 (including `migrate`) refuses to start.

1. **Run `migrate` before deploying 1.0.1.** The index is built with `CREATE INDEX CONCURRENTLY`, so publishers are not blocked, but on a large `outbox_events` table the build takes a while (and it waits for transactions that were already open when it started, so a long-running publishing transaction delays it); it is best kept out of replica startup. Do not let 1.0.0 replicas (re)start while it runs (pause rollouts, scale-ups and voluntary evictions): a starting 1.0.0 replica blocks on the migration lock the build holds, and Postgres breaks that deadlock by aborting one side, possibly the index build (step 2). `migrate` waits (logging "another instance is running migrations; waiting for the migration lock") while any process holds the migration lock. A 1.0.0 replica keeps that lock on a pooled connection for up to 30 minutes after it starts, so run `migrate` once every 1.0.0 replica has been up for more than 30 minutes, or expect it to wait that long. Run the 1.0.1 binary's `migrate` subcommand against the database (it validates the full configuration first, so give it the same environment as the long-running process):

   ```bash
   DATABASE_URL=postgres://... outbox-dispatcher migrate
   ```

2. **If the concurrent index build fails** (deadlock, or the process killed mid-build), Postgres leaves an `INVALID` index behind, and a later run would skip it (`CREATE INDEX CONCURRENTLY IF NOT EXISTS`) and record the migration as applied. After migrations, while still holding the migration lock, the dispatcher (and `migrate`) checks `idx_outbox_events_created_at` and, if it is `INVALID` or missing, drops and rebuilds it automatically. The runner disables `statement_timeout` and `lock_timeout` for its migration session, so a role-level timeout does not cancel the build. On a large table, run `migrate` again (with rollouts still paused) rather than leaving the repair to replica startup: a replica rebuilds before it serves `/health`, so a liveness probe can kill it mid-build and leave the index `INVALID` again. If the rebuild itself fails, startup stops with an error. If another session is building an index in the database at that moment (including a by-hand build of this one), startup and `migrate` skip the rebuild with a warning and still succeed, so check `pg_index.indisvalid` afterwards and re-run `migrate` once that build has finished. To build it by hand, first stop every dispatcher that runs migrations, or run them with `--skip-migrations`, so that no replica drops the index between your two statements. Build the index in a session with no `statement_timeout` or `lock_timeout` (`SET statement_timeout = 0; SET lock_timeout = 0`), as two separate statements, and restart:

   ```sql
   DROP INDEX CONCURRENTLY IF EXISTS idx_outbox_events_created_at;
   CREATE INDEX CONCURRENTLY idx_outbox_events_created_at ON outbox_events (created_at);
   ```

3. Roll out the 1.0.1 image or binary as usual. Replicas that are already running 1.0.0 keep working against the migrated schema, but a 1.0.0 replica that restarts afterwards refuses to start: the migration runner fails with "migration 2 was previously applied but is missing in the resolved migrations" (or, with `--skip-migrations`, the downgrade guard described above). To go back to 1.0.0 after migrating, remove the index and the migration record first, as two separate statements (`DROP INDEX CONCURRENTLY` cannot run inside a transaction block):

   ```sql
   DROP INDEX CONCURRENTLY idx_outbox_events_created_at;
   DELETE FROM _sqlx_migrations WHERE version = 2;
   ```

To opt out of the sweep, set `dispatch.schedule_lookback_secs = 0`; the migration and index are still applied.
