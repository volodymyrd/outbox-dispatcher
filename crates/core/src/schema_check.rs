//! Startup verification of the outbox schema for `database.schema_mode = "external"`.
//!
//! In external mode the application owns and migrates the outbox tables, and the application's own
//! migration history lives in `_sqlx_migrations`, so the dispatcher cannot use that table to judge
//! the schema. Instead it checks that every object its queries rely on exists.
//!
//! [`REQUIRED_SCHEMA`] is that list, derived from `migrations/*.sql`. **Every migration that adds,
//! renames or drops an object must update it**; the integration test
//! `required_schema_covers_everything_the_migrations_create` fails otherwise.
//!
//! Names are resolved through the connection's `search_path`, the same way the dispatcher's own
//! unqualified queries resolve them. Only presence is verified: column types, defaults and CHECK
//! constraints are not (the CHECK constraints guard the publisher's inserts, not the dispatcher).

use sqlx::PgPool;

use crate::error::Result;

#[derive(Debug)]
pub struct RequiredTable {
    pub name: &'static str,
    pub columns: &'static [&'static str],
}

/// A valid, non-deferrable, non-partial unique index (a PRIMARY KEY or UNIQUE constraint creates
/// one) over exactly these columns, in any order.
#[derive(Debug)]
pub struct RequiredUniqueKey {
    pub table: &'static str,
    pub columns: &'static [&'static str],
}

/// A single-column foreign key with `ON DELETE CASCADE`.
#[derive(Debug)]
pub struct RequiredForeignKey {
    pub table: &'static str,
    pub column: &'static str,
    pub references_table: &'static str,
    pub references_column: &'static str,
}

#[derive(Debug)]
pub struct RequiredIndex {
    pub name: &'static str,
    pub table: &'static str,
}

#[derive(Debug)]
pub struct RequiredTrigger {
    pub name: &'static str,
    pub table: &'static str,
}

#[derive(Debug)]
pub struct RequiredSchema {
    pub tables: &'static [RequiredTable],
    pub unique_keys: &'static [RequiredUniqueKey],
    pub foreign_keys: &'static [RequiredForeignKey],
    pub indexes: &'static [RequiredIndex],
    pub triggers: &'static [RequiredTrigger],
    /// Function signatures, e.g. `name()`.
    pub functions: &'static [&'static str],
}

/// Everything the dispatcher relies on, as created by `migrations/0001` and `migrations/0002`.
pub const REQUIRED_SCHEMA: RequiredSchema = RequiredSchema {
    // Every column is read (`fetch_new_events`, `fetch_event_with_deliveries`) or written.
    tables: &[
        RequiredTable {
            name: "outbox_events",
            columns: &[
                "id",
                "event_id",
                "kind",
                "aggregate_type",
                "aggregate_id",
                "payload",
                "metadata",
                "callbacks",
                "actor_id",
                "correlation_id",
                "causation_id",
                "created_at",
            ],
        },
        RequiredTable {
            name: "outbox_deliveries",
            columns: &[
                "id",
                "event_id",
                "callback_name",
                "completion_mode",
                "attempts",
                "last_error",
                "last_attempt_at",
                "available_at",
                "locked_until",
                "dispatched_at",
                "processed_at",
                "completion_cycles",
                "dead_letter",
                "created_at",
            ],
        },
    ],
    unique_keys: &[
        // Scheduler cursor (`WHERE id > $1 ORDER BY id`).
        RequiredUniqueKey {
            table: "outbox_events",
            columns: &["id"],
        },
        // Join key, and the target of `outbox_deliveries.event_id`'s foreign key.
        RequiredUniqueKey {
            table: "outbox_events",
            columns: &["event_id"],
        },
        // Row lock and admin operations address a delivery by id and expect exactly one row.
        RequiredUniqueKey {
            table: "outbox_deliveries",
            columns: &["id"],
        },
        // `ON CONFLICT (event_id, callback_name) DO NOTHING` in every delivery insert.
        RequiredUniqueKey {
            table: "outbox_deliveries",
            columns: &["event_id", "callback_name"],
        },
    ],
    foreign_keys: &[
        // The retention worker deletes events and relies on the cascade to remove their deliveries.
        RequiredForeignKey {
            table: "outbox_deliveries",
            column: "event_id",
            references_table: "outbox_events",
            references_column: "event_id",
        },
    ],
    indexes: &[
        RequiredIndex {
            name: "idx_outbox_events_aggregate",
            table: "outbox_events",
        },
        RequiredIndex {
            name: "idx_outbox_events_kind_created",
            table: "outbox_events",
        },
        RequiredIndex {
            name: "idx_outbox_events_correlation",
            table: "outbox_events",
        },
        // Migration 0002: serves the lookback sweep.
        RequiredIndex {
            name: "idx_outbox_events_created_at",
            table: "outbox_events",
        },
        RequiredIndex {
            name: "idx_outbox_deliveries_pending",
            table: "outbox_deliveries",
        },
        RequiredIndex {
            name: "idx_outbox_deliveries_external_pending",
            table: "outbox_deliveries",
        },
        RequiredIndex {
            name: "idx_outbox_deliveries_dead_letter",
            table: "outbox_deliveries",
        },
    ],
    // Wakes the scheduler through LISTEN/NOTIFY when an event is inserted.
    triggers: &[RequiredTrigger {
        name: "outbox_events_notify",
        table: "outbox_events",
    }],
    functions: &["outbox_notify_new_event()"],
};

/// Verifies [`REQUIRED_SCHEMA`] against the connected database and returns one line per object that
/// is missing or unusable; an empty list means the schema is complete.
///
/// A missing table is reported once: its columns, keys, indexes and trigger are implied, not listed.
/// Errors are returned only when the catalog itself cannot be queried.
pub async fn find_missing_objects(pool: &PgPool) -> Result<Vec<String>> {
    let required = &REQUIRED_SCHEMA;
    let mut problems = Vec::new();
    let mut present: Vec<&str> = Vec::with_capacity(required.tables.len());

    for table in required.tables {
        match table_columns(pool, table.name).await? {
            None => problems.push(format!("table {}", table.name)),
            Some(have) => {
                present.push(table.name);
                problems.extend(
                    table
                        .columns
                        .iter()
                        .filter(|column| !have.iter().any(|h| h == *column))
                        .map(|column| format!("column {}.{column}", table.name)),
                );
            }
        }
    }

    for &table in &present {
        let have = unique_key_columns(pool, table).await?;
        for key in required.unique_keys.iter().filter(|k| k.table == table) {
            if !have.iter().any(|h| same_columns(h, key.columns)) {
                problems.push(format!(
                    "unique key on {table} ({})",
                    key.columns.join(", ")
                ));
            }
        }
    }

    for fk in required.foreign_keys {
        if present.contains(&fk.table)
            && present.contains(&fk.references_table)
            && !has_cascading_foreign_key(pool, fk).await?
        {
            problems.push(format!(
                "foreign key {} ({}) -> {} ({}) ON DELETE CASCADE",
                fk.table, fk.column, fk.references_table, fk.references_column
            ));
        }
    }

    for index in required
        .indexes
        .iter()
        .filter(|i| present.contains(&i.table))
    {
        match index_is_valid(pool, index).await? {
            Some(true) => {}
            Some(false) => problems.push(format!(
                "index {} on {} is INVALID: either a CREATE INDEX CONCURRENTLY is still running \
                 (check `pg_stat_progress_create_index`; wait for it and restart) or it failed. \
                 If it failed, re-running the migration does not repair it once recorded: in a \
                 session with `SET statement_timeout = 0; SET lock_timeout = 0`, run \
                 `DROP INDEX CONCURRENTLY IF EXISTS {};` and then, as a separate statement, its \
                 CREATE INDEX statement from `RUST_LOG=off outbox-dispatcher migrations dump` (add \
                 CONCURRENTLY on a live table)",
                index.name, index.table, index.name
            )),
            None => problems.push(format!("index {} on {}", index.name, index.table)),
        }
    }

    for trigger in required
        .triggers
        .iter()
        .filter(|t| present.contains(&t.table))
    {
        if !has_trigger(pool, trigger).await? {
            problems.push(format!("trigger {} on {}", trigger.name, trigger.table));
        }
    }

    for signature in required.functions {
        if !function_exists(pool, signature).await? {
            problems.push(format!("function {signature}"));
        }
    }

    Ok(problems)
}

fn same_columns(have: &[String], required: &[&str]) -> bool {
    have.len() == required.len() && required.iter().all(|r| have.iter().any(|h| h == r))
}

/// Column names of the ordinary (or partitioned) table `name` as resolved through `search_path`,
/// or `None` when no such table exists.
async fn table_columns(pool: &PgPool, name: &str) -> Result<Option<Vec<String>>> {
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname::text \
         FROM pg_class c \
         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
         WHERE c.oid = to_regclass($1) AND c.relkind IN ('r', 'p')",
    )
    .bind(name)
    .fetch_all(pool)
    .await?;

    Ok((!columns.is_empty()).then_some(columns))
}

/// Key columns of every valid, non-deferrable, non-partial, non-expression unique index on `table`.
async fn unique_key_columns(pool: &PgPool, table: &str) -> Result<Vec<Vec<String>>> {
    Ok(sqlx::query_scalar(
        "SELECT array_agg(a.attname::text ORDER BY k.ord) \
         FROM pg_index i \
         CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
         WHERE i.indrelid = to_regclass($1) \
           AND i.indisunique AND i.indimmediate AND i.indisvalid \
           AND i.indpred IS NULL AND i.indexprs IS NULL \
           AND k.ord <= i.indnkeyatts \
         GROUP BY i.indexrelid",
    )
    .bind(table)
    .fetch_all(pool)
    .await?)
}

async fn has_cascading_foreign_key(pool: &PgPool, fk: &RequiredForeignKey) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 FROM pg_constraint c \
             WHERE c.contype = 'f' AND c.confdeltype = 'c' \
               AND c.conrelid = to_regclass($1) AND c.confrelid = to_regclass($2) \
               AND c.conkey = ARRAY(SELECT a.attnum FROM pg_attribute a \
                                    WHERE a.attrelid = c.conrelid AND a.attname::text = $3) \
               AND c.confkey = ARRAY(SELECT a.attnum FROM pg_attribute a \
                                     WHERE a.attrelid = c.confrelid AND a.attname::text = $4) \
         )",
    )
    .bind(fk.table)
    .bind(fk.references_table)
    .bind(fk.column)
    .bind(fk.references_column)
    .fetch_one(pool)
    .await?)
}

/// `None` when the index does not exist on its table, otherwise whether it is valid.
async fn index_is_valid(pool: &PgPool, index: &RequiredIndex) -> Result<Option<bool>> {
    Ok(sqlx::query_scalar(
        "SELECT i.indisvalid FROM pg_index i \
         WHERE i.indexrelid = to_regclass($1) AND i.indrelid = to_regclass($2)",
    )
    .bind(index.name)
    .bind(index.table)
    .fetch_optional(pool)
    .await?)
}

async fn has_trigger(pool: &PgPool, trigger: &RequiredTrigger) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 FROM pg_trigger t \
             WHERE t.tgrelid = to_regclass($1) AND t.tgname = $2 AND NOT t.tgisinternal \
         )",
    )
    .bind(trigger.table)
    .bind(trigger.name)
    .fetch_one(pool)
    .await?)
}

async fn function_exists(pool: &PgPool, signature: &str) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT to_regprocedure($1) IS NOT NULL")
        .bind(signature)
        .fetch_one(pool)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str) -> &'static RequiredTable {
        REQUIRED_SCHEMA
            .tables
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("{name} is not a required table"))
    }

    fn assert_columns_exist(table_name: &str, columns: &[&str]) {
        let t = table(table_name);
        for column in columns {
            assert!(
                t.columns.contains(column),
                "{table_name}.{column} is not in the required column list"
            );
        }
    }

    #[test]
    fn test_required_names_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for name in REQUIRED_SCHEMA
            .tables
            .iter()
            .map(|t| t.name)
            .chain(REQUIRED_SCHEMA.indexes.iter().map(|i| i.name))
            .chain(REQUIRED_SCHEMA.triggers.iter().map(|t| t.name))
            .chain(REQUIRED_SCHEMA.functions.iter().copied())
        {
            assert!(seen.insert(name), "{name} is listed twice");
        }
        for t in REQUIRED_SCHEMA.tables {
            let mut columns = std::collections::HashSet::new();
            for c in t.columns {
                assert!(columns.insert(c), "{}.{c} is listed twice", t.name);
            }
        }
    }

    #[test]
    fn test_keys_reference_required_tables_and_columns() {
        for key in REQUIRED_SCHEMA.unique_keys {
            assert_columns_exist(key.table, key.columns);
        }
        for fk in REQUIRED_SCHEMA.foreign_keys {
            assert_columns_exist(fk.table, &[fk.column]);
            assert_columns_exist(fk.references_table, &[fk.references_column]);
        }
        for index in REQUIRED_SCHEMA.indexes {
            table(index.table);
        }
        for trigger in REQUIRED_SCHEMA.triggers {
            table(trigger.table);
        }
    }

    #[test]
    fn test_required_schema_includes_the_lookback_sweep_index() {
        assert!(
            REQUIRED_SCHEMA
                .indexes
                .iter()
                .any(|i| i.name == "idx_outbox_events_created_at" && i.table == "outbox_events")
        );
    }

    #[test]
    fn test_same_columns_ignores_order_but_not_membership_or_length() {
        let have = vec!["event_id".to_string(), "callback_name".to_string()];
        assert!(same_columns(&have, &["callback_name", "event_id"]));
        assert!(!same_columns(&have, &["event_id"]));
        assert!(!same_columns(&have, &["event_id", "id"]));
        assert!(!same_columns(&have, &["event_id", "callback_name", "id"]));
    }
}
