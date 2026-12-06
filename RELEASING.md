# Releasing outbox-dispatcher

This is the canonical end-to-end release process. The same flow covers
major, minor, and patch releases — the only thing that changes is the tag.

> **TL;DR:** verify `main` is green → push a `vMAJOR.MINOR.PATCH` tag → wait for
> `release.yml` → run the smoke tests against the published artefact → promote
> the image to `latest` → announce.

---

## 1. What the release pipeline does

`.github/workflows/release.yml` is triggered on tags matching
`v[0-9]+.[0-9]+.[0-9]+`. On every tag push it:

1. Re-runs the full CI suite (`check` → `lint` → unit tests → integration
   tests against a real Postgres via `testcontainers` → build) on the tagged
   commit, gated via `workflow_call` from `ci.yml`.
2. Cross-compiles release binaries for three targets:
   - `x86_64-unknown-linux-gnu` → `outbox-dispatcher-linux-x86_64`
   - `aarch64-unknown-linux-gnu` → `outbox-dispatcher-linux-aarch64`
   - `aarch64-apple-darwin`     → `outbox-dispatcher-darwin-aarch64`
3. Builds and pushes a multi-arch (`linux/amd64`, `linux/arm64`) GHCR image at
   `ghcr.io/volodymyrd/outbox-dispatcher`. The `docker/metadata-action`
   produces `MAJOR`, `MAJOR.MINOR`, and `MAJOR.MINOR.PATCH` tags
   automatically; `latest` is **not** pushed by the workflow on tag events and
   is promoted manually after smoke-testing (see step 6).
4. Creates a GitHub Release with auto-generated notes and uploads all three
   binaries as release assets.

If any step fails, no partial release is published — fix forward on `main` and
push a new patch tag.

---

## 2. Versioning policy

Semver. Schema version is tracked separately and visible in metrics and logs.

| Bump  | When |
|-------|------|
| MAJOR | Breaking schema change, breaking webhook protocol change, or breaking config change |
| MINOR | New feature, new optional config field, additive schema change |
| PATCH | Bug fixes only |

The dispatcher binary, the `outbox-dispatcher-core` crate (once published),
and the publisher libraries (separate repos) all version against the schema
version. Schema v1 means all 1.x releases. A v2 schema is a coordinated
release across all components, with a documented migration path.

---

## 3. Pre-flight checklist

Run these before tagging. Each one is cheap; skipping them risks a wasted tag.

- [ ] `main` is green on CI (`.github/workflows/ci.yml` on `HEAD`).
- [ ] `CHANGELOG.md` or release notes draft covers everything since the last
      tag. The release workflow auto-generates notes from PR titles, but a
      human-curated "Highlights" section is worth adding to the GitHub Release
      after publish.
- [ ] No uncommitted local changes (`git status` is clean).
- [ ] You are on `main` and up to date with the remote (`git pull --ff-only`).
- [ ] Any version strings in code that are not derived from `Cargo.toml` are
      bumped (currently none — `Cargo.toml` is the single source of truth).

---

## 4. Tag and push

```bash
git tag vMAJOR.MINOR.PATCH                # e.g. v1.0.0
git push origin refs/tags/vMAJOR.MINOR.PATCH
```

Open the **Actions** tab and watch `release.yml`. Expect ~10–15 minutes
end-to-end on the first run (Docker layer cache cold). Subsequent patch
releases on the same minor finish faster.

If `release.yml` fails:
- **CI gate failed.** Fix on `main`, delete the tag locally and remotely
  (`git push --delete origin vMAJOR.MINOR.PATCH`; `git tag -d
  vMAJOR.MINOR.PATCH`), then re-tag once green. Re-using a tag is not
  supported — bump to the next patch instead if anything was already
  published.
- **Binary build failed.** Same flow.
- **Docker push failed.** Same flow — the image is only useful when matched
  with the binaries from the same tag.

---

## 5. Smoke test against the published artefact

This is the only release gate that *cannot* be replaced by CI: it must run
against the actual published image, not a locally-built binary.

### 5.1 Prerequisites

- Docker Desktop running.
- A second terminal for the receiver.
- `psql` (or any Postgres client) reachable from the shell.

### 5.2 Start Postgres and pull the image

`docker-compose.yml` lives in the repo root, so Compose must run from there:

```bash
docker compose up -d
docker pull ghcr.io/volodymyrd/outbox-dispatcher:MAJOR.MINOR.PATCH
```

> **Retrying after a failed or partial attempt?** The tag may have been
> re-pushed with a fix (only valid before the first successful smoke);
> force-pull the fresh image and wipe the database volume so migrations start
> clean:
> ```bash
> docker pull ghcr.io/volodymyrd/outbox-dispatcher:MAJOR.MINOR.PATCH
> docker compose down -v
> docker compose up -d
> ```
> Wait for `docker compose ps` to show `healthy`, then continue.

### 5.3 Apply migrations

```bash
docker run --rm \
  -e DATABASE_URL=postgres://outbox:outbox@host.docker.internal:5434/outbox_dispatcher \
  -e APP__ADMIN__AUTH_TOKEN=smoke-token \
  -e APP__DISPATCH__DISPATCH_CONCURRENCY=8 \
  ghcr.io/volodymyrd/outbox-dispatcher:MAJOR.MINOR.PATCH migrate
```

The binary validates the full config before running any subcommand, so
`migrate` needs the same env vars as the long-running process:

- `APP__ADMIN__AUTH_TOKEN` — required; the admin API refuses to start without
  a bearer token.
- `APP__DISPATCH__DISPATCH_CONCURRENCY=8` — the base config default (16)
  exceeds `database.max_connections` (10); any value ≤ 10 passes validation.

### 5.4 Start a local HTTP receiver

A simple Python receiver that returns `200` and logs headers. Leave it
running in its own terminal:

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

The callback URL is `http://host.docker.internal:8080/webhook`. Docker
Desktop resolves `host.docker.internal` to the host loopback. On Linux
Docker substitute the bridge gateway IP (usually `172.17.0.1`).

### 5.5 Start the dispatcher

In a third terminal:

```bash
docker run --rm \
  -e DATABASE_URL=postgres://outbox:outbox@host.docker.internal:5434/outbox_dispatcher \
  -e APP__ADMIN__AUTH_TOKEN=smoke-token \
  -e APP__DISPATCH__DISPATCH_CONCURRENCY=8 \
  -e APP__DISPATCH__ALLOW_INSECURE_URLS=true \
  -e APP__DISPATCH__ALLOW_PRIVATE_IP_TARGETS=true \
  -e APP__DISPATCH__ALLOW_UNSIGNED_CALLBACKS=true \
  -p 9090:9090 \
  ghcr.io/volodymyrd/outbox-dispatcher:MAJOR.MINOR.PATCH --skip-migrations
```

To stop it later:

```bash
docker ps --filter ancestor=ghcr.io/volodymyrd/outbox-dispatcher:MAJOR.MINOR.PATCH
docker stop <container_id>
```

### 5.6 Managed-mode smoke

Connect to Postgres:

```bash
psql postgres://outbox:outbox@localhost:5434/outbox_dispatcher
```

Insert one event:

```sql
INSERT INTO outbox_events (kind, aggregate_type, aggregate_id, payload, callbacks)
VALUES (
  'user.registered@v1',
  'user',
  gen_random_uuid(),
  '{"email": "smoke@example.com"}'::jsonb,
  '[{
    "name": "smoke_managed",
    "url":  "http://host.docker.internal:8080/webhook",
    "mode": "managed"
  }]'::jsonb
);
```

Within a few seconds the dispatcher log should show a dispatch attempt
(`LISTEN/NOTIFY` wakes it immediately).

Verify in Postgres:

```sql
SELECT callback_name, attempts, dispatched_at, processed_at, last_error
FROM outbox_deliveries
WHERE callback_name = 'smoke_managed';
```

**Pass criteria:** `dispatched_at` and `processed_at` are both non-NULL,
`last_error` is NULL.

Verify on the receiver: the `X-Outbox-*` headers are present:

```
X-Outbox-Event-Id:       <uuid>
X-Outbox-Delivery-Id:    <id>
X-Outbox-Callback-Name:  smoke_managed
X-Outbox-Kind:           user.registered@v1
X-Outbox-Mode:           managed
X-Outbox-Attempt:        1
```

No `X-Outbox-Signature` is expected — `allow_unsigned_callbacks=true` and the
callback omits `signing_key_id`.

### 5.7 External-mode smoke

Same setup, but use `mode = "external"` **and** `external_completion_timeout_seconds`
(required — omitting it dead-letters the callback at schedule time):

```sql
INSERT INTO outbox_events (kind, aggregate_type, aggregate_id, payload, callbacks)
VALUES (
  'user.registered@v1',
  'user',
  gen_random_uuid(),
  '{"email": "external@example.com"}'::jsonb,
  '[{
    "name": "smoke_external",
    "url":  "http://host.docker.internal:8080/webhook",
    "mode": "external",
    "external_completion_timeout_seconds": 300
  }]'::jsonb
);
```

After the dispatcher sends the webhook and the receiver returns 2xx, verify:

- Only `dispatched_at` is set; `processed_at` is NULL.

Then write `processed_at` to complete the workflow (this is what a real
external receiver does — via SQL helper or the admin API
`POST /v1/deliveries/{id}/complete`):

```sql
UPDATE outbox_deliveries
SET processed_at = COALESCE(processed_at, now())
WHERE id = <delivery_id>;
```

**Pass criteria:** the row is now terminal (`dispatched_at` and `processed_at`
both set, `dead_letter = FALSE`, `last_error` NULL) and no redelivery follows.

Stop the dispatcher and the receiver once both smokes pass.

---

## 6. Promote the image

Once both smoke tests pass, tag the published image as `latest`. The
`MAJOR.MINOR` and `MAJOR` aliases were already pushed by `release.yml`, but
double-tag explicitly when promoting from a release candidate:

```bash
docker buildx imagetools create \
  --tag ghcr.io/volodymyrd/outbox-dispatcher:latest \
  --tag ghcr.io/volodymyrd/outbox-dispatcher:MAJOR.MINOR \
  ghcr.io/volodymyrd/outbox-dispatcher:MAJOR.MINOR.PATCH
```

`buildx imagetools create` copies the multi-arch manifest without re-pulling
or re-pushing the underlying layers, so it's safe to run multiple times.

---

## 7. Announce

- [ ] Edit the auto-generated GitHub Release notes: add a "Highlights" section
      summarising the user-visible changes (1–5 bullets).
- [ ] If the release adds a migration, name it (file name and what it creates) in
      the release notes and in `docs/deployment.md` (*Upgrading*): applications
      in `database.schema_mode = "external"` copy it into their own migrations
      and must run it before deploying the new dispatcher.
- [ ] Add the release row to `README.md`'s top-of-file callout if the bump is
      a MAJOR or notable MINOR (patches don't need the README touch).
- [ ] Post in whatever channel users follow (GitHub Discussions, internal
      Slack, etc.).

---

## 8. If the smoke test surfaces a defect

Fix forward on `main`, then publish the next patch version:

```bash
git tag vMAJOR.MINOR.PATCH+1               # e.g. v1.0.1
git push origin refs/tags/vMAJOR.MINOR.PATCH+1
```

`release.yml` re-runs end-to-end. Do **not** re-use the failed tag — once the
binaries and image carry it, the version is burned. Users who pulled the bad
artefact will pick up the patch via `latest` / `MAJOR.MINOR` on their next
pull.

The image promotion in step 6 is what actually moves real users; if the bad
release never reached `latest`, the blast radius is anyone who pinned to the
exact `MAJOR.MINOR.PATCH` tag. That's typically a handful of CI pipelines,
and a release-notes addendum is enough.

---

## 9. Rollback

There is no in-place rollback — image tags are immutable once promoted. To
revert:

1. Re-point `latest` and `MAJOR.MINOR` at the previous-good
   `MAJOR.MINOR.PATCH`:

   ```bash
   docker buildx imagetools create \
     --tag ghcr.io/volodymyrd/outbox-dispatcher:latest \
     --tag ghcr.io/volodymyrd/outbox-dispatcher:MAJOR.MINOR \
     ghcr.io/volodymyrd/outbox-dispatcher:PREVIOUS_MAJOR.MINOR.PATCH
   ```

2. Add a paragraph to the broken release's GitHub notes telling pinned users
   to downgrade to the previous tag.
3. Issue a patch with the fix and resume normal flow.

The schema is forward-compatible within a major version, so downgrading the
binary across one patch is always safe. Downgrading across a MINOR is safe
unless the release notes call out an additive schema change — even then, the
new column has a default and the old binary ignores it.

Downgrading across a MAJOR is **not** supported.

---

## 10. Reference: secrets and credentials used during release

| Where | Purpose |
|-------|---------|
| `GITHUB_TOKEN` (workflow-scoped, automatic) | GHCR push, GitHub Release create |
| The release-bot user's `docker login` (operator's machine) | Manual `imagetools` promotion in step 6 |
| The smoke-test Postgres password (`outbox`) | Local-only; lives in `docker-compose.yml` |
| `APP__ADMIN__AUTH_TOKEN=smoke-token` (smoke only) | Required-by-validation, never deployed |

The dispatcher itself reads no secrets during the release workflow — secrets
are configured per-deployment by the operator, not baked into the image.
