//! Scheduler — event discovery, callback expansion, and the LISTEN/NOTIFY wake loop.
//!
//! # Responsibilities
//!
//! 1. **Cursor recovery** — on startup, recover the high-water mark from the database
//!    so the first poll resumes from where the previous run left off.
//! 2. **Event scheduling** — for each new event, expand its `callbacks` array into
//!    `outbox_deliveries` rows, validating each callback structurally. Invalid callbacks
//!    are immediately dead-lettered; events whose payload exceeds the configured limit are
//!    dead-lettered in bulk. Poison-pill rows (corrupt JSONB that cannot be deserialized)
//!    are logged, metered, and dead-lettered under `<root>` so one bad row cannot stall the
//!    queue or be re-examined by every lookback sweep.
//! 3. **Lookback sweep** — `outbox_events.id` is allocated at INSERT but the row only becomes
//!    visible at COMMIT, so a transaction that commits after a higher-id one is skipped by
//!    the high-water cursor. A periodic sweep (and one at startup) schedules recent events
//!    behind the cursor that still have no delivery rows; see [`schedule_missed_events`].
//! 4. **Dispatch** — fetch due deliveries and invoke the `Callback` trait implementation
//!    concurrently for each one, writing results back to the repository.
//! 5. **External-completion sweep** — rate-limited sweep of hung external-mode rows:
//!    reset for redelivery or dead-letter after cycle exhaustion (Phase 5).
//! 6. **Wake source** — a `PgListener` that listens on `outbox_events_new` wakes the loop
//!    with sub-second latency on every INSERT; a periodic poll-timer is the fallback if
//!    the LISTEN connection is lost or too quiet.
//! 7. **Graceful shutdown** — a `CancellationToken` lets the caller signal shutdown; the
//!    loop drains any in-progress scheduling/dispatch step and returns cleanly.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use crate::callbacks::{parse_callbacks, payload_too_large_error};
use crate::config::DispatchConfig;
use crate::dispatch::{Callback, dispatch_due};
use crate::error::Result;
use crate::metrics;
use crate::repo::Repo;
use crate::schema::RawEvent;
use crate::timeout_sweep::sweep_hung_external;
use sqlx::postgres::PgListener;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

// ── Public API ─────────────────────────────────────────────────────────────────

/// A shared boolean that reflects whether the `PgListener` connection is up.
///
/// `true` means the LISTEN connection is established; `false` means it is
/// disconnected or has not yet connected. This is updated by the wake loop.
pub type ListenerStatus = Arc<AtomicBool>;

/// A shared timestamp updated after each successful scheduler cycle.
///
/// Stores milliseconds since the Unix epoch (`chrono::Utc::now().timestamp_millis()`),
/// or `0` if no cycle has completed yet. Lock-free and async-safe.
///
/// The admin `/ready` endpoint uses this to check that the scheduler is still
/// running within `2 × poll_interval`.
pub type LastCycleAt = Arc<AtomicI64>;

/// Run the main dispatch loop until `shutdown` is cancelled.
///
/// Each wake cycle:
/// 1. Discovers new events and expands callbacks into delivery rows (scheduling).
/// 2. Rate-limited: schedules recent events the cursor already passed (lookback sweep).
/// 3. Fetches due deliveries and invokes the `Callback` implementation concurrently.
/// 4. Rate-limited: sweeps hung external-mode rows for redelivery or dead-letter.
///
/// The lookback sweep also runs once at startup, right after the cursor is recovered, to
/// cover transactions that were in flight across a restart or deploy.
///
/// The `listener_status` value is set to `true` while the LISTEN connection is up and
/// `false` when it drops. Callers (e.g. the admin `/ready` endpoint) can inspect it.
///
/// `last_cycle_at` is updated with `chrono::Utc::now().timestamp_millis()` after each successful
/// cycle. The admin `/ready` endpoint checks this against `2 × poll_interval`.
pub async fn run_scheduler(
    repo: Arc<dyn Repo>,
    callback: Arc<dyn Callback>,
    config: DispatchConfig,
    listener: PgListener,
    listener_status: ListenerStatus,
    shutdown: CancellationToken,
) -> Result<()> {
    run_scheduler_with_cycle_tracker(
        repo,
        callback,
        config,
        listener,
        listener_status,
        shutdown,
        None,
    )
    .await
}

/// Like [`run_scheduler`] but also updates `last_cycle_at` after each successful cycle.
pub async fn run_scheduler_with_cycle_tracker(
    repo: Arc<dyn Repo>,
    callback: Arc<dyn Callback>,
    config: DispatchConfig,
    mut listener: PgListener,
    listener_status: ListenerStatus,
    shutdown: CancellationToken,
    last_cycle_at: Option<LastCycleAt>,
) -> Result<()> {
    // Subscribe to the NOTIFY channel.
    listener
        .listen(&config.notify_channel)
        .await
        .inspect_err(|e| {
            warn!(channel = %config.notify_channel, error = %e, "failed to LISTEN on channel");
        })?;

    listener_status.store(true, Ordering::Release);
    metrics::set_listener_connection_status(true);
    info!(channel = %config.notify_channel, "LISTEN connection established");

    // Recover the event cursor so we don't re-process already-scheduled events.
    let mut cursor = repo.recover_cursor().await?;
    debug!(cursor, "recovered event cursor from database");

    let poll_interval = config.poll_interval;
    let sweep_interval = config.external_timeout_sweep_interval;
    let lookback_enabled = !config.schedule_lookback.is_zero();
    let lookback_interval = config.schedule_lookback_interval;
    let mut next_poll = Instant::now() + poll_interval;
    let mut last_sweep = Instant::now();
    let mut lookback_backlog = false;
    let mut lookback_failures: u32 = 0;

    // Transactions that were in flight across a restart or deploy committed behind the
    // recovered cursor; schedule them before the first cycle.
    if lookback_enabled {
        info!(
            lookback_secs = config.schedule_lookback.as_secs(),
            interval_secs = lookback_interval.as_secs(),
            "commit-order lookback sweep enabled"
        );
        lookback_backlog = run_lookback_sweep(repo.as_ref(), &config, cursor)
            .await
            .unwrap_or(false);
    } else {
        warn!(
            "commit-order lookback sweep is disabled (dispatch.schedule_lookback_secs = 0); \
             events whose transaction commits behind the cursor will not be scheduled"
        );
    }
    let mut last_lookback_sweep = Instant::now();

    // Tracks consecutive **scheduling** failures so we can apply a capped backoff
    // and avoid log-spamming at full speed during a sustained DB outage.
    // Dispatch / sweep errors are logged but do not contribute to the backoff because
    // dispatch_one already swallows per-row failures and the sweeper is rate-limited.
    let mut consecutive_errors: u32 = 0;

    loop {
        tokio::select! {
            biased;

            // Shutdown takes highest priority.
            _ = shutdown.cancelled() => {
                info!("scheduler received shutdown signal, stopping");
                listener_status.store(false, Ordering::Release);
                metrics::set_listener_connection_status(false);
                return Ok(());
            }

            // LISTEN notification from Postgres — lowest latency wake.
            result = listener.recv() => {
                match result {
                    Ok(notification) => {
                        debug!(
                            channel = %notification.channel(),
                            payload = notification.payload(),
                            "received NOTIFY",
                        );
                        listener_status.store(true, Ordering::Release);
                        metrics::set_listener_connection_status(true);
                    }
                    Err(e) => {
                        // sqlx PgListener reconnects automatically; we update the status
                        // gauge and let the poll-timer keep us functional.
                        warn!(error = %e, "LISTEN connection lost; will rely on poll-timer until reconnected");
                        listener_status.store(false, Ordering::Release);
                        metrics::set_listener_connection_status(false);
                    }
                }
            }

            // Poll-timer fallback: fires at most every poll_interval.
            _ = sleep_until(next_poll) => {
                debug!("scheduler poll-timer fired");
            }
        }

        // Drain any further notifications that arrived since the select fired so we run
        // one scheduling pass per *batch* of signals rather than one pass per signal.
        // This prevents a burst of 1000 NOTIFYs from triggering 1000 redundant cycles.
        //
        // We wrap try_recv() in a zero-duration timeout because sqlx 0.8.x's
        // PgListener::try_recv() may await on the socket instead of returning Ok(None)
        // immediately when no notification is buffered.  Without the timeout the loop
        // would block indefinitely the first time the socket has no pending data,
        // preventing schedule_new_deliveries from ever being called.
        while matches!(
            timeout(Duration::ZERO, listener.try_recv()).await,
            Ok(Ok(Some(_)))
        ) {
            // intentionally discarded — we just want to flush the buffer
        }

        // Start the cycle clock before Step 1 so the recorded duration covers
        // every step (schedule_new_deliveries, the lookback sweep, dispatch_due,
        // sweep_hung_external), matching the "full scheduler cycle duration" label on
        // the metric.
        let cycle_start = std::time::Instant::now();

        // ── Step 1: discover new events, expand callbacks into deliveries ─────
        match schedule_new_deliveries(repo.as_ref(), &config, cursor).await {
            Ok(new_cursor) => {
                cursor = new_cursor;
                consecutive_errors = 0;
            }
            Err(e) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                error!(
                    error = %e,
                    consecutive_errors,
                    "error during schedule_new_deliveries; will retry on next wake"
                );
                // Cap at poll_interval so we never delay longer than a regular poll.
                let backoff = poll_interval.min(Duration::from_millis(
                    100u64.saturating_mul(1u64 << consecutive_errors.min(6)),
                ));
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        info!("scheduler received shutdown signal during error backoff, stopping");
                        listener_status.store(false, Ordering::Release);
                        metrics::set_listener_connection_status(false);
                        return Ok(());
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
                // Reset the poll timer before continuing.
                next_poll = Instant::now() + poll_interval;
                continue;
            }
        }

        // ── Step 1b: lookback sweep for events committed behind the cursor ────
        // Rate-limited like the external-completion sweep, and run before dispatch so a
        // rescued event's deliveries are picked up in this same cycle. While a backlog
        // remains, follow-up sweeps run once per poll_interval instead of every
        // lookback_interval: fast enough to drain, without a full-window scan on every wake.
        // Consecutive failures back off exponentially up to lookback_interval without dropping
        // the backlog flag.
        let lookback_gap = if lookback_backlog {
            poll_interval
                .saturating_mul(1u32 << lookback_failures.min(6))
                .min(lookback_interval)
        } else {
            lookback_interval
        };
        if lookback_enabled && last_lookback_sweep.elapsed() >= lookback_gap {
            match run_lookback_sweep(repo.as_ref(), &config, cursor).await {
                Some(backlog) => {
                    lookback_backlog = backlog;
                    lookback_failures = 0;
                }
                None => lookback_failures = lookback_failures.saturating_add(1),
            }
            last_lookback_sweep = Instant::now();
        }

        // ── Step 2: dispatch due deliveries ───────────────────────────────────
        if let Err(e) = dispatch_due(repo.as_ref(), callback.as_ref(), &config).await {
            error!(error = %e, "dispatch cycle failed");
            // Non-fatal: individual dispatch failures are handled inside dispatch_due.
        }

        // ── Step 3: external-completion timeout sweep (rate-limited) ─────────
        if last_sweep.elapsed() >= sweep_interval {
            if let Err(e) = sweep_hung_external(repo.as_ref(), &config).await {
                error!(error = %e, "error during external-completion timeout sweep");
            }
            last_sweep = Instant::now();
        }

        metrics::record_cycle_duration(cycle_start.elapsed().as_secs_f64());

        // Reset the poll timer after every cycle so the next timer fire is a full
        // poll_interval away from the last completed cycle.
        next_poll = Instant::now() + poll_interval;

        // Update the last-cycle timestamp so the admin /ready endpoint knows the
        // scheduler is still alive.
        if let Some(ref tracker) = last_cycle_at {
            tracker.store(chrono::Utc::now().timestamp_millis(), Ordering::Release);
        }
    }
}

// ── Scheduling ─────────────────────────────────────────────────────────────────

/// Upper bound on the batches one lookback sweep processes. Keeps a sweep from starving the
/// scheduler loop (and with it the `/ready` heartbeat, which allows `2 × poll_interval`
/// between cycles); whatever is left is picked up by the next sweep.
const MAX_LOOKBACK_BATCHES_PER_SWEEP: usize = 4;

/// Fetch new events since `cursor`, expand their callbacks into delivery rows,
/// and return the updated cursor (the highest event id processed).
///
/// Each event is processed independently so one bad event does not block the rest.
/// Poison-pill rows (JSONB that fails deserialization) are counted, logged at `error`,
/// and dead-lettered under `<root>`; the cursor still advances past them.
///
/// This function is intentionally `pub` so integration tests can drive it directly
/// without starting the full wake loop.
pub async fn schedule_new_deliveries(
    repo: &dyn Repo,
    config: &DispatchConfig,
    cursor: i64,
) -> Result<i64> {
    let new_events = repo
        .fetch_new_events(cursor, config.schedule_batch_size)
        .await?;
    if new_events.is_empty() {
        return Ok(cursor);
    }

    let mut new_cursor = cursor;

    for event in &new_events {
        schedule_event(repo, config, event).await?;

        // Cursor advance is the commit point for "this event has been fully scheduled".
        // Only advance after all DB writes for this event have succeeded.
        new_cursor = event.id;
    }

    Ok(new_cursor)
}

/// Schedule events the cursor has already passed but that never got delivery rows, and
/// return how many were scheduled.
///
/// `outbox_events.id` is allocated at INSERT while the row only becomes visible at COMMIT.
/// When a transaction holding a lower id commits after one holding a higher id, the
/// high-water cursor advances past the lower id before that row is visible and
/// [`schedule_new_deliveries`] never sees it. This sweep closes the gap: it re-examines events
/// with `id <= cursor` created within `config.schedule_lookback` (database time) that still
/// have no delivery rows, and schedules them through the same per-event path as the fast path.
/// Scheduling is idempotent, so a repeat or a race with another replica is harmless.
///
/// An event is only guaranteed to be found if its transaction commits within the lookback
/// window; later commits need the manual `rescan --since` command.
///
/// Work per call is capped at [`MAX_LOOKBACK_BATCHES_PER_SWEEP`] batches of
/// `config.schedule_batch_size`; a backlog larger than that drains over successive sweeps.
/// Returns `Ok(0)` without touching the database when the sweep is disabled
/// (`schedule_lookback` is zero). Like [`schedule_new_deliveries`] it is `pub` so integration
/// tests can drive it directly.
pub async fn schedule_missed_events(
    repo: &dyn Repo,
    config: &DispatchConfig,
    cursor: i64,
) -> Result<u64> {
    sweep_missed_events(repo, config, cursor)
        .await
        .map(|(scheduled, _)| scheduled)
}

/// Returns `(scheduled, backlog_remaining)`; `backlog_remaining` is true when the sweep
/// stopped at the batch cap on a full page.
async fn sweep_missed_events(
    repo: &dyn Repo,
    config: &DispatchConfig,
    cursor: i64,
) -> Result<(u64, bool)> {
    if config.schedule_lookback.is_zero() {
        return Ok((0, false));
    }

    let mut scheduled = 0u64;
    let mut after_id = 0i64;

    for _ in 0..MAX_LOOKBACK_BATCHES_PER_SWEEP {
        let batch = repo
            .fetch_unscheduled_events(
                after_id,
                cursor,
                config.schedule_lookback,
                config.schedule_batch_size,
            )
            .await?;
        let Some(last) = batch.last() else {
            return Ok((scheduled, false));
        };
        after_id = last.id;

        for event in &batch {
            if schedule_event(repo, config, event).await? {
                info!(
                    event_id = %event.event_id,
                    id = event.id,
                    created_at = %event.created_at,
                    "lookback sweep scheduled an event the cursor had already passed"
                );
                metrics::inc_missed_events_total();
                scheduled += 1;
            }
        }

        if (batch.len() as i64) < config.schedule_batch_size {
            return Ok((scheduled, false));
        }
    }

    Ok((scheduled, true))
}

/// Run one lookback sweep for the scheduler loop. A failure is logged and metered but never
/// propagated: the sweep is a safety net and must not take the loop down. Returns
/// `Some(backlog)` on success and `None` on error, so the caller keeps its previous backlog
/// state and an interrupted drain resumes after the caller's (backed-off) drain interval.
async fn run_lookback_sweep(repo: &dyn Repo, config: &DispatchConfig, cursor: i64) -> Option<bool> {
    match sweep_missed_events(repo, config, cursor).await {
        Ok((scheduled, backlog)) => {
            if backlog {
                warn!(
                    scheduled,
                    cursor, "lookback sweep hit its batch cap; continuing after poll_interval"
                );
            } else {
                debug!(scheduled, cursor, "lookback sweep complete");
            }
            Some(backlog)
        }
        Err(e) => {
            error!(error = %e, "error during lookback sweep; will retry");
            metrics::inc_corrupted_rows_total(metrics::stage::LOOKBACK);
            None
        }
    }
}

/// Expand one event's callbacks into delivery rows. This is the per-event body shared by the
/// cursor fast path ([`schedule_new_deliveries`]) and the lookback sweep
/// ([`schedule_missed_events`]).
///
/// Returns `Ok(true)` when the event now has delivery rows (valid, dead-lettered, or both) and
/// `Ok(false)` when it was skipped and has none (currently never returned: poison pills are
/// dead-lettered under `<root>` and so return `Ok(true)`). DB errors are propagated, so
/// the caller must not treat the event as scheduled.
async fn schedule_event(
    repo: &dyn Repo,
    config: &DispatchConfig,
    event: &RawEvent,
) -> Result<bool> {
    // ── Payload-size guard ────────────────────────────────────────────────────
    // Events that exceed the limit are dead-lettered immediately for every
    // callback in the list. This is a documented carve-out from the normal
    // "dead_letter only via attempts >= max_attempts" rule (see §8.2 / §2.3).
    if event.payload_size_bytes > config.payload_size_limit_bytes {
        let reason =
            payload_too_large_error(event.payload_size_bytes, config.payload_size_limit_bytes);
        warn!(
            event_id = %event.event_id,
            payload_bytes = event.payload_size_bytes,
            limit_bytes = config.payload_size_limit_bytes,
            "payload too large — dead-lettering all callbacks"
        );
        metrics::inc_payload_size_rejections_total(&event.kind);
        let names = extract_callback_names(&event.callbacks);
        let entries: Vec<(String, String)> =
            names.into_iter().map(|n| (n, reason.clone())).collect();
        // Propagate: a transient DB error here would otherwise lose the dead-letter
        // record for an oversized payload and skip the event from the cursor.
        repo.create_invalid_deliveries(event.event_id, &entries)
            .await?;
        return Ok(true);
    }

    // ── Structural validation & callback expansion ────────────────────────────
    // `parse_callbacks` returns a split of valid and invalid entries; both are written
    // together through `schedule_event_deliveries` (idempotent via UNIQUE constraint).
    let parsed = parse_callbacks(&event.callbacks, config);

    // Array-level rejection guard: `parse_callbacks` returns only `<root>` invalid
    // entries when the JSONB cannot be handled at the array level.
    //
    // Two distinct cases:
    //   (a) Truly corrupt / non-array JSONB — no callback names to materialise.
    //       Log and dead-letter under `<root>` (poison pill) so the event gets a delivery
    //       row: the lookback sweep stops re-examining it and retention can delete it.
    //       Unreachable in practice because of the DB CHECK constraint.
    //   (b) Valid array that fails an array-level check (e.g. too many callbacks).
    //       Dead-letter every named entry so the rejection is visible to operators
    //       via the admin dead-letter list.
    if parsed.valid.is_empty() && parsed.invalid.iter().all(|(n, _, _)| n == "<root>") {
        if event.callbacks.is_array() {
            // Array exists but failed an array-level check (e.g. too many callbacks).
            // Dead-letter every entry so the rejection is visible in the dead-letter list.
            let (reason_code, reason_msg) = parsed
                .invalid
                .first()
                .map(|(_, code, msg)| (*code, msg.clone()))
                .unwrap_or((
                    crate::callbacks::InvalidReason::Other,
                    "invalid_callback: unspecified array-level rejection".to_string(),
                ));
            let entries: Vec<(String, String)> = extract_callback_names(&event.callbacks)
                .into_iter()
                .map(|n| (n, reason_msg.clone()))
                .collect();
            metrics::inc_invalid_callbacks_total_by(
                reason_code.metric_label(),
                entries.len() as u64,
            );
            repo.create_invalid_deliveries(event.event_id, &entries)
                .await?;
            return Ok(true);
        }

        // Truly unparseable JSONB — currently unreachable due to DB CHECK constraint.
        error!(
            event_id = %event.event_id,
            callbacks_json = %event.callbacks,
            "callbacks JSONB is structurally corrupt — dead-lettering event (poison pill)"
        );
        metrics::inc_corrupted_rows_total(metrics::stage::SCHEDULE);
        repo.create_invalid_deliveries(
            event.event_id,
            &[(
                "<root>".to_owned(),
                "invalid_callback: callbacks JSONB is not an array".to_owned(),
            )],
        )
        .await?;
        return Ok(true);
    }

    // Emit events_total once per successfully-parsed event.
    metrics::inc_events_total(&event.kind);

    // Emit invalid_callbacks_total for each structurally invalid callback.
    for (_, reason_code, _) in &parsed.invalid {
        metrics::inc_invalid_callbacks_total(reason_code.metric_label());
    }

    // Valid and dead-lettered rows are written atomically: the lookback sweep treats
    // "has any delivery row" as "fully scheduled", so a partial write would never be repaired.
    let invalid_entries: Vec<(String, String)> = parsed
        .invalid
        .iter()
        .map(|(name, _, msg)| (name.clone(), msg.clone()))
        .collect();
    repo.schedule_event_deliveries(event.event_id, &parsed.valid, &invalid_entries)
        .await?;

    Ok(true)
}

// ── Helpers ────────────────────────────────────────────────────────────────────

/// Extract callback names from a JSONB array without full validation.
///
/// Used in the payload-size rejection path and array-level rejection path where we
/// need names to dead-letter each callback without running full structural validation.
///
/// The DB CHECK constraint guarantees `callbacks` is a non-empty array; the
/// `debug_assert!` below catches regressions in tests.
fn extract_callback_names(callbacks: &serde_json::Value) -> Vec<String> {
    debug_assert!(
        callbacks.as_array().is_some_and(|a| !a.is_empty()),
        "callbacks JSONB must be a non-empty array (DB CHECK constraint)"
    );
    callbacks
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, v)| {
            v.get("name")
                .and_then(|n| n.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("[{i}]"))
        })
        .collect()
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── extract_callback_names ────────────────────────────────────────────────

    #[test]
    fn extract_names_from_array_of_named_objects() {
        let callbacks = json!([
            {"name": "send_email", "url": "https://a.example.com/"},
            {"name": "push_notif", "url": "https://b.example.com/"}
        ]);
        let names = extract_callback_names(&callbacks);
        assert_eq!(names, vec!["send_email", "push_notif"]);
    }

    #[test]
    fn extract_names_falls_back_for_missing_name_field() {
        let callbacks = json!([
            {"url": "https://a.example.com/"},
            {"name": "push_notif"}
        ]);
        let names = extract_callback_names(&callbacks);
        assert_eq!(names, vec!["[0]", "push_notif"]);
    }

    #[test]
    fn extract_names_non_string_name_field_falls_back() {
        let callbacks = json!([{"name": 42, "url": "https://a.example.com/"}]);
        let names = extract_callback_names(&callbacks);
        assert_eq!(names, vec!["[0]"]);
    }

    // ── schedule_new_deliveries (unit tests using MockRepo) ───────────────────
    //
    // These tests mock the Repo trait so they run without a database.

    use std::collections::{HashSet, VecDeque};
    use std::sync::Mutex;

    use crate::schema::{
        CallbackTarget, DeadLetterRow, DueDelivery, EventWithDeliveries, ExternalPendingRow,
        PageParams, RawEvent, SweepReport,
    };
    use async_trait::async_trait;
    use chrono::Utc;
    use std::time::Duration;
    use uuid::Uuid;

    type EnsuredCalls = Mutex<Vec<(Uuid, Vec<String>)>>;
    type InvalidCalls = Mutex<Vec<(Uuid, Vec<(String, String)>)>>;
    /// Arguments of one `fetch_unscheduled_events` call: `(after_id, max_id, lookback, limit)`.
    type SweepFetchCalls = Mutex<Vec<(i64, i64, Duration, i64)>>;

    /// A minimal mock Repo that records calls to `ensure_deliveries` and
    /// `create_invalid_deliveries`, and returns pre-loaded events from a queue.
    ///
    /// `fetch_unscheduled_events` mimics the SQL: it returns the pre-loaded events that are
    /// within the id range and lookback window and have no delivery rows, where "has delivery
    /// rows" means pre-seeded via `with_scheduled` or written through this mock.
    struct MockRepo {
        events: Mutex<VecDeque<RawEvent>>,
        ensured: EnsuredCalls,
        invalids: InvalidCalls,
        cursor: Mutex<i64>,
        /// If set, `ensure_deliveries` returns this error once then clears it.
        ensure_error: Mutex<Option<crate::error::Error>>,
        /// If set, `create_invalid_deliveries` returns this error once then clears it.
        invalid_error: Mutex<Option<crate::error::Error>>,
        /// Event ids that already have delivery rows before the test starts.
        scheduled: Mutex<HashSet<Uuid>>,
        /// Every `fetch_unscheduled_events` call, in order.
        sweep_fetches: SweepFetchCalls,
        /// If set, `fetch_unscheduled_events` returns this error once then clears it.
        sweep_error: Mutex<Option<crate::error::Error>>,
    }

    impl MockRepo {
        fn new(events: Vec<RawEvent>, initial_cursor: i64) -> Self {
            Self {
                events: Mutex::new(events.into()),
                ensured: Mutex::new(vec![]),
                invalids: Mutex::new(vec![]),
                cursor: Mutex::new(initial_cursor),
                ensure_error: Mutex::new(None),
                invalid_error: Mutex::new(None),
                scheduled: Mutex::new(HashSet::new()),
                sweep_fetches: Mutex::new(vec![]),
                sweep_error: Mutex::new(None),
            }
        }

        fn with_ensure_error(self, e: crate::error::Error) -> Self {
            *self.ensure_error.lock().unwrap() = Some(e);
            self
        }

        fn with_sweep_error(self, e: crate::error::Error) -> Self {
            *self.sweep_error.lock().unwrap() = Some(e);
            self
        }

        /// Mark events as already having delivery rows (e.g. scheduled by the fast path).
        fn with_scheduled(self, event_ids: &[Uuid]) -> Self {
            self.scheduled.lock().unwrap().extend(event_ids);
            self
        }

        fn has_deliveries(&self, event_id: Uuid) -> bool {
            self.scheduled.lock().unwrap().contains(&event_id)
                || self
                    .ensured
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(id, _)| *id == event_id)
                || self
                    .invalids
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(id, _)| *id == event_id)
        }

        fn sweep_fetch_calls(&self) -> Vec<(i64, i64, Duration, i64)> {
            self.sweep_fetches.lock().unwrap().clone()
        }

        fn with_invalid_error(self, e: crate::error::Error) -> Self {
            *self.invalid_error.lock().unwrap() = Some(e);
            self
        }

        fn simulated_db_error() -> crate::error::Error {
            crate::error::Error::InvalidData("simulated DB failure".into())
        }

        fn ensured_deliveries(&self) -> Vec<(Uuid, Vec<String>)> {
            self.ensured.lock().unwrap().clone()
        }

        fn invalid_deliveries(&self) -> Vec<(Uuid, Vec<(String, String)>)> {
            self.invalids.lock().unwrap().clone()
        }

        /// Flatten all (callback_name, reason) pairs recorded across all calls.
        fn flat_invalids(&self) -> Vec<(Uuid, String, String)> {
            self.invalids
                .lock()
                .unwrap()
                .iter()
                .flat_map(|(eid, entries)| {
                    entries
                        .iter()
                        .map(|(n, r)| (*eid, n.clone(), r.clone()))
                        .collect::<Vec<_>>()
                })
                .collect()
        }
    }

    #[async_trait]
    impl Repo for MockRepo {
        async fn fetch_new_events(
            &self,
            after_id: i64,
            _limit: i64,
        ) -> crate::error::Result<Vec<RawEvent>> {
            let events: Vec<RawEvent> = self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.id > after_id)
                .cloned()
                .collect();
            Ok(events)
        }

        async fn fetch_unscheduled_events(
            &self,
            after_id: i64,
            max_id: i64,
            lookback: Duration,
            limit: i64,
        ) -> crate::error::Result<Vec<RawEvent>> {
            self.sweep_fetches
                .lock()
                .unwrap()
                .push((after_id, max_id, lookback, limit));
            if let Some(e) = self.sweep_error.lock().unwrap().take() {
                return Err(e);
            }
            let window_start = Utc::now() - chrono::Duration::from_std(lookback).unwrap();
            let mut missed: Vec<RawEvent> = self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| {
                    e.id > after_id
                        && e.id <= max_id
                        && e.created_at >= window_start
                        && !self.has_deliveries(e.event_id)
                })
                .cloned()
                .collect();
            missed.sort_by_key(|e| e.id);
            missed.truncate(limit as usize);
            Ok(missed)
        }

        async fn ensure_deliveries(
            &self,
            event_id: Uuid,
            callbacks: &[CallbackTarget],
        ) -> crate::error::Result<()> {
            if let Some(e) = self.ensure_error.lock().unwrap().take() {
                return Err(e);
            }
            let names = callbacks.iter().map(|c| c.name.clone()).collect();
            self.ensured.lock().unwrap().push((event_id, names));
            Ok(())
        }

        async fn create_invalid_delivery(
            &self,
            event_id: Uuid,
            callback_name: &str,
            reason: &str,
        ) -> crate::error::Result<()> {
            self.invalids.lock().unwrap().push((
                event_id,
                vec![(callback_name.to_string(), reason.to_string())],
            ));
            Ok(())
        }

        async fn create_invalid_deliveries(
            &self,
            event_id: Uuid,
            entries: &[(String, String)],
        ) -> crate::error::Result<()> {
            if let Some(e) = self.invalid_error.lock().unwrap().take() {
                return Err(e);
            }
            if !entries.is_empty() {
                self.invalids
                    .lock()
                    .unwrap()
                    .push((event_id, entries.to_vec()));
            }
            Ok(())
        }

        async fn recover_cursor(&self) -> crate::error::Result<i64> {
            Ok(*self.cursor.lock().unwrap())
        }

        // ── unused in scheduler tests ─────────────────────────────────────────

        async fn fetch_due_deliveries(
            &self,
            _batch_size: i64,
        ) -> crate::error::Result<Vec<DueDelivery>> {
            Ok(vec![])
        }

        async fn lock_delivery(
            &self,
            _id: i64,
            _until: chrono::DateTime<Utc>,
        ) -> crate::error::Result<bool> {
            Ok(false)
        }

        async fn mark_dispatched_managed(&self, _id: i64) -> crate::error::Result<()> {
            Ok(())
        }

        async fn mark_dispatched_external(&self, _id: i64) -> crate::error::Result<()> {
            Ok(())
        }

        async fn mark_failure(
            &self,
            _id: i64,
            _error: &str,
            _available_at: chrono::DateTime<Utc>,
            _dead_letter: bool,
        ) -> crate::error::Result<()> {
            Ok(())
        }

        async fn reset_hung_external(
            &self,
            _now: chrono::DateTime<Utc>,
            _max_completion_cycles: i32,
        ) -> crate::error::Result<SweepReport> {
            Ok(SweepReport::default())
        }

        async fn list_dead_letters(
            &self,
            _page: PageParams,
        ) -> crate::error::Result<Vec<DeadLetterRow>> {
            Ok(vec![])
        }

        async fn list_external_pending(
            &self,
            _page: PageParams,
            _older_than: Option<Duration>,
        ) -> crate::error::Result<Vec<ExternalPendingRow>> {
            Ok(vec![])
        }

        async fn retry_delivery(
            &self,
            _id: i64,
        ) -> crate::error::Result<crate::schema::RetryOutcome> {
            Ok(crate::schema::RetryOutcome::NotFound)
        }

        async fn complete_delivery(&self, _id: i64) -> crate::error::Result<bool> {
            Ok(false)
        }

        async fn abandon_delivery(&self, _id: i64) -> crate::error::Result<bool> {
            Ok(false)
        }

        async fn fetch_event_with_deliveries(
            &self,
            event_id: Uuid,
        ) -> crate::error::Result<EventWithDeliveries> {
            Err(crate::error::Error::InvalidData(format!(
                "event {event_id} not found"
            )))
        }

        async fn ping(&self) -> crate::error::Result<()> {
            Ok(())
        }

        async fn fetch_stats(&self) -> crate::error::Result<crate::schema::Stats> {
            Ok(crate::schema::Stats {
                events_total: 0,
                deliveries_pending: 0,
                deliveries_external_pending: 0,
                deliveries_dead_lettered: 0,
                oldest_pending_age_seconds: None,
                callbacks: std::collections::HashMap::new(),
            })
        }

        async fn sample_external_pending_ages(
            &self,
            _sample_size: i64,
        ) -> crate::error::Result<Vec<(String, f64)>> {
            Ok(Vec::new())
        }

        async fn delete_terminal_events(
            &self,
            _dead_letter_cutoff: chrono::DateTime<Utc>,
            _processed_cutoff: chrono::DateTime<Utc>,
            _batch_limit: i64,
        ) -> crate::error::Result<crate::schema::RetentionDeleted> {
            Ok(crate::schema::RetentionDeleted::default())
        }

        async fn oldest_terminal_event_age_seconds(
            &self,
            _dead_letter_cutoff: chrono::DateTime<Utc>,
            _processed_cutoff: chrono::DateTime<Utc>,
        ) -> crate::error::Result<Option<f64>> {
            Ok(None)
        }
    }

    fn make_event(id: i64, callbacks: serde_json::Value, payload_bytes: i64) -> RawEvent {
        RawEvent {
            id,
            event_id: Uuid::new_v4(),
            kind: "test.event@v1".to_string(),
            aggregate_type: "test".to_string(),
            aggregate_id: Uuid::new_v4(),
            payload: json!({"test": "data"}),
            metadata: json!({}),
            callbacks,
            actor_id: None,
            correlation_id: None,
            causation_id: None,
            created_at: Utc::now(),
            payload_size_bytes: payload_bytes,
        }
    }

    fn config() -> DispatchConfig {
        DispatchConfig {
            allow_unsigned_callbacks: true,
            allow_private_ip_targets: true,
            ..Default::default()
        }
    }

    // ── Happy-path: valid callbacks are expanded into delivery rows ───────────

    #[tokio::test]
    async fn valid_callbacks_are_scheduled() {
        let event_id = Uuid::new_v4();
        let event = RawEvent {
            id: 1,
            event_id,
            kind: "test@v1".to_string(),
            aggregate_type: "order".to_string(),
            aggregate_id: Uuid::new_v4(),
            payload: json!({}),
            metadata: json!({}),
            callbacks: json!([
                {"name": "notify", "url": "https://example.com/hook"},
                {"name": "log_cb", "url": "https://log.example.com/hook"}
            ]),
            actor_id: None,
            correlation_id: None,
            causation_id: None,
            created_at: Utc::now(),
            payload_size_bytes: 10,
        };

        let repo = MockRepo::new(vec![event], 0);
        let new_cursor = schedule_new_deliveries(&repo, &config(), 0).await.unwrap();

        assert_eq!(new_cursor, 1);
        let ensured = repo.ensured_deliveries();
        assert_eq!(ensured.len(), 1);
        assert_eq!(ensured[0].0, event_id);
        let mut names = ensured[0].1.clone();
        names.sort();
        assert_eq!(names, vec!["log_cb", "notify"]);
        assert!(repo.invalid_deliveries().is_empty());
    }

    // ── Cursor advances correctly ─────────────────────────────────────────────

    #[tokio::test]
    async fn cursor_advances_to_last_event_id() {
        let events = vec![
            make_event(
                10,
                json!([{"name": "abc", "url": "https://a.example.com/"}]),
                10,
            ),
            make_event(
                20,
                json!([{"name": "def", "url": "https://b.example.com/"}]),
                10,
            ),
        ];
        let repo = MockRepo::new(events, 0);
        let new_cursor = schedule_new_deliveries(&repo, &config(), 0).await.unwrap();
        assert_eq!(new_cursor, 20);
    }

    #[tokio::test]
    async fn no_new_events_returns_same_cursor() {
        let repo = MockRepo::new(vec![], 5);
        let new_cursor = schedule_new_deliveries(&repo, &config(), 5).await.unwrap();
        assert_eq!(new_cursor, 5);
    }

    // ── Payload-size guard ────────────────────────────────────────────────────

    #[tokio::test]
    async fn oversized_payload_dead_letters_all_callbacks() {
        let event = make_event(
            1,
            json!([
                {"name": "notify", "url": "https://a.example.com/"},
                {"name": "log_cb", "url": "https://b.example.com/"}
            ]),
            2_000_000, // 2 MB > 1 MB limit
        );
        let event_id = event.event_id;

        let repo = MockRepo::new(vec![event], 0);
        let new_cursor = schedule_new_deliveries(&repo, &config(), 0).await.unwrap();

        // Cursor still advances past the oversized event.
        assert_eq!(new_cursor, 1);

        // No valid deliveries created.
        assert!(repo.ensured_deliveries().is_empty());

        // Both callbacks dead-lettered with the source_payload_too_large prefix.
        let invalids = repo.flat_invalids();
        assert_eq!(invalids.len(), 2, "expected 2 dead-lettered callbacks");
        for (eid, _name, reason) in &invalids {
            assert_eq!(*eid, event_id);
            assert!(
                reason.starts_with("source_payload_too_large:"),
                "got: {reason}"
            );
        }
        let mut names: Vec<_> = invalids.iter().map(|(_, n, _)| n.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["log_cb", "notify"]);
    }

    // ── Invalid callbacks dead-lettered at schedule time ─────────────────────

    #[tokio::test]
    async fn invalid_callback_is_dead_lettered() {
        let cfg = DispatchConfig::default(); // allow_unsigned_callbacks = false
        let event_id = Uuid::new_v4();
        let event = RawEvent {
            id: 1,
            event_id,
            kind: "test@v1".to_string(),
            aggregate_type: "order".to_string(),
            aggregate_id: Uuid::new_v4(),
            payload: json!({}),
            metadata: json!({}),
            // Missing required signing_key_id — structurally invalid with default config.
            callbacks: json!([{"name": "bad", "url": "https://a.example.com/"}]),
            actor_id: None,
            correlation_id: None,
            causation_id: None,
            created_at: Utc::now(),
            payload_size_bytes: 10,
        };

        let repo = MockRepo::new(vec![event], 0);
        let new_cursor = schedule_new_deliveries(&repo, &cfg, 0).await.unwrap();

        assert_eq!(new_cursor, 1);
        assert!(repo.ensured_deliveries().is_empty());
        let invalids = repo.flat_invalids();
        assert_eq!(invalids.len(), 1);
        assert_eq!(invalids[0].0, event_id);
        assert_eq!(invalids[0].1, "bad");
        assert!(invalids[0].2.starts_with("invalid_callback:"));
    }

    // ── Mixed valid and invalid callbacks in the same event ───────────────────

    #[tokio::test]
    async fn mixed_callbacks_split_correctly() {
        let event_id = Uuid::new_v4();
        let event = RawEvent {
            id: 1,
            event_id,
            kind: "test@v1".to_string(),
            aggregate_type: "order".to_string(),
            aggregate_id: Uuid::new_v4(),
            payload: json!({}),
            metadata: json!({}),
            callbacks: json!([
                {"name": "good", "url": "https://example.com/hook"},
                {"name": "1bad", "url": "https://example.com/other"}  // invalid name
            ]),
            actor_id: None,
            correlation_id: None,
            causation_id: None,
            created_at: Utc::now(),
            payload_size_bytes: 10,
        };

        let repo = MockRepo::new(vec![event], 0);
        let new_cursor = schedule_new_deliveries(&repo, &config(), 0).await.unwrap();

        assert_eq!(new_cursor, 1);
        let ensured = repo.ensured_deliveries();
        assert_eq!(ensured.len(), 1);
        assert_eq!(ensured[0].1, vec!["good"]);
        let invalids = repo.flat_invalids();
        assert_eq!(invalids.len(), 1);
        assert!(invalids[0].2.starts_with("invalid_callback:"));
    }

    // ── Poison-pill: non-array JSONB is dead-lettered under `<root>` ─────────

    #[tokio::test]
    async fn non_array_callbacks_is_dead_lettered_under_root() {
        // `parse_callbacks` returns only a "<root>" invalid entry for non-array JSONB.
        // The scheduler dead-letters it under `<root>` so the event gets a delivery row.
        let event = make_event(1, json!({"not": "an_array"}), 10);

        let event_id = event.event_id;
        let repo = MockRepo::new(vec![event], 0);
        let new_cursor = schedule_new_deliveries(&repo, &config(), 0).await.unwrap();

        // Cursor still advances.
        assert_eq!(new_cursor, 1);
        assert!(repo.ensured_deliveries().is_empty());
        let invalids = repo.invalid_deliveries();
        assert_eq!(invalids.len(), 1);
        assert_eq!(invalids[0].0, event_id);
        assert_eq!(
            invalids[0].1,
            vec![(
                "<root>".to_owned(),
                "invalid_callback: callbacks JSONB is not an array".to_owned()
            )]
        );
    }

    // ── Cursor does not go backwards ─────────────────────────────────────────

    #[tokio::test]
    async fn events_before_cursor_are_not_returned() {
        let events = vec![
            make_event(
                3,
                json!([{"name": "abc", "url": "https://a.example.com/"}]),
                10,
            ),
            make_event(
                7,
                json!([{"name": "def", "url": "https://b.example.com/"}]),
                10,
            ),
        ];
        let repo = MockRepo::new(events, 0);

        // Call with cursor=5 — only event id=7 should be returned.
        let new_cursor = schedule_new_deliveries(&repo, &config(), 5).await.unwrap();
        assert_eq!(new_cursor, 7);
        let ensured = repo.ensured_deliveries();
        assert_eq!(ensured.len(), 1);
        assert_eq!(ensured[0].1, vec!["def"]);
    }

    // ── Finding 6: cursor does NOT advance past DB write failures ─────────────

    #[tokio::test]
    async fn db_error_on_ensure_deliveries_stops_cursor_advance() {
        // Two events: id=1 (will fail DB write), id=2 (should never be reached).
        let events = vec![
            make_event(
                1,
                json!([{"name": "notify", "url": "https://a.example.com/"}]),
                10,
            ),
            make_event(
                2,
                json!([{"name": "notify", "url": "https://b.example.com/"}]),
                10,
            ),
        ];
        let repo = MockRepo::new(events, 0).with_ensure_error(MockRepo::simulated_db_error());

        let result = schedule_new_deliveries(&repo, &config(), 0).await;

        // Must propagate the error.
        assert!(result.is_err());
        // The cursor must NOT have advanced (stays at 0).
        // Nothing was recorded since ensure_deliveries failed before we could push.
        assert!(repo.ensured_deliveries().is_empty());
    }

    #[tokio::test]
    async fn db_error_on_create_invalid_deliveries_stops_cursor_advance() {
        let cfg = DispatchConfig::default(); // allow_unsigned_callbacks = false
        let event = make_event(
            1,
            json!([{"name": "bad", "url": "https://a.example.com/"}]),
            10,
        );
        let repo = MockRepo::new(vec![event], 0).with_invalid_error(MockRepo::simulated_db_error());

        let result = schedule_new_deliveries(&repo, &cfg, 0).await;

        // Must propagate the error.
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn db_error_on_oversized_payload_stops_cursor_advance() {
        let event = make_event(
            1,
            json!([{"name": "a", "url": "https://a.example.com/"}]),
            2_000_000,
        );
        let repo = MockRepo::new(vec![event], 0).with_invalid_error(MockRepo::simulated_db_error());

        let result = schedule_new_deliveries(&repo, &config(), 0).await;

        assert!(result.is_err());
    }

    // ── Finding 7: batch dead-lettering uses create_invalid_deliveries ────────

    #[tokio::test]
    async fn oversized_payload_uses_single_batch_call() {
        let event = make_event(
            1,
            json!([
                {"name": "a", "url": "https://a.example.com/"},
                {"name": "b", "url": "https://b.example.com/"},
                {"name": "c", "url": "https://c.example.com/"}
            ]),
            2_000_000,
        );
        let repo = MockRepo::new(vec![event], 0);
        schedule_new_deliveries(&repo, &config(), 0).await.unwrap();

        // All 3 callbacks should arrive in a single create_invalid_deliveries call.
        let invalids = repo.invalid_deliveries();
        assert_eq!(invalids.len(), 1, "expected exactly one batched call");
        assert_eq!(invalids[0].1.len(), 3);
    }

    // ── Finding 8: too-many-callbacks dead-letters each entry ─────────────────

    #[tokio::test]
    async fn too_many_callbacks_dead_letters_all_entries() {
        let cfg = DispatchConfig {
            max_callbacks_per_event: 1,
            allow_unsigned_callbacks: true,
            allow_private_ip_targets: true,
            ..Default::default()
        };
        let event = make_event(
            1,
            json!([
                {"name": "first",  "url": "https://a.example.com/"},
                {"name": "second", "url": "https://b.example.com/"}
            ]),
            10,
        );
        let event_id = event.event_id;
        let repo = MockRepo::new(vec![event], 0);
        let new_cursor = schedule_new_deliveries(&repo, &cfg, 0).await.unwrap();

        assert_eq!(new_cursor, 1);
        assert!(repo.ensured_deliveries().is_empty());

        let invalids = repo.flat_invalids();
        assert_eq!(invalids.len(), 2, "expected 2 dead-lettered callbacks");
        for (eid, _, reason) in &invalids {
            assert_eq!(*eid, event_id);
            assert!(
                reason.contains("too many callbacks"),
                "expected too-many-callbacks reason, got: {reason}"
            );
        }
        let mut names: Vec<_> = invalids.iter().map(|(_, n, _)| n.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["first", "second"]);
    }

    // ── Lookback sweep: schedule_missed_events ────────────────────────────────

    fn valid_callbacks() -> serde_json::Value {
        json!([{"name": "abc", "url": "https://a.example.com/"}])
    }

    #[tokio::test]
    async fn schedule_missed_events_schedules_event_behind_cursor() {
        // Event 5 committed after the cursor had already advanced to event 10.
        let missed = make_event(5, valid_callbacks(), 10);
        let passed = make_event(10, valid_callbacks(), 10);
        let (missed_id, passed_id) = (missed.event_id, passed.event_id);
        let repo = MockRepo::new(vec![missed, passed], 10).with_scheduled(&[passed_id]);

        let scheduled = schedule_missed_events(&repo, &config(), 10).await.unwrap();

        assert_eq!(scheduled, 1);
        let ensured = repo.ensured_deliveries();
        assert_eq!(ensured.len(), 1, "only the missed event is scheduled");
        assert_eq!(ensured[0].0, missed_id);
        assert_eq!(ensured[0].1, vec!["abc"]);
    }

    #[tokio::test]
    async fn schedule_missed_events_ignores_events_beyond_cursor() {
        // Event 20 is past the cursor: it belongs to the fast path, not the sweep.
        let missed = make_event(5, valid_callbacks(), 10);
        let beyond = make_event(20, valid_callbacks(), 10);
        let missed_id = missed.event_id;
        let repo = MockRepo::new(vec![missed, beyond], 10);

        let scheduled = schedule_missed_events(&repo, &config(), 10).await.unwrap();

        assert_eq!(scheduled, 1);
        let ensured = repo.ensured_deliveries();
        assert_eq!(ensured.len(), 1);
        assert_eq!(ensured[0].0, missed_id);
    }

    #[tokio::test]
    async fn schedule_missed_events_does_nothing_when_disabled() {
        let cfg = DispatchConfig {
            schedule_lookback: Duration::ZERO,
            ..config()
        };
        let repo = MockRepo::new(vec![make_event(5, valid_callbacks(), 10)], 10);

        let scheduled = schedule_missed_events(&repo, &cfg, 10).await.unwrap();

        assert_eq!(scheduled, 0);
        assert!(repo.ensured_deliveries().is_empty());
        assert!(
            repo.sweep_fetch_calls().is_empty(),
            "a disabled sweep must not query the database"
        );
    }

    #[tokio::test]
    async fn schedule_missed_events_is_idempotent_on_second_run() {
        let repo = MockRepo::new(vec![make_event(5, valid_callbacks(), 10)], 10);

        assert_eq!(
            schedule_missed_events(&repo, &config(), 10).await.unwrap(),
            1
        );
        assert_eq!(
            schedule_missed_events(&repo, &config(), 10).await.unwrap(),
            0,
            "an event with delivery rows is no longer missed"
        );
        assert_eq!(repo.ensured_deliveries().len(), 1);
    }

    #[tokio::test]
    async fn schedule_missed_events_passes_cursor_lookback_and_batch_size_to_repo() {
        let cfg = DispatchConfig {
            schedule_lookback: Duration::from_secs(123),
            schedule_batch_size: 7,
            ..config()
        };
        let repo = MockRepo::new(vec![], 0);

        schedule_missed_events(&repo, &cfg, 42).await.unwrap();

        assert_eq!(
            repo.sweep_fetch_calls(),
            vec![(0, 42, Duration::from_secs(123), 7)]
        );
    }

    #[tokio::test]
    async fn schedule_missed_events_paginates_by_keyset_and_stops_at_short_page() {
        let cfg = DispatchConfig {
            schedule_batch_size: 2,
            ..config()
        };
        let events = (1..=5)
            .map(|id| make_event(id, valid_callbacks(), 10))
            .collect();
        let repo = MockRepo::new(events, 5);

        let scheduled = schedule_missed_events(&repo, &cfg, 5).await.unwrap();

        assert_eq!(scheduled, 5);
        let lookback = cfg.schedule_lookback;
        assert_eq!(
            repo.sweep_fetch_calls(),
            vec![
                (0, 5, lookback, 2),
                (2, 5, lookback, 2),
                (4, 5, lookback, 2)
            ],
            "after_id must advance to the last id of each full page; the 1-row page ends the sweep"
        );
    }

    #[tokio::test]
    async fn schedule_missed_events_caps_batches_per_sweep() {
        let cfg = DispatchConfig {
            schedule_batch_size: 1,
            ..config()
        };
        let events = (1..=10)
            .map(|id| make_event(id, valid_callbacks(), 10))
            .collect();
        let repo = MockRepo::new(events, 10);

        let per_sweep = MAX_LOOKBACK_BATCHES_PER_SWEEP as u64;
        let first = schedule_missed_events(&repo, &cfg, 10).await.unwrap();
        assert_eq!(first, per_sweep, "one sweep is capped at a few batches");
        assert_eq!(repo.sweep_fetch_calls().len(), per_sweep as usize);

        // The backlog drains over successive sweeps: 10 events = 4 + 4 + 2.
        let second = schedule_missed_events(&repo, &cfg, 10).await.unwrap();
        let third = schedule_missed_events(&repo, &cfg, 10).await.unwrap();
        assert_eq!((second, third), (per_sweep, 10 - 2 * per_sweep));
        assert_eq!(repo.ensured_deliveries().len(), 10);
    }

    #[tokio::test]
    async fn schedule_missed_events_uses_the_same_per_event_path_as_the_fast_path() {
        let events = vec![
            make_event(1, valid_callbacks(), 10),
            // Oversized payload: every callback dead-lettered.
            make_event(
                2,
                json!([{"name": "big", "url": "https://a.example.com/"}]),
                2_000_000,
            ),
            // Non-object element: dead-lettered as an invalid callback.
            make_event(3, json!(["not_an_object"]), 10),
            // Mixed valid + invalid in one event.
            make_event(
                4,
                json!([
                    {"name": "good", "url": "https://example.com/hook"},
                    {"name": "1bad", "url": "https://example.com/other"}
                ]),
                10,
            ),
        ];

        let fast = MockRepo::new(events.clone(), 0);
        let new_cursor = schedule_new_deliveries(&fast, &config(), 0).await.unwrap();
        assert_eq!(new_cursor, 4);

        let sweep = MockRepo::new(events, 4);
        let scheduled = schedule_missed_events(&sweep, &config(), 4).await.unwrap();
        assert_eq!(scheduled, 4);

        assert_eq!(sweep.ensured_deliveries(), fast.ensured_deliveries());
        assert_eq!(sweep.invalid_deliveries(), fast.invalid_deliveries());
    }

    #[tokio::test]
    async fn schedule_missed_events_propagates_db_error_without_counting() {
        let repo = MockRepo::new(vec![make_event(5, valid_callbacks(), 10)], 10)
            .with_ensure_error(MockRepo::simulated_db_error());

        let result = schedule_missed_events(&repo, &config(), 10).await;

        assert!(result.is_err());
        assert!(repo.ensured_deliveries().is_empty());
    }

    #[tokio::test]
    async fn schedule_missed_events_propagates_fetch_error() {
        let repo = MockRepo::new(vec![], 10).with_sweep_error(MockRepo::simulated_db_error());

        assert!(schedule_missed_events(&repo, &config(), 10).await.is_err());
    }

    #[tokio::test]
    async fn schedule_missed_events_counts_poison_pill_as_dead_lettered_once() {
        // Non-array callbacks are dead-lettered under `<root>`: the event now has a delivery
        // row, counts as scheduled, and a second sweep does not pick it up again.
        let repo = MockRepo::new(vec![make_event(5, json!({"not": "an_array"}), 10)], 10);

        let scheduled = schedule_missed_events(&repo, &config(), 10).await.unwrap();

        assert_eq!(scheduled, 1);
        assert!(repo.ensured_deliveries().is_empty());
        assert_eq!(repo.invalid_deliveries().len(), 1);

        let again = schedule_missed_events(&repo, &config(), 10).await.unwrap();
        assert_eq!(again, 0, "a dead-lettered poison pill is not reprocessed");
        assert_eq!(repo.invalid_deliveries().len(), 1);
    }

    #[tokio::test]
    async fn schedule_missed_events_dead_letters_a_full_batch_of_poison_pills_and_proceeds() {
        // Ids 1 and 2 are poison pills that fill the first page exactly; they are
        // dead-lettered under `<root>` and id 3 on the next page must still be reached.
        let cfg = DispatchConfig {
            schedule_batch_size: 2,
            ..config()
        };
        let good = make_event(3, valid_callbacks(), 10);
        let good_id = good.event_id;
        let events = vec![
            make_event(1, json!({"not": "an_array"}), 10),
            make_event(2, json!({"not": "an_array"}), 10),
            good,
        ];
        let repo = MockRepo::new(events, 3);

        let scheduled = schedule_missed_events(&repo, &cfg, 3).await.unwrap();

        assert_eq!(scheduled, 3, "poison pills and the valid event all count");
        let ensured = repo.ensured_deliveries();
        assert_eq!(ensured.len(), 1);
        assert_eq!(ensured[0].0, good_id);
        let invalids = repo.invalid_deliveries();
        assert_eq!(invalids.len(), 2, "both poison pills are dead-lettered");
        assert!(invalids.iter().all(|(_, e)| e[0].0 == "<root>"));
        let lookback = cfg.schedule_lookback;
        assert_eq!(
            repo.sweep_fetch_calls(),
            vec![(0, 3, lookback, 2), (2, 3, lookback, 2)],
            "after_id must advance past each full page so the next page is reached"
        );
    }

    #[tokio::test]
    async fn schedule_missed_events_retries_event_that_failed_mid_batch_on_next_sweep() {
        // Event 4 schedules fine; event 5 (oversized) fails on create_invalid_deliveries.
        let ok = make_event(4, valid_callbacks(), 10);
        let big = make_event(
            5,
            json!([{"name": "big", "url": "https://a.example.com/"}]),
            2_000_000,
        );
        let (ok_id, big_id) = (ok.event_id, big.event_id);
        let repo =
            MockRepo::new(vec![ok, big], 10).with_invalid_error(MockRepo::simulated_db_error());

        let first = schedule_missed_events(&repo, &config(), 10).await;
        assert!(first.is_err(), "a dead-letter write failure must propagate");
        let ensured = repo.ensured_deliveries();
        assert_eq!(ensured.len(), 1);
        assert_eq!(
            ensured[0].0, ok_id,
            "events before the failure keep their rows"
        );
        assert!(repo.invalid_deliveries().is_empty());

        let second = schedule_missed_events(&repo, &config(), 10).await.unwrap();
        assert_eq!(second, 1);
        assert_eq!(repo.ensured_deliveries().len(), 1);
        let invalids = repo.invalid_deliveries();
        assert_eq!(invalids.len(), 1);
        assert_eq!(invalids[0].0, big_id);
    }

    #[tokio::test]
    async fn schedule_missed_events_counts_array_level_rejection_as_scheduled() {
        let cfg = DispatchConfig {
            max_callbacks_per_event: 1,
            ..config()
        };
        let event = make_event(
            5,
            json!([
                {"name": "first",  "url": "https://a.example.com/"},
                {"name": "second", "url": "https://b.example.com/"}
            ]),
            10,
        );
        let event_id = event.event_id;
        let repo = MockRepo::new(vec![event], 10);

        let scheduled = schedule_missed_events(&repo, &cfg, 10).await.unwrap();

        assert_eq!(scheduled, 1, "dead-lettered rows count as scheduled");
        assert!(repo.ensured_deliveries().is_empty());
        let invalids = repo.flat_invalids();
        assert_eq!(invalids.len(), 2);
        assert!(invalids.iter().all(|(eid, _, _)| *eid == event_id));
        assert_eq!(
            schedule_missed_events(&repo, &cfg, 10).await.unwrap(),
            0,
            "the event now has delivery rows and is no longer missed"
        );
    }

    #[tokio::test]
    async fn run_lookback_sweep_reports_backlog_only_when_capped_on_a_full_page() {
        let cfg = DispatchConfig {
            schedule_batch_size: 1,
            ..config()
        };
        let events = (1..=5)
            .map(|id| make_event(id, valid_callbacks(), 10))
            .collect();
        let repo = MockRepo::new(events, 5);

        assert_eq!(
            run_lookback_sweep(&repo, &cfg, 5).await,
            Some(true),
            "capped: backlog remains"
        );
        assert_eq!(
            run_lookback_sweep(&repo, &cfg, 5).await,
            Some(false),
            "drained"
        );
    }

    // ── Lookback sweep: loop helper and fast-path isolation ───────────────────

    #[tokio::test]
    async fn run_lookback_sweep_schedules_missed_events() {
        let missed = make_event(5, valid_callbacks(), 10);
        let missed_id = missed.event_id;
        let repo = MockRepo::new(vec![missed], 10);

        run_lookback_sweep(&repo, &config(), 10).await;

        assert_eq!(repo.ensured_deliveries()[0].0, missed_id);
    }

    #[tokio::test]
    async fn run_lookback_sweep_swallows_repo_errors() {
        // The loop must survive a failing sweep: the error is logged and metered, not returned.
        let repo = MockRepo::new(vec![], 10).with_sweep_error(MockRepo::simulated_db_error());

        assert_eq!(run_lookback_sweep(&repo, &config(), 10).await, None);

        assert_eq!(repo.sweep_fetch_calls().len(), 1);
    }

    #[tokio::test]
    async fn schedule_new_deliveries_never_runs_the_lookback_sweep() {
        // The fast path is unchanged: same cursor, same rows, and no sweep query.
        let events = vec![
            make_event(1, valid_callbacks(), 10),
            make_event(
                2,
                json!([{"name": "big", "url": "https://a.example.com/"}]),
                2_000_000,
            ),
            make_event(3, json!(["not_an_object"]), 10),
        ];
        let repo = MockRepo::new(events, 0);

        let new_cursor = schedule_new_deliveries(&repo, &config(), 0).await.unwrap();

        assert_eq!(new_cursor, 3);
        assert_eq!(repo.ensured_deliveries().len(), 1);
        assert_eq!(repo.flat_invalids().len(), 2);
        assert!(repo.sweep_fetch_calls().is_empty());
    }
}
