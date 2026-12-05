---
name: coverage-analysis
description: Test-coverage gap analysis for outbox-dispatcher. Maps every public function and branch in the target to existing tests, flags untested error paths (lock contention, signature mismatch, schema downgrade, dead-letter, SSRF denylist, config validation, sweep/retention invariants) and prioritizes them by risk. Used by the review-coverage agent inside the /review loop.
---

# Coverage analysis — outbox-dispatcher

Output is a set of "missing test" findings concrete enough for the implementator to write the test
without further design. Static analysis only — do not run `cargo`.

Finding format, severity scale and categories: `.claude/review/FINDING_FORMAT.md` (category `Testing`).

## Test conventions in this repo

- Unit tests live in `#[cfg(test)] mod tests` inside the module. The `Repo` trait is mocked by a
  **hand-rolled `MockRepo`** inside each test module (`dispatch.rs`, `scheduler.rs`, `retention.rs`,
  `admin-api/src/routes.rs`) — there is no `mockall` dependency. Follow the existing pattern of the
  module you are in.
- Integration tests: `crates/core/tests/*.rs`, `crates/bin/tests/e2e_smoke.rs`, using `testcontainers`
  (`postgres:16-alpine`). Use them for anything whose correctness depends on real SQL.
- Test names follow `<function>_<scenario>`.
- Target > 90 % coverage per module; both happy path and every error branch.

## Procedure

1. Enumerate testable units in the target: every `pub fn` / `pub async fn`, trait impl method with
   logic, `From`/`TryFrom` impl, `thiserror` variant, `match` arm, early `return Err(..)`, and `?` whose
   error case changes behavior.
2. For each, `Grep` the target's `mod tests` and the crate's `tests/` for a test that exercises it.
   A test that only covers the happy path does not cover the error arms.
3. Always check these high-risk scenarios when the target owns the code:
   - claim contention: two dispatchers, one row → exactly one delivery
   - `locked_until` expiry → row reclaimed after a crash
   - backoff at `attempt == 0`, at the last schedule index, and beyond it
   - `Retry-After` as floor (smaller, larger, malformed, HTTP-date form)
   - dead-letter transition at `max_attempts`
   - signature: valid, single-byte flip, wrong key id, non-UTF-8 body
   - SSRF denylist: each denied range incl. IPv6 and IPv4-mapped forms
   - `validate_schema`: fresh DB (`42P01`), older schema, newer schema (downgrade refusal)
   - lookback sweep schedules a late-committed event exactly once; retention skips events without a delivery row
   - `AppConfig::validate()`: one negative test per validated field
   - admin auth: missing header, wrong scheme, wrong token, empty configured token
4. Prioritize: correctness-of-delivery and security gaps first, then business branches, then error
   propagation, then remaining happy paths.

## Finding specifics

- `**Location:**` is the untested function (`path:line` of its signature).
- `**Context:**` is the function signature plus the untested branch.
- `**Fix:**` is a complete test scaffold in the module's existing style (setup, act, assert), naming the
  test `<function>_<scenario>`.

Severity: `High` — untested delivery-correctness or security branch · `Medium` — untested business or
error-propagation branch · `Low` — happy path covered only transitively.

## Scope discipline

- Flag only **missing** coverage, never the quality of existing tests (that is `rust-review`).
- Do not invent edge cases for headcount; if a function is exhaustively covered, say nothing.
- Only functions/branches **defined in the target** — never gaps in sibling files.
