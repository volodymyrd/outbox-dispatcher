//! Integration tests for Phase 3 — Scheduler & wake source.
//!
//! Each test gets a fresh Postgres instance via `testcontainers`.
//! Docker must be running locally for these tests to pass.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use outbox_dispatcher_core::{
    Callback, CallbackError, CallbackTarget, DispatchConfig, EventForDelivery, PgRepo, Repo,
    run_scheduler_with_cycle_tracker, schedule_missed_events, schedule_new_deliveries,
};
use serde_json::json;
use sqlx::Row;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, postgres::PgListener};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

// ── Test helpers ───────────────────────────────────────────────────────────────

/// Spin up a fresh Postgres container, run migrations, and return a pool.
///
/// Uses Postgres 16 (alpine) because `gen_random_uuid()` is a core built-in
/// since PG 13; the testcontainers default image (`11-alpine`) predates that.
async fn setup_db() -> (PgPool, testcontainers::ContainerAsync<Postgres>) {
    let container = Postgres::default()
        .with_tag("16-alpine")
        .start()
        .await
        .expect("failed to start Postgres container");

    let host = container.get_host().await.expect("get_host");
    let port = container.get_host_port_ipv4(5432).await.expect("get_port");
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(30))
        .connect(&url)
        .await
        .expect("connect to test Postgres");

    // Run migrations from the workspace-root migrations directory.
    sqlx::migrate!("../../migrations")
        .run(&pool)
        .await
        .expect("run migrations");

    (pool, container)
}

/// Build a test `DispatchConfig` that allows unsigned callbacks and private IPs.
fn test_config() -> DispatchConfig {
    DispatchConfig {
        allow_unsigned_callbacks: true,
        allow_private_ip_targets: true,
        ..Default::default()
    }
}

/// Insert an event row directly and return its `event_id`.
///
/// Generic over the executor so a test can insert through `&pool` (autocommit) or through
/// `&mut *tx` to keep the publishing transaction open.
async fn insert_event<'e, E>(
    db: E,
    callbacks: serde_json::Value,
    payload_bytes: Option<usize>,
) -> Uuid
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let event_id = Uuid::new_v4();
    let payload = if let Some(size) = payload_bytes {
        let padding = "x".repeat(size.saturating_sub(10));
        json!({"data": padding})
    } else {
        json!({"hello": "world"})
    };

    sqlx::query(
        "INSERT INTO outbox_events \
         (event_id, kind, aggregate_type, aggregate_id, payload, metadata, callbacks) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(event_id)
    .bind("test.event@v1")
    .bind("test")
    .bind(Uuid::new_v4())
    .bind(&payload)
    .bind(json!({}))
    .bind(&callbacks)
    .execute(db)
    .await
    .expect("insert event");

    event_id
}

/// The event's internal sequential `outbox_events.id` (the cursor domain).
async fn event_row_id(pool: &PgPool, event_id: Uuid) -> i64 {
    sqlx::query("SELECT id FROM outbox_events WHERE event_id = $1")
        .bind(event_id)
        .fetch_one(pool)
        .await
        .expect("fetch event id")
        .get::<i64, _>(0)
}

async fn event_exists(pool: &PgPool, event_id: Uuid) -> bool {
    sqlx::query("SELECT COUNT(*) FROM outbox_events WHERE event_id = $1")
        .bind(event_id)
        .fetch_one(pool)
        .await
        .expect("count events")
        .get::<i64, _>(0)
        == 1
}

/// Rewrite `created_at` to `age_secs` seconds ago (database time).
async fn backdate_event(pool: &PgPool, event_id: Uuid, age_secs: f64) {
    sqlx::query(
        "UPDATE outbox_events SET created_at = now() - make_interval(secs => $2) \
         WHERE event_id = $1",
    )
    .bind(event_id)
    .bind(age_secs)
    .execute(pool)
    .await
    .expect("backdate event");
}

/// Insert a finished managed delivery row, as if the event had been delivered.
async fn insert_processed_delivery(pool: &PgPool, event_id: Uuid) {
    sqlx::query(
        "INSERT INTO outbox_deliveries \
         (event_id, callback_name, completion_mode, dispatched_at, processed_at) \
         VALUES ($1, 'cb', 'managed', now(), now())",
    )
    .bind(event_id)
    .execute(pool)
    .await
    .expect("insert processed delivery");
}

fn one_callback() -> serde_json::Value {
    json!([{"name": "notify", "url": "https://example.com/hook"}])
}

const DAY_SECS: f64 = 86_400.0;

// ── Delivery row queries (no compile-time macro, safe in test files) ───────────

struct DeliveryInfo {
    callback_name: String,
    completion_mode: String,
    dead_letter: bool,
    last_error: Option<String>,
}

async fn fetch_deliveries(pool: &PgPool, event_id: Uuid) -> Vec<DeliveryInfo> {
    sqlx::query(
        "SELECT callback_name, completion_mode, dead_letter, last_error \
         FROM outbox_deliveries WHERE event_id = $1 ORDER BY callback_name",
    )
    .bind(event_id)
    .fetch_all(pool)
    .await
    .expect("fetch deliveries")
    .into_iter()
    .map(|row| DeliveryInfo {
        callback_name: row.get("callback_name"),
        completion_mode: row.get("completion_mode"),
        dead_letter: row.get("dead_letter"),
        last_error: row.get("last_error"),
    })
    .collect()
}

async fn count_deliveries(pool: &PgPool, event_id: Uuid) -> i64 {
    sqlx::query("SELECT COUNT(*) FROM outbox_deliveries WHERE event_id = $1")
        .bind(event_id)
        .fetch_one(pool)
        .await
        .expect("count deliveries")
        .get::<i64, _>(0)
}

// ── Phase 3 integration tests ──────────────────────────────────────────────────

/// Happy path: valid callbacks → delivery rows created with correct names and mode.
#[tokio::test]
async fn schedule_creates_delivery_rows_for_valid_callbacks() {
    let (pool, _container) = setup_db().await;
    let repo = Arc::new(PgRepo::new(pool.clone(), test_config()));

    let event_id = insert_event(
        &pool,
        json!([
            {"name": "notify", "url": "https://example.com/hook"},
            {"name": "log_cb", "url": "https://log.example.com/hook"}
        ]),
        None,
    )
    .await;

    let new_cursor = schedule_new_deliveries(repo.as_ref(), &test_config(), 0)
        .await
        .expect("schedule_new_deliveries");

    assert!(new_cursor > 0, "cursor should advance");

    let rows = fetch_deliveries(&pool, event_id).await;
    assert_eq!(rows.len(), 2, "expected 2 delivery rows");

    let names: Vec<&str> = rows.iter().map(|r| r.callback_name.as_str()).collect();
    assert!(names.contains(&"log_cb"));
    assert!(names.contains(&"notify"));
    for row in &rows {
        assert_eq!(row.completion_mode, "managed");
        assert!(!row.dead_letter, "delivery should not be dead-lettered");
    }
}

/// ensure_deliveries is idempotent: running schedule twice creates no duplicate rows.
#[tokio::test]
async fn schedule_is_idempotent_on_second_call() {
    let (pool, _container) = setup_db().await;
    let repo = Arc::new(PgRepo::new(pool.clone(), test_config()));

    let event_id = insert_event(
        &pool,
        json!([{"name": "notify", "url": "https://example.com/hook"}]),
        None,
    )
    .await;

    schedule_new_deliveries(repo.as_ref(), &test_config(), 0)
        .await
        .expect("first schedule");
    schedule_new_deliveries(repo.as_ref(), &test_config(), 0)
        .await
        .expect("second schedule (should be no-op)");

    let count = count_deliveries(&pool, event_id).await;
    assert_eq!(count, 1, "idempotent: only 1 delivery row after 2 calls");
}

/// Cursor recovery: `recover_cursor` returns 0 initially, then the max scheduled event id.
#[tokio::test]
async fn recover_cursor_returns_max_scheduled_event_id() {
    let (pool, _container) = setup_db().await;
    let repo = Arc::new(PgRepo::new(pool.clone(), test_config()));

    let cursor = repo.recover_cursor().await.expect("recover_cursor");
    assert_eq!(cursor, 0, "cursor must be 0 before any events");

    insert_event(
        &pool,
        json!([{"name": "abc", "url": "https://example.com/"}]),
        None,
    )
    .await;
    schedule_new_deliveries(repo.as_ref(), &test_config(), 0)
        .await
        .expect("schedule");

    let cursor_after = repo.recover_cursor().await.expect("recover_cursor after");
    assert!(cursor_after > 0, "cursor should be > 0 after scheduling");
}

/// Payload-size guard: oversized payload → all callbacks dead-lettered
/// with `source_payload_too_large:` prefix.
#[tokio::test]
async fn oversized_payload_dead_letters_all_callbacks_with_correct_prefix() {
    let (pool, _container) = setup_db().await;

    let config = DispatchConfig {
        allow_unsigned_callbacks: true,
        allow_private_ip_targets: true,
        payload_size_limit_bytes: 50,
        ..Default::default()
    };
    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));

    let event_id = insert_event(
        &pool,
        json!([
            {"name": "notify", "url": "https://example.com/hook"},
            {"name": "log_cb", "url": "https://log.example.com/hook"}
        ]),
        Some(200), // 200 bytes >> 50-byte limit
    )
    .await;

    schedule_new_deliveries(repo.as_ref(), &config, 0)
        .await
        .expect("schedule");

    let rows = fetch_deliveries(&pool, event_id).await;
    assert_eq!(rows.len(), 2, "expected 2 dead-lettered rows");
    for row in &rows {
        assert!(row.dead_letter, "delivery must be dead-lettered");
        let err = row.last_error.as_deref().unwrap_or("");
        assert!(
            err.starts_with("source_payload_too_large:"),
            "last_error must start with 'source_payload_too_large:'; got: {err}"
        );
    }
    let names: Vec<&str> = rows.iter().map(|r| r.callback_name.as_str()).collect();
    assert!(names.contains(&"notify"));
    assert!(names.contains(&"log_cb"));
}

/// Invalid callback dead-letter: missing `signing_key_id` with default config →
/// immediately dead-lettered with `invalid_callback:` prefix.
#[tokio::test]
async fn invalid_callback_is_dead_lettered_at_schedule_time() {
    let (pool, _container) = setup_db().await;
    // Default config: allow_unsigned_callbacks = false.
    let config = DispatchConfig::default();
    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));

    let event_id = insert_event(
        &pool,
        json!([{"name": "bad", "url": "https://example.com/hook"}]),
        None,
    )
    .await;

    schedule_new_deliveries(repo.as_ref(), &config, 0)
        .await
        .expect("schedule");

    let rows = fetch_deliveries(&pool, event_id).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].dead_letter, "should be dead-lettered");
    let err = rows[0].last_error.as_deref().unwrap_or("");
    assert!(
        err.starts_with("invalid_callback:"),
        "last_error must start with 'invalid_callback:'; got: {err}"
    );
}

/// Poison-pill handling: an event with a non-object array element is skipped
/// for that element (treated as an invalid callback and dead-lettered), while
/// subsequent valid events in the same batch are still processed normally.
///
/// Note: the DB CHECK constraint requires `callbacks` to be a non-empty *array*,
/// so a non-array value is rejected at INSERT time. The real poison-pill case
/// is an array with un-parseable or non-object elements, which the scheduler
/// handles by dead-lettering that callback.
#[tokio::test]
async fn malformed_callbacks_jsonb_is_skipped_without_crash() {
    let (pool, _container) = setup_db().await;
    let repo = Arc::new(PgRepo::new(pool.clone(), test_config()));

    // Poison-pill: the callbacks array contains a string element (not an object).
    // This passes the DB CHECK (it's a non-empty array) but fails structural parsing.
    let poison_id = insert_event(&pool, json!(["not_an_object"]), None).await;

    // Valid event after the poison pill.
    let valid_id = insert_event(
        &pool,
        json!([{"name": "abc", "url": "https://example.com/hook"}]),
        None,
    )
    .await;

    // Must not panic, must return Ok.
    let new_cursor = schedule_new_deliveries(repo.as_ref(), &test_config(), 0)
        .await
        .expect("schedule_new_deliveries must not fail on poison pill");

    assert!(new_cursor > 0, "cursor should advance past both events");

    // Poison pill element → dead-lettered delivery row (not skipped at the event level,
    // but treated as an invalid callback by `parse_callbacks`).
    let poison_rows = fetch_deliveries(&pool, poison_id).await;
    assert_eq!(
        poison_rows.len(),
        1,
        "invalid element gets a dead-lettered row"
    );
    assert!(
        poison_rows[0].dead_letter,
        "element-level parse failure must produce a dead-lettered row"
    );

    // Valid event → 1 normal delivery row.
    let valid_count = count_deliveries(&pool, valid_id).await;
    assert_eq!(valid_count, 1, "valid event should have one delivery row");
}

/// LISTEN/NOTIFY: inserting an event fires `pg_notify('outbox_events_new', event_id)`.
#[tokio::test]
async fn pg_notify_fires_on_event_insert() {
    let (pool, _container) = setup_db().await;

    let mut listener = PgListener::connect_with(&pool)
        .await
        .expect("create PgListener");

    listener
        .listen("outbox_events_new")
        .await
        .expect("LISTEN outbox_events_new");

    // Insert an event; the trigger should NOTIFY.
    let event_id = insert_event(
        &pool,
        json!([{"name": "abc", "url": "https://example.com/hook"}]),
        None,
    )
    .await;

    // Expect a notification within 2 seconds.
    let notification = tokio::time::timeout(Duration::from_secs(2), listener.recv())
        .await
        .expect("timeout waiting for NOTIFY")
        .expect("recv notification");

    assert_eq!(notification.channel(), "outbox_events_new");
    assert_eq!(
        notification.payload(),
        event_id.to_string(),
        "notification payload should be the event_id"
    );
}

/// Mixed batch: valid, oversized, and invalid-element events all processed in one pass.
#[tokio::test]
async fn batch_of_mixed_events_processed_correctly() {
    let (pool, _container) = setup_db().await;

    let config = DispatchConfig {
        allow_unsigned_callbacks: true,
        allow_private_ip_targets: true,
        payload_size_limit_bytes: 50,
        ..Default::default()
    };
    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));

    // 1. Valid event.
    let valid_id = insert_event(
        &pool,
        json!([{"name": "notify", "url": "https://example.com/hook"}]),
        None,
    )
    .await;

    // 2. Oversized payload event.
    let oversized_id = insert_event(
        &pool,
        json!([{"name": "big", "url": "https://example.com/hook"}]),
        Some(200),
    )
    .await;

    // 3. Event with a non-object element in the callbacks array (passes DB CHECK,
    //    fails structural parsing — dead-lettered at schedule time).
    let invalid_elem_id = insert_event(&pool, json!(["not_an_object_element"]), None).await;

    schedule_new_deliveries(repo.as_ref(), &config, 0)
        .await
        .expect("schedule");

    // Valid → 1 normal (non-dead-lettered) delivery row.
    let valid_rows = fetch_deliveries(&pool, valid_id).await;
    assert_eq!(valid_rows.len(), 1);
    assert!(!valid_rows[0].dead_letter);

    // Oversized → 1 dead-lettered row with source_payload_too_large prefix.
    let oversized_rows = fetch_deliveries(&pool, oversized_id).await;
    assert_eq!(oversized_rows.len(), 1);
    assert!(oversized_rows[0].dead_letter);
    assert!(
        oversized_rows[0]
            .last_error
            .as_deref()
            .unwrap_or("")
            .starts_with("source_payload_too_large:")
    );

    // Invalid element → dead-lettered row with invalid_callback prefix.
    let invalid_rows = fetch_deliveries(&pool, invalid_elem_id).await;
    assert_eq!(invalid_rows.len(), 1);
    assert!(invalid_rows[0].dead_letter);
    assert!(
        invalid_rows[0]
            .last_error
            .as_deref()
            .unwrap_or("")
            .starts_with("invalid_callback:"),
        "got: {}",
        invalid_rows[0].last_error.as_deref().unwrap_or("")
    );
}

/// Multiple events inserted sequentially; cursor advances monotonically so that
/// a second call with the updated cursor skips already-processed events.
#[tokio::test]
async fn cursor_prevents_reprocessing_already_scheduled_events() {
    let (pool, _container) = setup_db().await;
    let repo = Arc::new(PgRepo::new(pool.clone(), test_config()));

    // Insert and schedule first event.
    let first_id = insert_event(
        &pool,
        json!([{"name": "abc", "url": "https://example.com/"}]),
        None,
    )
    .await;

    let cursor_after_first = schedule_new_deliveries(repo.as_ref(), &test_config(), 0)
        .await
        .expect("schedule first batch");

    // Insert second event.
    let second_id = insert_event(
        &pool,
        json!([{"name": "def", "url": "https://example.com/"}]),
        None,
    )
    .await;

    // Schedule with the updated cursor — only the second event should be processed.
    let cursor_after_second =
        schedule_new_deliveries(repo.as_ref(), &test_config(), cursor_after_first)
            .await
            .expect("schedule second batch");

    assert!(
        cursor_after_second > cursor_after_first,
        "cursor must advance for the second event"
    );

    // Both events have exactly 1 delivery row (no duplicates from double-scheduling).
    assert_eq!(count_deliveries(&pool, first_id).await, 1);
    assert_eq!(count_deliveries(&pool, second_id).await, 1);
}

// ── Commit-order gap: lookback sweep ───────────────────────────────────────────

/// First half of the commit-order gap: transaction A inserts an event (lower id) and stays
/// open, then transaction B inserts an event (higher id) and commits.
/// Returns A's still-open transaction plus both event ids.
async fn open_a_then_commit_b(
    pool: &PgPool,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, Uuid, Uuid) {
    let mut tx_a = pool.begin().await.expect("begin A");
    let a = insert_event(&mut *tx_a, one_callback(), None).await;

    let mut tx_b = pool.begin().await.expect("begin B");
    let b = insert_event(&mut *tx_b, one_callback(), None).await;
    tx_b.commit().await.expect("commit B");

    (tx_a, a, b)
}

/// Regression for the commit-order gap: an event whose transaction commits after a
/// higher-id event is never scheduled by the cursor fast path; the lookback sweep is what
/// schedules it.
#[tokio::test]
async fn lookback_sweep_schedules_event_committed_behind_the_cursor() {
    let (pool, _container) = setup_db().await;
    let config = test_config();
    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));

    // 1 + 2. A inserts (lower id) and stays open; B inserts (higher id) and commits.
    let (tx_a, a, b) = open_a_then_commit_b(&pool).await;
    assert!(
        !event_exists(&pool, a).await,
        "A is not visible to other sessions until it commits"
    );
    let id_b = event_row_id(&pool, b).await;

    // 3. Fast path from cursor 0: only B is visible, so only B is scheduled.
    let cursor = schedule_new_deliveries(repo.as_ref(), &config, 0)
        .await
        .expect("first fast-path pass");
    assert_eq!(cursor, id_b, "cursor must stop at B's id");
    assert_eq!(count_deliveries(&pool, b).await, 1);
    assert_eq!(count_deliveries(&pool, a).await, 0);

    // 4. A commits. Its id is below the cursor.
    tx_a.commit().await.expect("commit A");
    assert!(event_row_id(&pool, a).await < cursor);

    // 5. The fast path never revisits ids at or below the cursor: A is still unscheduled.
    //    This is the bug the sweep exists to close.
    let cursor_again = schedule_new_deliveries(repo.as_ref(), &config, cursor)
        .await
        .expect("second fast-path pass");
    assert_eq!(cursor_again, cursor);
    assert_eq!(
        count_deliveries(&pool, a).await,
        0,
        "the cursor fast path alone must still skip A"
    );

    // 6. The lookback sweep schedules A.
    let scheduled = schedule_missed_events(repo.as_ref(), &config, cursor)
        .await
        .expect("sweep");
    assert_eq!(scheduled, 1);
    assert_eq!(count_deliveries(&pool, a).await, 1);

    // 7. A second sweep is a no-op: A now has delivery rows, B was never missed.
    let scheduled_again = schedule_missed_events(repo.as_ref(), &config, cursor)
        .await
        .expect("second sweep");
    assert_eq!(scheduled_again, 0);
    assert_eq!(count_deliveries(&pool, a).await, 1);
    assert_eq!(count_deliveries(&pool, b).await, 1);
}

/// Events created before the lookback window are not picked: they are left for the manual
/// `rescan --since`. Widening the window picks them up, proving `created_at` is the filter.
#[tokio::test]
async fn lookback_sweep_skips_events_older_than_the_lookback_window() {
    let (pool, _container) = setup_db().await;
    let repo = Arc::new(PgRepo::new(pool.clone(), test_config()));

    let old = insert_event(&pool, one_callback(), None).await;
    let recent = insert_event(&pool, one_callback(), None).await;
    backdate_event(&pool, old, 2.0 * 3600.0).await;
    let cursor = event_row_id(&pool, recent).await;

    let narrow = DispatchConfig {
        schedule_lookback: Duration::from_secs(600),
        ..test_config()
    };
    let scheduled = schedule_missed_events(repo.as_ref(), &narrow, cursor)
        .await
        .expect("sweep");
    assert_eq!(scheduled, 1, "only the in-window event is rescued");
    assert_eq!(count_deliveries(&pool, recent).await, 1);
    assert_eq!(count_deliveries(&pool, old).await, 0);

    let wide = DispatchConfig {
        schedule_lookback: Duration::from_secs(3 * 3600),
        ..test_config()
    };
    let scheduled = schedule_missed_events(repo.as_ref(), &wide, cursor)
        .await
        .expect("wide sweep");
    assert_eq!(scheduled, 1);
    assert_eq!(count_deliveries(&pool, old).await, 1);
}

/// `fetch_unscheduled_events` SQL contract, exercised at the repo level. The sweep-level
/// tests cannot observe the keyset bound or the ordering: every event the sweep returns gets
/// a delivery row and drops out via `NOT EXISTS` anyway.
#[tokio::test]
async fn fetch_unscheduled_events_honours_keyset_bounds_order_and_limit() {
    let (pool, _container) = setup_db().await;
    let repo = PgRepo::new(pool.clone(), test_config());
    let lookback = Duration::from_secs(600);

    let mut event_ids = Vec::new();
    let mut ids = Vec::new();
    for _ in 0..6 {
        let e = insert_event(&pool, one_callback(), None).await;
        ids.push(event_row_id(&pool, e).await);
        event_ids.push(e);
    }
    // Rewriting the lowest-id row with a *later* `created_at` puts it last both in heap
    // order (the updated tuple is appended) and in `created_at` index order, so a query
    // without `ORDER BY e.id` returns it last under either plan. A future `created_at`
    // still satisfies the lookback filter.
    backdate_event(&pool, event_ids[0], -60.0).await;
    // An already-scheduled event is never returned.
    insert_processed_delivery(&pool, event_ids[2]).await;
    // ids[5] is beyond the cursor.
    let max_id = ids[4];

    let all = repo
        .fetch_unscheduled_events(0, max_id, lookback, 100)
        .await
        .expect("fetch all");
    assert_eq!(
        all.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![ids[0], ids[1], ids[3], ids[4]],
        "id-ordered, max_id inclusive, delivered and beyond-cursor events excluded"
    );
    assert!(all.iter().all(|e| e.payload_size_bytes > 0));

    let page_1 = repo
        .fetch_unscheduled_events(0, max_id, lookback, 2)
        .await
        .expect("page 1");
    assert_eq!(
        page_1.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![ids[0], ids[1]]
    );

    let page_2 = repo
        .fetch_unscheduled_events(ids[1], max_id, lookback, 2)
        .await
        .expect("page 2");
    assert_eq!(
        page_2.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![ids[3], ids[4]]
    );

    let page_3 = repo
        .fetch_unscheduled_events(ids[4], max_id, lookback, 2)
        .await
        .expect("page 3");
    assert!(page_3.is_empty(), "after_id == max_id yields nothing");
}

/// Events past the cursor belong to the fast path: the sweep leaves them alone.
#[tokio::test]
async fn lookback_sweep_ignores_events_beyond_the_cursor() {
    let (pool, _container) = setup_db().await;
    let config = test_config();
    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));

    let first = insert_event(&pool, one_callback(), None).await;
    let second = insert_event(&pool, one_callback(), None).await;
    let cursor = event_row_id(&pool, first).await;

    let scheduled = schedule_missed_events(repo.as_ref(), &config, cursor)
        .await
        .expect("sweep");
    assert_eq!(scheduled, 1);
    assert_eq!(count_deliveries(&pool, first).await, 1);
    assert_eq!(count_deliveries(&pool, second).await, 0);

    let new_cursor = schedule_new_deliveries(repo.as_ref(), &config, cursor)
        .await
        .expect("fast path");
    assert_eq!(new_cursor, event_row_id(&pool, second).await);
    assert_eq!(count_deliveries(&pool, second).await, 1);
}

/// The sweep runs the same per-event path as the fast path across several keyset pages:
/// valid, oversized and invalid events all end up with the rows the fast path would write.
#[tokio::test]
async fn lookback_sweep_schedules_mixed_events_across_batches() {
    let (pool, _container) = setup_db().await;
    let config = DispatchConfig {
        schedule_batch_size: 2,
        payload_size_limit_bytes: 50,
        ..test_config()
    };
    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));

    let valid_1 = insert_event(&pool, one_callback(), None).await;
    let oversized = insert_event(&pool, one_callback(), Some(200)).await;
    let invalid_element = insert_event(&pool, json!(["not_an_object_element"]), None).await;
    let valid_2 = insert_event(&pool, one_callback(), None).await;
    let valid_3 = insert_event(&pool, one_callback(), None).await;
    let cursor = event_row_id(&pool, valid_3).await;

    // 5 events with a batch size of 2: pages of 2 + 2 + 1.
    let scheduled = schedule_missed_events(repo.as_ref(), &config, cursor)
        .await
        .expect("sweep");
    assert_eq!(scheduled, 5);

    for valid in [valid_1, valid_2, valid_3] {
        let rows = fetch_deliveries(&pool, valid).await;
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].dead_letter);
    }

    let rows = fetch_deliveries(&pool, oversized).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].dead_letter);
    assert!(
        rows[0]
            .last_error
            .as_deref()
            .unwrap_or("")
            .starts_with("source_payload_too_large:")
    );

    let rows = fetch_deliveries(&pool, invalid_element).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].dead_letter);
    assert!(
        rows[0]
            .last_error
            .as_deref()
            .unwrap_or("")
            .starts_with("invalid_callback:")
    );

    // Nothing is left to rescue.
    let again = schedule_missed_events(repo.as_ref(), &config, cursor)
        .await
        .expect("second sweep");
    assert_eq!(again, 0);
}

/// `recover_cursor` must keep returning the high-water id after a sweep has scheduled an
/// older event: the newest delivery row then belongs to that older event.
#[tokio::test]
async fn recover_cursor_after_lookback_sweep_still_returns_the_high_water_id() {
    let (pool, _container) = setup_db().await;
    let config = test_config();
    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));

    let (tx_a, a, b) = open_a_then_commit_b(&pool).await;
    let cursor = schedule_new_deliveries(repo.as_ref(), &config, 0)
        .await
        .expect("fast path");
    tx_a.commit().await.expect("commit A");
    let scheduled = schedule_missed_events(repo.as_ref(), &config, cursor)
        .await
        .expect("sweep");
    assert_eq!(scheduled, 1);

    let (id_a, id_b) = (event_row_id(&pool, a).await, event_row_id(&pool, b).await);
    assert!(id_a < id_b);

    // The newest delivery row is A's, so a "latest delivery row" lookup would have returned
    // A's lower id and dragged the cursor backwards on restart.
    let from_latest_row: i64 = sqlx::query(
        "SELECT e.id FROM outbox_events e \
         WHERE e.event_id = (SELECT d.event_id FROM outbox_deliveries d ORDER BY d.id DESC LIMIT 1)",
    )
    .fetch_one(&pool)
    .await
    .expect("latest-row lookup")
    .get(0);
    assert_eq!(from_latest_row, id_a);

    assert_eq!(repo.recover_cursor().await.expect("recover_cursor"), id_b);
}

/// Retention must never delete an event that has no delivery rows: it was never scheduled,
/// and "no in-flight deliveries" is vacuously true for it.
#[tokio::test]
async fn retention_does_not_delete_events_without_deliveries() {
    let (pool, _container) = setup_db().await;
    let repo = Arc::new(PgRepo::new(pool.clone(), test_config()));
    let now = chrono::Utc::now();
    let dead_letter_cutoff = now - chrono::Duration::days(30);
    let processed_cutoff = now - chrono::Duration::days(7);

    // An old event that was never scheduled.
    let unscheduled = insert_event(&pool, one_callback(), None).await;
    backdate_event(&pool, unscheduled, 100.0 * DAY_SECS).await;

    let deleted = repo
        .delete_terminal_events(dead_letter_cutoff, processed_cutoff, 100)
        .await
        .expect("delete_terminal_events");
    assert_eq!((deleted.processed, deleted.dead_letter), (0, 0));
    assert!(event_exists(&pool, unscheduled).await);
    assert_eq!(
        repo.oldest_terminal_event_age_seconds(dead_letter_cutoff, processed_cutoff)
            .await
            .expect("oldest_terminal_event_age_seconds"),
        None,
        "a never-scheduled event is not retention-eligible"
    );

    // Control: an equally old event whose delivery finished is still deleted.
    let finished = insert_event(&pool, one_callback(), None).await;
    insert_processed_delivery(&pool, finished).await;
    backdate_event(&pool, finished, 100.0 * DAY_SECS).await;

    let age = repo
        .oldest_terminal_event_age_seconds(dead_letter_cutoff, processed_cutoff)
        .await
        .expect("oldest_terminal_event_age_seconds")
        .expect("the finished event is eligible");
    assert!(age > 99.0 * DAY_SECS, "age was {age}");

    let deleted = repo
        .delete_terminal_events(dead_letter_cutoff, processed_cutoff, 100)
        .await
        .expect("delete_terminal_events");
    assert_eq!((deleted.processed, deleted.dead_letter), (1, 0));
    assert!(!event_exists(&pool, finished).await);
    assert!(event_exists(&pool, unscheduled).await);
}

/// Migration 0002 is a `-- no-transaction` migration (`CREATE INDEX CONCURRENTLY` cannot run
/// inside one); the harness must apply it, leave a valid index, and treat a re-run as a no-op.
#[tokio::test]
async fn migration_creates_valid_created_at_index_and_rerun_is_a_noop() {
    let (pool, _container) = setup_db().await;

    let is_valid: bool = sqlx::query(
        "SELECT i.indisvalid FROM pg_index i \
         JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE c.relname = 'idx_outbox_events_created_at'",
    )
    .fetch_one(&pool)
    .await
    .expect("index must exist")
    .get(0);
    assert!(is_valid, "the concurrent build must leave a valid index");

    let migrator = sqlx::migrate!("../../migrations");
    migrator.run(&pool).await.expect("re-running migrations");

    let applied: i64 = sqlx::query("SELECT COUNT(*) FROM _sqlx_migrations WHERE success")
        .fetch_one(&pool)
        .await
        .expect("count applied migrations")
        .get(0);
    assert_eq!(
        usize::try_from(applied).expect("non-negative count"),
        migrator.iter().count(),
        "a re-run must not record any additional migration"
    );
}

// ── Commit-order gap: scheduler loop wiring ────────────────────────────────────

/// Callback stub that records every event it is asked to deliver and always succeeds.
#[derive(Default)]
struct RecordingCallback {
    delivered: Mutex<Vec<Uuid>>,
}

impl RecordingCallback {
    fn delivered(&self) -> Vec<Uuid> {
        self.delivered.lock().expect("delivered lock").clone()
    }
}

#[async_trait]
impl Callback for RecordingCallback {
    async fn deliver(
        &self,
        _target: &CallbackTarget,
        event: &EventForDelivery,
    ) -> Result<(), CallbackError> {
        self.delivered
            .lock()
            .expect("delivered lock")
            .push(event.event_id);
        Ok(())
    }
}

/// A scheduler loop running in the background, stopped explicitly by the test.
struct RunningScheduler {
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<outbox_dispatcher_core::Result<()>>,
}

impl RunningScheduler {
    async fn start(pool: &PgPool, config: DispatchConfig, callback: Arc<dyn Callback>) -> Self {
        let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));
        let listener = PgListener::connect_with(pool)
            .await
            .expect("create PgListener");
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run_scheduler_with_cycle_tracker(
            repo,
            callback,
            config,
            listener,
            Arc::new(AtomicBool::new(false)),
            shutdown.clone(),
            None,
        ));
        Self { shutdown, handle }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.handle
            .await
            .expect("scheduler task must not panic")
            .expect("scheduler must exit cleanly");
    }
}

/// Polls until the event's delivery has been dispatched (`processed_at` set).
async fn wait_for_processed(pool: &PgPool, event_id: Uuid) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let processed: i64 = sqlx::query(
            "SELECT COUNT(*) FROM outbox_deliveries \
             WHERE event_id = $1 AND processed_at IS NOT NULL",
        )
        .bind(event_id)
        .fetch_one(pool)
        .await
        .expect("count processed deliveries")
        .get(0);
        if processed > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for event {event_id} to be dispatched"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn loop_test_config(lookback_interval: Duration) -> DispatchConfig {
    DispatchConfig {
        poll_interval: Duration::from_millis(200),
        dispatch_concurrency: 2,
        schedule_lookback_interval: lookback_interval,
        ..test_config()
    }
}

/// A transaction that was in flight across a restart commits behind the recovered cursor:
/// the startup sweep (and only it: the periodic one is an hour away) must schedule and
/// deliver it.
#[tokio::test(flavor = "multi_thread")]
async fn scheduler_startup_sweep_schedules_event_committed_across_a_restart() {
    let (pool, _container) = setup_db().await;
    let config = loop_test_config(Duration::from_secs(3600));
    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));

    // Previous run: A still open when B committed and the cursor passed A's id.
    let (tx_a, a, b) = open_a_then_commit_b(&pool).await;
    schedule_new_deliveries(repo.as_ref(), &config, 0)
        .await
        .expect("previous run's fast path");
    // The dispatcher restarts; A commits in the meantime.
    tx_a.commit().await.expect("commit A");
    assert_eq!(count_deliveries(&pool, a).await, 0);

    // Pin the precondition: the restarted loop resumes from B's id, so A sits behind the
    // cursor and the fast path cannot reach it. Only the startup sweep can schedule it.
    let recovered = repo.recover_cursor().await.expect("recover_cursor");
    assert_eq!(recovered, event_row_id(&pool, b).await);
    assert!(event_row_id(&pool, a).await < recovered);

    let callback = Arc::new(RecordingCallback::default());
    let scheduler = RunningScheduler::start(&pool, config, callback.clone()).await;
    wait_for_processed(&pool, a).await;
    wait_for_processed(&pool, b).await;
    scheduler.stop().await;

    let delivered = callback.delivered();
    assert!(delivered.contains(&a), "A must be delivered");
    assert!(delivered.contains(&b), "B must be delivered");
}

/// While the loop is running, an event that commits behind the cursor is picked up by the
/// periodic sweep and delivered.
#[tokio::test(flavor = "multi_thread")]
async fn scheduler_periodic_sweep_schedules_event_committed_behind_the_cursor() {
    let (pool, _container) = setup_db().await;
    let config = loop_test_config(Duration::from_secs(1));

    let callback = Arc::new(RecordingCallback::default());
    let scheduler = RunningScheduler::start(&pool, config, callback.clone()).await;

    // A inserts (lower id) and stays open; B inserts (higher id) and commits: the running
    // loop schedules and delivers B, advancing its cursor past A's id.
    let (tx_a, a, b) = open_a_then_commit_b(&pool).await;
    wait_for_processed(&pool, b).await;
    assert_eq!(count_deliveries(&pool, a).await, 0);

    // A commits behind the cursor; only the periodic sweep can schedule it now.
    tx_a.commit().await.expect("commit A");
    wait_for_processed(&pool, a).await;
    scheduler.stop().await;

    assert!(callback.delivered().contains(&a), "A must be delivered");
}
