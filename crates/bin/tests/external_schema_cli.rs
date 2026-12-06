//! End-to-end tests for `database.schema_mode`, driving the real `outbox-dispatcher` binary.
//!
//! The scenario behind them: an application that migrates with sqlx owns the outbox tables, so its
//! own migration history (versions like `20261205000000`) sits in `_sqlx_migrations`. In the default
//! `managed` mode the dispatcher refuses to start on such a database; in `external` mode it must
//! start, without ever reading or writing that history.
//!
//! `rescan` shares the startup path of the long-running service (connect, prepare the schema,
//! verify it) and terminates on its own, so it stands in for `run`.
//!
//! Docker must be running for the tests that need a database.

use std::process::{Command, Output};
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;

/// A version no dispatcher binary knows: what an sqlx application's own history looks like.
const APP_MIGRATION_VERSION: i64 = 20_261_205_000_000;

const RESCAN: [&str; 3] = ["rescan", "--since", "2026-01-01T00:00:00Z"];

// ── Test helpers ───────────────────────────────────────────────────────────────

/// A fresh, empty Postgres.
async fn empty_database() -> (String, PgPool, testcontainers::ContainerAsync<Postgres>) {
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

    (url, pool, container)
}

/// A Postgres whose outbox schema was created the way an sqlx application would: the SQL that
/// `migrations dump` prints, run by the application's own tool, which records its own migration in
/// `_sqlx_migrations` and nothing else.
async fn application_database() -> (String, PgPool, testcontainers::ContainerAsync<Postgres>) {
    let (url, pool, container) = empty_database().await;

    for migration in sqlx::migrate!("../../migrations").migrations.iter() {
        sqlx::raw_sql(&migration.sql)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("applying migration {}: {e}", migration.version));
    }

    // Identical DDL to the one sqlx's own migrator creates.
    sqlx::raw_sql(
        "CREATE TABLE _sqlx_migrations ( \
             version BIGINT PRIMARY KEY, \
             description TEXT NOT NULL, \
             installed_on TIMESTAMPTZ NOT NULL DEFAULT now(), \
             success BOOLEAN NOT NULL, \
             checksum BYTEA NOT NULL, \
             execution_time BIGINT NOT NULL \
         )",
    )
    .execute(&pool)
    .await
    .expect("create _sqlx_migrations");
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ($1, 'outbox tables', TRUE, $2, 0)",
    )
    .bind(APP_MIGRATION_VERSION)
    .bind(vec![0u8; 48])
    .execute(&pool)
    .await
    .expect("record the application's migration");

    (url, pool, container)
}

/// The dispatcher binary with a hermetic environment: only the variables set here are visible.
///
/// The base `envs/app_config.toml` alone fails validation (`dispatch_concurrency` 16 exceeds
/// `max_connections` 10; the per-environment files lower it), hence the two overrides.
fn dispatcher(database_url: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_outbox-dispatcher"));
    cmd.env_clear()
        .env(
            "APP_CONFIG_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../envs"),
        )
        .env("APP_ENV", "test")
        .env("APP__DATABASE__MAX_CONNECTIONS", "5")
        .env("APP__DISPATCH__DISPATCH_CONCURRENCY", "4")
        .env("DATABASE_URL", database_url)
        .env("ADMIN_TOKEN", "test-admin-token")
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    cmd
}

fn external(mut cmd: Command) -> Command {
    cmd.env("APP__DATABASE__SCHEMA_MODE", "external");
    cmd
}

async fn run(cmd: Command) -> Output {
    let mut cmd = tokio::process::Command::from(cmd);
    cmd.kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .expect("outbox-dispatcher did not exit within 120s")
        .expect("spawn outbox-dispatcher")
}

fn describe(out: &Output) -> String {
    format!(
        "status: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

async fn applied_versions(pool: &PgPool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .expect("read _sqlx_migrations")
}

// ── Database-backed tests ──────────────────────────────────────────────────────

/// External mode starts on the application's database and leaves its migration history exactly
/// as it found it.
#[tokio::test(flavor = "multi_thread")]
async fn external_mode_starts_on_a_database_with_a_foreign_migration_history() {
    let (url, pool, _container) = application_database().await;

    let mut cmd = external(dispatcher(&url));
    cmd.args(RESCAN);
    let out = run(cmd).await;

    assert!(out.status.success(), "{}", describe(&out));
    let logs = stdout(&out);
    assert!(
        logs.contains("outbox schema verified"),
        "{}",
        describe(&out)
    );
    assert!(logs.contains("rescan complete"), "{}", describe(&out));
    assert_eq!(applied_versions(&pool).await, vec![APP_MIGRATION_VERSION]);
}

/// Regression guard for the default mode: the downgrade guard still refuses a database whose
/// migration history is ahead of the binary, and `migrate` still cannot run over foreign versions.
#[tokio::test(flavor = "multi_thread")]
async fn managed_mode_still_refuses_the_same_database() {
    let (url, pool, _container) = application_database().await;

    let mut guard = dispatcher(&url);
    guard.arg("--skip-migrations").args(RESCAN);
    let out = run(guard).await;
    assert!(!out.status.success(), "{}", describe(&out));
    let err = stderr(&out);
    assert!(
        err.contains("schema version mismatch"),
        "{}",
        describe(&out)
    );
    assert!(
        err.contains(&APP_MIGRATION_VERSION.to_string()),
        "{}",
        describe(&out)
    );

    let mut migrate = dispatcher(&url);
    migrate.arg("migrate");
    let out = run(migrate).await;
    assert!(!out.status.success(), "{}", describe(&out));
    assert!(
        stderr(&out).contains(&APP_MIGRATION_VERSION.to_string()),
        "{}",
        describe(&out)
    );

    assert_eq!(applied_versions(&pool).await, vec![APP_MIGRATION_VERSION]);
}

/// Default behaviour is unchanged: `migrate` builds the schema and records it, and the same schema
/// is accepted as it stands when an existing deployment switches to external mode.
#[tokio::test(flavor = "multi_thread")]
async fn managed_mode_migrates_a_fresh_database_and_the_result_passes_external_verification() {
    let (url, pool, _container) = empty_database().await;
    let embedded: Vec<i64> = sqlx::migrate!("../../migrations")
        .migrations
        .iter()
        .map(|m| m.version)
        .collect();

    let mut migrate = dispatcher(&url);
    migrate.arg("migrate");
    let out = run(migrate).await;
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(applied_versions(&pool).await, embedded);

    let mut managed = dispatcher(&url);
    managed.args(RESCAN);
    let out = run(managed).await;
    assert!(out.status.success(), "{}", describe(&out));

    let mut switched = external(dispatcher(&url));
    switched.args(RESCAN);
    let out = run(switched).await;
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        stdout(&out).contains("outbox schema verified"),
        "{}",
        describe(&out)
    );
    assert_eq!(applied_versions(&pool).await, embedded);
}

#[tokio::test(flavor = "multi_thread")]
async fn external_mode_refuses_to_start_naming_the_missing_index() {
    let (url, pool, _container) = application_database().await;
    sqlx::raw_sql("DROP INDEX idx_outbox_events_created_at")
        .execute(&pool)
        .await
        .expect("drop index");

    let mut cmd = external(dispatcher(&url));
    cmd.args(RESCAN);
    let out = run(cmd).await;

    assert!(!out.status.success(), "{}", describe(&out));
    let err = stderr(&out);
    assert!(
        err.contains("1 object(s) missing or unusable")
            && err.contains("- index idx_outbox_events_created_at on outbox_events"),
        "{}",
        describe(&out)
    );
    assert!(err.contains("migrations dump"), "{}", describe(&out));
    assert!(
        err.contains("Sharing the application's database (external schema mode)"),
        "{}",
        describe(&out)
    );
}

/// `--skip-migrations` on a fresh database: the downgrade guard sees no `_sqlx_migrations`
/// (42P01) and lets startup continue; nothing is migrated or recorded. `rescan` then fails on
/// the missing outbox table, which proves the schema step itself passed.
#[tokio::test(flavor = "multi_thread")]
async fn prepare_schema_managed_skip_migrations_accepts_a_fresh_database() {
    let (url, pool, _container) = empty_database().await;

    let mut cmd = dispatcher(&url);
    cmd.arg("--skip-migrations").args(RESCAN);
    let out = run(cmd).await;

    assert!(!out.status.success(), "{}", describe(&out));
    let err = stderr(&out);
    assert!(
        !err.contains("querying applied migration versions")
            && !err.contains("schema version mismatch"),
        "the downgrade guard must accept a fresh database: {}",
        describe(&out)
    );
    assert!(
        err.contains("querying rescan start cursor"),
        "startup must get past prepare_schema: {}",
        describe(&out)
    );

    let history: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
            .fetch_one(&pool)
            .await
            .expect("check _sqlx_migrations");
    assert_eq!(
        history, None,
        "--skip-migrations must not create the migration history"
    );
}

/// External mode on a database the application has not migrated yet: one error lists every
/// missing object, and the dispatcher creates nothing (no tables, no migration history).
#[tokio::test(flavor = "multi_thread")]
async fn verify_external_schema_lists_every_missing_object_on_an_empty_database() {
    let (url, pool, _container) = empty_database().await;

    let mut cmd = external(dispatcher(&url));
    cmd.args(RESCAN);
    let out = run(cmd).await;

    assert!(!out.status.success(), "{}", describe(&out));
    let err = stderr(&out);
    assert!(
        err.contains("the outbox schema is incomplete"),
        "{}",
        describe(&out)
    );
    for expected in [
        "\n  - table outbox_events",
        "\n  - table outbox_deliveries",
        "\n  - function outbox_notify_new_event()",
    ] {
        assert!(
            err.contains(expected),
            "missing {expected:?}: {}",
            describe(&out)
        );
    }
    assert!(err.contains("migrations dump"), "{}", describe(&out));

    for relation in ["_sqlx_migrations", "outbox_events", "outbox_deliveries"] {
        let found: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(relation)
            .fetch_one(&pool)
            .await
            .expect("check relation");
        assert_eq!(found, None, "external mode must not create {relation}");
    }
}

// ── Tests that need no database ────────────────────────────────────────────────

/// `migrate` is refused before any connection is attempted, so the URL here points nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn migrate_is_refused_in_external_mode() {
    let mut cmd = external(dispatcher("postgres://nobody:nothing@127.0.0.1:1/none"));
    cmd.arg("migrate");
    let out = run(cmd).await;

    assert!(!out.status.success(), "{}", describe(&out));
    let err = stderr(&out);
    assert!(err.contains("`migrate` is disabled"), "{}", describe(&out));
    assert!(
        err.contains("outbox-dispatcher migrations dump"),
        "{}",
        describe(&out)
    );
    assert!(
        err.contains("Sharing the application's database (external schema mode)"),
        "{}",
        describe(&out)
    );
    assert!(
        !err.contains("connecting to Postgres"),
        "must refuse before connecting: {}",
        describe(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_schema_mode_is_rejected_at_startup() {
    let mut cmd = dispatcher("postgres://nobody:nothing@127.0.0.1:1/none");
    cmd.env("APP__DATABASE__SCHEMA_MODE", "shared")
        .arg("migrate");
    let out = run(cmd).await;

    assert!(!out.status.success(), "{}", describe(&out));
    let err = stderr(&out);
    assert!(
        err.contains("failed to load app config")
            && err.contains("database.schema_mode")
            && err.contains("shared"),
        "{}",
        describe(&out)
    );
}

/// The documented way to capture the SQL: with logging off, stdout is the migrations and nothing
/// else (the startup log lines would otherwise be mixed into it).
#[tokio::test(flavor = "multi_thread")]
async fn migrations_dump_prints_only_the_sql_when_logging_is_off() {
    let mut cmd = dispatcher("postgres://nobody:nothing@127.0.0.1:1/none");
    cmd.env("RUST_LOG", "off").args(["migrations", "dump"]);
    let out = run(cmd).await;

    assert!(out.status.success(), "{}", describe(&out));
    let dump = stdout(&out);
    assert!(dump.starts_with("-- Version: 1\n"), "{}", describe(&out));
    for migration in sqlx::migrate!("../../migrations").migrations.iter() {
        assert!(
            dump.contains(&format!("-- Version: {}\n", migration.version))
                && dump.contains(&*migration.sql),
            "migration {} is missing from the dump",
            migration.version
        );
    }
}
