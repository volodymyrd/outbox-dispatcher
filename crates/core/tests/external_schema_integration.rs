//! Integration tests for `database.schema_mode = "external"`: the startup verification of the
//! outbox schema (`find_missing_objects`).
//!
//! In external mode the application owns the schema, so these databases are built the way an
//! application builds them: the SQL that `outbox-dispatcher migrations dump` prints is run directly,
//! and nothing is recorded in `_sqlx_migrations`.
//!
//! Each test gets a fresh Postgres instance via `testcontainers`.
//! Docker must be running locally for these tests to pass.

use std::collections::BTreeSet;
use std::time::Duration;

use outbox_dispatcher_core::Error;
use outbox_dispatcher_core::schema_check::{REQUIRED_SCHEMA, find_missing_objects};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;

// ── Test helpers ───────────────────────────────────────────────────────────────

async fn pool_with(options: PgConnectOptions) -> PgPool {
    PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(30))
        .connect_with(options)
        .await
        .expect("connect to test Postgres")
}

/// Spin up a fresh, empty Postgres container; no migrations are run.
async fn empty_db() -> (
    PgPool,
    PgConnectOptions,
    testcontainers::ContainerAsync<Postgres>,
) {
    let container = Postgres::default()
        .with_tag("16-alpine")
        .start()
        .await
        .expect("failed to start Postgres container");

    let host = container.get_host().await.expect("get_host");
    let port = container.get_host_port_ipv4(5432).await.expect("get_port");
    let options: PgConnectOptions = format!("postgres://postgres:postgres@{host}:{port}/postgres")
        .parse()
        .expect("parse connection URL");

    (pool_with(options.clone()).await, options, container)
}

/// Run the SQL of every embedded migration, in order, exactly as printed by `migrations dump`.
///
/// Goes through `raw_sql`, not `Migrator::run`: an application copies the SQL into its own tool and
/// the dispatcher's `_sqlx_migrations` bookkeeping never happens. Migration 0002 is a single
/// `CREATE INDEX CONCURRENTLY` statement, which Postgres runs outside a transaction block.
async fn apply_dumped_migrations(pool: &PgPool) {
    for migration in sqlx::migrate!("../../migrations").migrations.iter() {
        sqlx::raw_sql(&migration.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("applying migration {}: {e}", migration.version));
    }
}

async fn db_with_dumped_schema() -> (
    PgPool,
    PgConnectOptions,
    testcontainers::ContainerAsync<Postgres>,
) {
    let (pool, options, container) = empty_db().await;
    apply_dumped_migrations(&pool).await;
    (pool, options, container)
}

/// Execute one or more statements, panicking with the statement on failure.
async fn run(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sql)
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("`{sql}` failed: {e}"));
}

/// Run a `CREATE INDEX CONCURRENTLY` that must fail, and assert it leaves `name` behind as INVALID.
async fn leave_invalid_index(pool: &PgPool, create_concurrently: &str, name: &str) {
    let err = sqlx::raw_sql(create_concurrently)
        .execute(pool)
        .await
        .expect_err("the concurrent build is supposed to fail");
    let invalid: bool = sqlx::query_scalar(
        "SELECT NOT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap_or_else(|e| panic!("the failed build ({err}) leaves {name} behind: {e}"));
    assert!(invalid, "{name} should be INVALID after the failed build");
}

async fn problems(pool: &PgPool) -> Vec<String> {
    find_missing_objects(pool)
        .await
        .expect("catalog queries must succeed")
}

async fn names(pool: &PgPool, sql: &str, bind: Option<&str>) -> BTreeSet<String> {
    let mut query = sqlx::query_scalar::<_, String>(sql);
    if let Some(value) = bind {
        query = query.bind(value);
    }
    query
        .fetch_all(pool)
        .await
        .expect("catalog query")
        .into_iter()
        .collect()
}

fn set<'a>(items: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    items.into_iter().map(str::to_string).collect()
}

// ── Pass / fail ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn names_the_lookback_sweep_index_when_it_is_missing() {
    let (pool, _options, _container) = db_with_dumped_schema().await;
    run(&pool, "DROP INDEX idx_outbox_events_created_at").await;

    assert_eq!(
        problems(&pool).await,
        vec!["index idx_outbox_events_created_at on outbox_events"]
    );
}

#[tokio::test]
async fn names_each_required_index_when_it_is_the_only_one_missing() {
    let (pool, _options, _container) = db_with_dumped_schema().await;

    for index in REQUIRED_SCHEMA.indexes {
        let definition: String = sqlx::query_scalar("SELECT pg_get_indexdef(to_regclass($1))")
            .bind(index.name)
            .fetch_one(&pool)
            .await
            .expect("index definition");
        run(&pool, &format!("DROP INDEX {}", index.name)).await;

        assert_eq!(
            problems(&pool).await,
            vec![format!("index {} on {}", index.name, index.table)]
        );

        run(&pool, &definition).await;
    }

    assert_eq!(problems(&pool).await, Vec::<String>::new());
}

#[tokio::test]
async fn an_empty_database_reports_each_table_and_the_function_once() {
    let (pool, _options, _container) = empty_db().await;

    // Indexes, keys and the trigger live on the missing tables and are implied, not listed.
    assert_eq!(
        problems(&pool).await,
        vec![
            "table outbox_events",
            "table outbox_deliveries",
            "function outbox_notify_new_event()",
        ]
    );
}

#[tokio::test]
async fn a_missing_table_is_reported_without_its_dependent_objects() {
    let (pool, _options, _container) = db_with_dumped_schema().await;
    run(&pool, "DROP TABLE outbox_deliveries").await;

    assert_eq!(problems(&pool).await, vec!["table outbox_deliveries"]);
}

#[tokio::test]
async fn lists_every_problem_in_a_single_pass() {
    let (pool, _options, _container) = db_with_dumped_schema().await;

    // A column.
    run(
        &pool,
        "ALTER TABLE outbox_deliveries DROP COLUMN completion_cycles",
    )
    .await;
    // The unique key that `ON CONFLICT (event_id, callback_name)` needs.
    run(
        &pool,
        "ALTER TABLE outbox_deliveries \
         DROP CONSTRAINT outbox_deliveries_event_id_callback_name_key",
    )
    .await;
    // A foreign key that no longer cascades.
    run(
        &pool,
        "ALTER TABLE outbox_deliveries DROP CONSTRAINT outbox_deliveries_event_id_fkey; \
         ALTER TABLE outbox_deliveries ADD CONSTRAINT outbox_deliveries_event_id_fkey \
             FOREIGN KEY (event_id) REFERENCES outbox_events (event_id)",
    )
    .await;
    // A missing index.
    run(&pool, "DROP INDEX idx_outbox_events_created_at").await;
    // An INVALID index: a concurrent build that fails (division by zero on the one row) leaves the
    // half-built index behind.
    run(&pool, "DROP INDEX idx_outbox_events_kind_created").await;
    run(
        &pool,
        "INSERT INTO outbox_events (kind, aggregate_type, aggregate_id, payload, callbacks) \
         VALUES ('k', 't', gen_random_uuid(), '{}', '[{\"name\": \"cb\"}]')",
    )
    .await;
    leave_invalid_index(
        &pool,
        "CREATE INDEX CONCURRENTLY idx_outbox_events_kind_created \
         ON outbox_events ((1 / (id - id)))",
        "idx_outbox_events_kind_created",
    )
    .await;
    // The NOTIFY trigger and its function.
    run(
        &pool,
        "DROP TRIGGER outbox_events_notify ON outbox_events; \
         DROP FUNCTION outbox_notify_new_event()",
    )
    .await;

    assert_eq!(
        problems(&pool).await,
        vec![
            "column outbox_deliveries.completion_cycles",
            "unique key on outbox_deliveries (event_id, callback_name)",
            "foreign key outbox_deliveries (event_id) -> outbox_events (event_id) ON DELETE CASCADE",
            "index idx_outbox_events_kind_created on outbox_events is INVALID: either a CREATE \
             INDEX CONCURRENTLY is still running (check `pg_stat_progress_create_index`; wait for \
             it and restart) or it failed. If it failed, re-running the migration does not repair \
             it once recorded: in a session with `SET statement_timeout = 0; SET lock_timeout = \
             0`, run `DROP INDEX CONCURRENTLY IF EXISTS idx_outbox_events_kind_created;` and \
             then, as a separate statement, its CREATE INDEX statement from `RUST_LOG=off \
             outbox-dispatcher migrations dump` (add CONCURRENTLY on a live table)",
            "index idx_outbox_events_created_at on outbox_events",
            "trigger outbox_events_notify on outbox_events",
            "function outbox_notify_new_event()",
        ]
    );
}

/// The unique-key check is structural, not by constraint name: what `ON CONFLICT` needs is a
/// non-partial, non-deferrable unique index over the same column set, in any order.
#[tokio::test]
async fn unique_keys_are_matched_by_columns_not_by_name_or_order() {
    let (pool, _options, _container) = db_with_dumped_schema().await;
    run(
        &pool,
        "ALTER TABLE outbox_deliveries \
         DROP CONSTRAINT outbox_deliveries_event_id_callback_name_key",
    )
    .await;

    run(
        &pool,
        "CREATE UNIQUE INDEX uq_app_delivery ON outbox_deliveries (callback_name, event_id)",
    )
    .await;
    assert_eq!(problems(&pool).await, Vec::<String>::new());

    // A partial unique index cannot be the arbiter of `ON CONFLICT (event_id, callback_name)`.
    run(
        &pool,
        "DROP INDEX uq_app_delivery; \
         CREATE UNIQUE INDEX uq_app_delivery ON outbox_deliveries (event_id, callback_name) \
             WHERE NOT dead_letter",
    )
    .await;
    assert_eq!(
        problems(&pool).await,
        vec!["unique key on outbox_deliveries (event_id, callback_name)"]
    );

    // A DEFERRABLE constraint cannot be an `ON CONFLICT` arbiter either.
    run(
        &pool,
        "DROP INDEX uq_app_delivery; \
         ALTER TABLE outbox_deliveries ADD CONSTRAINT uq_app_delivery \
             UNIQUE (event_id, callback_name) DEFERRABLE INITIALLY IMMEDIATE",
    )
    .await;
    assert_eq!(
        problems(&pool).await,
        vec!["unique key on outbox_deliveries (event_id, callback_name)"]
    );
}

/// INCLUDE columns are not key columns, and an INVALID unique index cannot arbitrate ON CONFLICT.
#[tokio::test]
async fn unique_key_columns_ignores_include_columns_and_invalid_indexes() {
    let (pool, _options, _container) = db_with_dumped_schema().await;
    run(
        &pool,
        "ALTER TABLE outbox_deliveries \
         DROP CONSTRAINT outbox_deliveries_event_id_callback_name_key",
    )
    .await;

    // A covering index: key columns (event_id, callback_name), INCLUDE (attempts).
    run(
        &pool,
        "CREATE UNIQUE INDEX uq_app_delivery ON outbox_deliveries (event_id, callback_name) \
             INCLUDE (attempts)",
    )
    .await;
    assert_eq!(problems(&pool).await, Vec::<String>::new());

    // An INVALID unique index: a concurrent build that hits a duplicate leaves one behind.
    run(&pool, "DROP INDEX uq_app_delivery").await;
    run(
        &pool,
        "INSERT INTO outbox_events (kind, aggregate_type, aggregate_id, payload, callbacks) \
         VALUES ('k', 't', gen_random_uuid(), '{}', '[{\"name\": \"cb\"}]'); \
         INSERT INTO outbox_deliveries (event_id, callback_name, completion_mode) \
         SELECT event_id, 'cb', 'managed' FROM outbox_events, generate_series(1, 2)",
    )
    .await;
    leave_invalid_index(
        &pool,
        "CREATE UNIQUE INDEX CONCURRENTLY uq_app_delivery \
         ON outbox_deliveries (event_id, callback_name)",
        "uq_app_delivery",
    )
    .await;

    assert_eq!(
        problems(&pool).await,
        vec!["unique key on outbox_deliveries (event_id, callback_name)"]
    );
}

/// A view with the right name and every column is not a table: the check must still report it.
#[tokio::test]
async fn table_columns_does_not_accept_a_view_as_a_required_table() {
    let (pool, _options, _container) = empty_db().await;
    run(
        &pool,
        "CREATE VIEW outbox_events AS SELECT \
             1::bigint AS id, gen_random_uuid() AS event_id, ''::text AS kind, \
             ''::text AS aggregate_type, gen_random_uuid() AS aggregate_id, \
             '{}'::jsonb AS payload, '{}'::jsonb AS metadata, '[]'::jsonb AS callbacks, \
             NULL::text AS actor_id, NULL::uuid AS correlation_id, NULL::uuid AS causation_id, \
             now() AS created_at",
    )
    .await;

    assert_eq!(
        problems(&pool).await,
        vec![
            "table outbox_events",
            "table outbox_deliveries",
            "function outbox_notify_new_event()",
        ]
    );
}

/// A catalog query that fails is an error, never an empty ("schema verified") problem list.
#[tokio::test]
async fn find_missing_objects_returns_an_error_when_the_catalog_cannot_be_queried() {
    let (pool, _options, _container) = db_with_dumped_schema().await;
    pool.close().await;

    let result = find_missing_objects(&pool).await;

    assert!(
        matches!(result, Err(Error::Database(_))),
        "expected a database error, got {result:?}"
    );
}

// ── search_path ────────────────────────────────────────────────────────────────

/// The dispatcher's own queries use unqualified names, so the verification must resolve them the
/// same way: through the connection's `search_path`.
#[tokio::test]
async fn resolves_names_through_the_connection_search_path() {
    let (public_pool, options, _container) = empty_db().await;
    run(&public_pool, "CREATE SCHEMA app").await;

    let app_pool = pool_with(options.clone().options([("search_path", "app")])).await;
    apply_dumped_migrations(&app_pool).await;
    assert_eq!(problems(&app_pool).await, Vec::<String>::new());

    let app_then_public = pool_with(options.options([("search_path", "app,public")])).await;
    assert_eq!(problems(&app_then_public).await, Vec::<String>::new());

    // The default search_path does not reach the `app` schema: nothing resolves.
    assert_eq!(
        problems(&public_pool).await,
        vec![
            "table outbox_events",
            "table outbox_deliveries",
            "function outbox_notify_new_event()",
        ]
    );
}

// ── The list tracks the migrations ─────────────────────────────────────────────

/// Fails when a migration creates (or drops) an object that `REQUIRED_SCHEMA` does not (still)
/// list. A new migration must update `crates/core/src/schema_check.rs`, or external mode would
/// silently stop verifying part of the schema.
#[tokio::test]
async fn required_schema_covers_everything_the_migrations_create() {
    let (pool, _options, _container) = db_with_dumped_schema().await;
    let hint = "update REQUIRED_SCHEMA in crates/core/src/schema_check.rs";

    assert_eq!(
        names(
            &pool,
            "SELECT c.relname::text FROM pg_class c \
             WHERE c.relnamespace = to_regnamespace(current_schema()) AND c.relkind IN ('r', 'p')",
            None,
        )
        .await,
        set(REQUIRED_SCHEMA.tables.iter().map(|t| t.name)),
        "tables created by the migrations differ from the required list: {hint}"
    );

    for table in REQUIRED_SCHEMA.tables {
        assert_eq!(
            names(
                &pool,
                "SELECT a.attname::text FROM pg_attribute a \
                 WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped",
                Some(table.name),
            )
            .await,
            set(table.columns.iter().copied()),
            "columns of {} differ from the required list: {hint}",
            table.name
        );

        assert_eq!(
            names(
                &pool,
                "SELECT ic.relname::text FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid \
                 WHERE i.indrelid = to_regclass($1) AND NOT i.indisunique",
                Some(table.name),
            )
            .await,
            set(REQUIRED_SCHEMA
                .indexes
                .iter()
                .filter(|i| i.table == table.name)
                .map(|i| i.name)),
            "non-unique indexes on {} differ from the required list: {hint}",
            table.name
        );

        // Which columns each unique index covers is verified by `find_missing_objects` below; here
        // only that the migrations create no unique index the list does not know about.
        let unique_indexes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_index i WHERE i.indrelid = to_regclass($1) AND i.indisunique",
        )
        .bind(table.name)
        .fetch_one(&pool)
        .await
        .expect("count unique indexes");
        assert_eq!(
            unique_indexes as usize,
            REQUIRED_SCHEMA
                .unique_keys
                .iter()
                .filter(|k| k.table == table.name)
                .count(),
            "unique indexes on {} differ from the required list: {hint}",
            table.name
        );

        assert_eq!(
            names(
                &pool,
                "SELECT t.tgname::text FROM pg_trigger t \
                 WHERE t.tgrelid = to_regclass($1) AND NOT t.tgisinternal",
                Some(table.name),
            )
            .await,
            set(REQUIRED_SCHEMA
                .triggers
                .iter()
                .filter(|t| t.table == table.name)
                .map(|t| t.name)),
            "triggers on {} differ from the required list: {hint}",
            table.name
        );
    }

    assert_eq!(
        names(
            &pool,
            "SELECT p.oid::regprocedure::text FROM pg_proc p \
             WHERE p.pronamespace = to_regnamespace(current_schema())",
            None,
        )
        .await,
        set(REQUIRED_SCHEMA.functions.iter().copied()),
        "functions created by the migrations differ from the required list: {hint}"
    );

    let foreign_keys: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_constraint \
         WHERE contype = 'f' AND connamespace = to_regnamespace(current_schema())",
    )
    .fetch_one(&pool)
    .await
    .expect("count foreign keys");
    assert_eq!(
        foreign_keys as usize,
        REQUIRED_SCHEMA.foreign_keys.len(),
        "foreign keys created by the migrations differ from the required list: {hint}"
    );

    assert_eq!(
        problems(&pool).await,
        Vec::<String>::new(),
        "the schema the migrations create must satisfy the required list"
    );
}
