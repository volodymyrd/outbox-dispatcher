---
name: security-audit
description: Security checklist for outbox-dispatcher — HMAC webhook signing, admin API bearer auth, SSRF on callback URLs, outbound HTTP hardening, secret hygiene, keyring rotation, info leakage, and CI/container supply chain. Used by the review-security agent inside the /review loop; can also be invoked directly.
---

# Security audit checklist — outbox-dispatcher

**Owns:** signing/verification, admin authN, SSRF, outbound HTTP hardening, secrets, keyring, info
leakage, supply chain.
**Defers:** generic idioms → `rust-review` · SQL correctness → `db-review` (but SQL built from
untrusted input is yours) · missing tests → `coverage-analysis`.

Be aggressive on Critical/High. Never propose disabling a check as a "fix".
Finding format, severity scale and categories: `.claude/review/FINDING_FORMAT.md` (category is always `Security`).

## 1. HMAC signing (`crates/http-callback/src/signing.rs`)

- [ ] HMAC is fed the **raw body bytes** via `mac.update(body)` — never `String::from_utf8_lossy(body)` (mutates non-UTF-8 with U+FFFD) or `format!("{ts}.{body}")` (allocates the full payload). Stream `format!("{ts}.")`, then `body`
- [ ] Verification uses `mac.verify_slice(...)` (constant time) — never `==` on hex strings or decoded bytes
- [ ] Header format is exactly `t=<unix_seconds>,v1=<lowercase_hex>`; multiple `v1=` values (key rotation) handled deliberately
- [ ] Timestamp is the dispatch time and is part of the signed material (replay protection on the receiver side)

## 2. Keyring (`crates/core/src/keyring.rs`)

- [ ] Unknown / retired `signing_key_id` produces a clear error, never a silent fallback to another key or an unsigned request
- [ ] Minimum key length enforced at load time
- [ ] Keys loaded from env / secret files, never from committed TOML

## 3. Admin API (`crates/admin-api/src/auth.rs`, `routes.rs`)

- [ ] Every `/v1/...` route sits behind the bearer middleware; `/health` and `/ready` are the only open routes and expose no internals
- [ ] Token comparison uses `subtle::ConstantTimeEq` on equal-length inputs (length mismatch must not short-circuit in a timing-observable way beyond what `subtle` allows)
- [ ] Missing/malformed `Authorization` header → 401 without detail; empty configured token is rejected at startup, not treated as "auth disabled"
- [ ] Path/query params typed (`Path<i64>`, `Path<Uuid>`); list limits clamped
- [ ] Mutating admin routes (replay, retry, cancel) cannot be used to bypass dead-letter/attempt invariants

## 4. SSRF / callback targets (`crates/core/src/callbacks.rs`)

- [ ] Scheme limited to `http`/`https`
- [ ] Denylist covers loopback, RFC1918, link-local (incl. `169.254.169.254` metadata), CGNAT `100.64/10`, unspecified, multicast, and the IPv6 equivalents (`::1`, `fc00::/7`, `fe80::/10`, IPv4-mapped `::ffff:…`)
- [ ] Hostnames resolving to denied addresses are rejected at **connect** time, not only at parse time (DNS rebinding) — or the gap is documented as accepted
- [ ] Redirects are disabled, or every hop is re-validated against the denylist

## 5. Outbound HTTP (`crates/http-callback/src/client.rs`)

- [ ] Connect + total timeouts set; TLS verification never disabled
- [ ] Response bodies read with a size cap (a hostile receiver cannot OOM the dispatcher)
- [ ] Receiver response bodies are not logged verbatim at `info`/`warn` (may echo payload PII)

## 6. Secrets & configuration

- [ ] No `#[derive(Debug)]` on types holding secrets (signing keys, admin token, DSN with password) — custom `Debug` masks them
- [ ] Secrets never appear in `tracing` fields, error messages, panic messages, or metrics labels
- [ ] Sensitive config read from env / `.env.toml` (gitignored); `envs/*.toml`, `examples/*.toml`, `docker/*` contain no real secrets
- [ ] Error strings returned by the admin API do not include SQL text, DSNs or stack traces

## 7. Supply chain & runtime (`.github/workflows/*`, `docker/*`)

- [ ] No `pull_request_target` workflow that checks out PR head code with secrets in scope
- [ ] Third-party actions pinned (SHA or at least major version from a trusted publisher); `permissions:` least-privilege
- [ ] Release workflow secrets scoped to the release job only
- [ ] Container runs as non-root; no secrets baked into image layers

## Severity guide

| Severity | Examples |
|:--|:--|
| Critical | Signature forgeable / non-constant-time compare; admin route without auth; SSRF to metadata/loopback; secret in logs |
| High | DNS-rebinding gap without documentation; unbounded response read; empty admin token accepted |
| Medium | Over-broad error messages; missing timeout on a non-hot path; unpinned action |
| Low | Hardening, defense in depth |

## Scope discipline

- Do not duplicate findings owned by `rust-review` / `db-review`.
- A finding needs a concrete attacker capability and outcome. "Could be risky" is not a finding.

Interactive use (no `output_path`): print findings in the shared format, then a severity table and
the top 3 fixes.
