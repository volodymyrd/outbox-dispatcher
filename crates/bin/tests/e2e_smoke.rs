//! End-to-end smoke tests for the full scheduler + dispatch loop.
//!
//! Spins up a real Postgres container (testcontainers) and a local HTTP
//! receiver (wiremock). Tests the two wake paths:
//!
//!   1. **Poll-timer path** — event inserted before the scheduler starts.
//!      This is the path exercised by the drain-loop fix; without the
//!      `timeout(Duration::ZERO, …)` wrapper the scheduler would stall here.
//!
//!   2. **NOTIFY path** — event inserted after the LISTEN connection is
//!      established; the Postgres trigger wakes the scheduler within milliseconds.
//!
//! Docker must be running for these tests to pass.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use outbox_dispatcher_core::{
    Callback, DispatchConfig, HttpClientConfig, KeyRing, LastCycleAt, ListenerStatus, PgRepo,
    run_scheduler_with_cycle_tracker,
};
use outbox_dispatcher_http_callback::HttpCallback;
use serde_json::json;
use sqlx::PgPool;
use sqlx::Row;
use sqlx::postgres::{PgListener, PgPoolOptions};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ── Helpers ───────────────────────────────────────────────────────────────────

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

    sqlx::migrate!("../../migrations")
        .run(&pool)
        .await
        .expect("run migrations");

    (pool, container)
}

fn smoke_config() -> DispatchConfig {
    DispatchConfig {
        poll_interval: Duration::from_millis(500),
        dispatch_concurrency: 4,
        allow_insecure_urls: true,
        allow_unsigned_callbacks: true,
        allow_private_ip_targets: true,
        ..Default::default()
    }
}

fn make_http_callback() -> Arc<dyn Callback> {
    let keyring = Arc::new(KeyRing::load(&HashMap::new()).unwrap());
    Arc::new(HttpCallback::new(&HttpClientConfig::default(), keyring).unwrap())
}

async fn insert_smoke_event(pool: &PgPool, webhook_url: &str, callback_name: &str) -> Uuid {
    let event_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO outbox_events \
         (event_id, kind, aggregate_type, aggregate_id, payload, metadata, callbacks) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(event_id)
    .bind("smoke.test@v1")
    .bind("smoke")
    .bind(Uuid::new_v4())
    .bind(json!({"smoke": true}))
    .bind(json!({}))
    .bind(json!([{
        "name": callback_name,
        "url": webhook_url,
        "mode": "managed"
    }]))
    .execute(pool)
    .await
    .expect("insert smoke event");
    event_id
}

/// Polls `outbox_deliveries` until `processed_at IS NOT NULL` for the given event.
async fn wait_for_managed_dispatch(pool: &PgPool, event_id: Uuid) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let row = sqlx::query(
            "SELECT processed_at \
             FROM outbox_deliveries \
             WHERE event_id = $1 AND completion_mode = 'managed' AND NOT dead_letter",
        )
        .bind(event_id)
        .fetch_optional(pool)
        .await
        .expect("query outbox_deliveries");

        if let Some(row) = row {
            let processed_at: Option<chrono::DateTime<chrono::Utc>> = row.get("processed_at");
            if processed_at.is_some() {
                return;
            }
        }

        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for managed dispatch of event {event_id}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Poll-timer path: event inserted before the scheduler starts.
///
/// This is the regression test for the drain-loop stall bug. Without the
/// `timeout(Duration::ZERO, listener.try_recv())` fix, the poll-timer arm
/// would block indefinitely in the drain loop and `schedule_new_deliveries`
/// would never be called, leaving `outbox_deliveries` empty.
#[tokio::test(flavor = "multi_thread")]
async fn poll_timer_path_managed_delivery() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock_server)
        .await;

    let webhook_url = format!("{}/webhook", mock_server.uri());
    let (pool, _container) = setup_db().await;
    let config = smoke_config();

    // Insert the event BEFORE starting the scheduler — forces the poll-timer path.
    let event_id = insert_smoke_event(&pool, &webhook_url, "smoke_managed").await;

    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));
    let listener = PgListener::connect_with(&pool)
        .await
        .expect("create PgListener");
    let listener_status: ListenerStatus = Arc::new(AtomicBool::new(false));
    let last_cycle_at: LastCycleAt = Arc::new(AtomicI64::new(0));
    let shutdown = CancellationToken::new();

    let shutdown_clone = shutdown.clone();
    let scheduler = tokio::spawn(run_scheduler_with_cycle_tracker(
        repo,
        make_http_callback(),
        config,
        listener,
        listener_status,
        shutdown_clone,
        Some(last_cycle_at),
    ));

    wait_for_managed_dispatch(&pool, event_id).await;

    shutdown.cancel();
    let _ = scheduler.await;

    mock_server.verify().await;
}

/// NOTIFY path: event inserted after the LISTEN connection is established.
///
/// The Postgres trigger fires `pg_notify('outbox_events_new', …)` on INSERT,
/// waking the scheduler with sub-second latency without waiting for the poll timer.
#[tokio::test(flavor = "multi_thread")]
async fn notify_path_managed_delivery() {
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/webhook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock_server)
        .await;

    let webhook_url = format!("{}/webhook", mock_server.uri());
    let (pool, _container) = setup_db().await;
    let config = smoke_config();

    let repo = Arc::new(PgRepo::new(pool.clone(), config.clone()));
    let listener = PgListener::connect_with(&pool)
        .await
        .expect("create PgListener");
    let listener_status: ListenerStatus = Arc::new(AtomicBool::new(false));
    let ls_check = listener_status.clone();
    let last_cycle_at: LastCycleAt = Arc::new(AtomicI64::new(0));
    let shutdown = CancellationToken::new();

    let shutdown_clone = shutdown.clone();
    let scheduler = tokio::spawn(run_scheduler_with_cycle_tracker(
        repo,
        make_http_callback(),
        config,
        listener,
        listener_status,
        shutdown_clone,
        Some(last_cycle_at),
    ));

    // Wait until the scheduler has established the LISTEN connection, then insert.
    // This guarantees the INSERT NOTIFY wakes the scheduler rather than the poll timer.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !ls_check.load(Ordering::Acquire) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for LISTEN connection"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let event_id = insert_smoke_event(&pool, &webhook_url, "smoke_notify").await;

    wait_for_managed_dispatch(&pool, event_id).await;

    shutdown.cancel();
    let _ = scheduler.await;

    mock_server.verify().await;
}
