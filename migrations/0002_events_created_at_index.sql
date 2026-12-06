-- no-transaction
-- ==============================================================================
-- INDEX: outbox_events (created_at)
-- ==============================================================================
-- Serves the scheduler's lookback sweep, which re-examines recent events
-- (WHERE created_at >= now() - schedule_lookback_secs) that the high-water cursor
-- has already passed but that still have no delivery rows.
--
-- The first line above is sqlx's no-transaction directive: CREATE INDEX CONCURRENTLY
-- cannot run inside a transaction block, and building concurrently keeps writers
-- (publishers) unblocked on a live table. It must stay the first line of the file.
--
-- Additive only: no table or column changes. If the concurrent build fails it leaves
-- an INVALID index behind, which IF NOT EXISTS would silently skip on the next run.
-- The dispatcher repairs this automatically: after migrations, while still holding the
-- migration lock, it drops and rebuilds idx_outbox_events_created_at if it is INVALID
-- or missing (e.g. dropped by hand while version 2 stays recorded).
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_outbox_events_created_at
    ON outbox_events (created_at);
