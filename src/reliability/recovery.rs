//! Recovery orchestration and the shared per-message processing protocol.
//!
//! The building blocks live in sibling files:
//!
//! * `types.rs`       - errors, `ClaimedEntry`, `RecoveryStats`, `MessageHandler`
//! * `config.rs`      - `RecoveryConfig` and its validation
//! * `parser.rs`      - converting raw Redis replies into Rust types
//! * `idempotency.rs` - distributed lock, in-flight and done markers
//! * `retry.rs`       - atomic move of a poisoned message to the DLQ
//!
//! `handle_one_entry` is used by BOTH the normal consumer and recovery, so every
//! message goes through the same protocol:
//! claim (lock + idempotency) -> handler with timeout -> finish (mark done +
//! XACK + release), or retry / DLQ and release on failure.

use futures::stream::{self, StreamExt};
use redis::aio::MultiplexedConnection;
use redis::{Client, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::{Instant, interval_at, timeout};
use uuid::Uuid;

// Re-exports keep the old import paths working
// (tests use valkey_flow::reliability::recovery::{...}).
pub use super::config::RecoveryConfig;
pub use super::types::{ClaimResult, ClaimedEntry, MessageHandler, RecoveryError, RecoveryStats};

use super::idempotency::{Claim, MessageKeys, claim, finish, release, renew};
use super::parser::{entry_id, parse_claimed_entry, value_to_array, value_to_string, value_to_u64};
use super::retry::{move_to_dlq, quarantine};
use crate::telemetry;

// ============================================================
// Delivery counts via XPENDING pipeline
// ============================================================

/// Reads the delivery count of each message with one XPENDING per ID, all sent
/// in a single pipeline.
///
/// Messages that are no longer pending are absent from the returned map.
async fn fetch_delivery_counts(
    con: &mut MultiplexedConnection,
    stream: &str,
    group: &str,
    ids: &[String],
) -> Result<HashMap<String, u64>, RecoveryError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut pipe = redis::pipe();

    for id in ids {
        pipe.cmd("XPENDING")
            .arg(stream)
            .arg(group)
            .arg(id)
            .arg(id)
            .arg(1);
    }

    let replies: Vec<Value> = pipe.query_async(con).await?;

    // Checked because `zip` would silently drop entries otherwise.
    if replies.len() != ids.len() {
        return Err(RecoveryError::Protocol(
            "XPENDING pipeline returned an unexpected number of replies".into(),
        ));
    }

    let mut counts = HashMap::with_capacity(ids.len());

    for (id, reply) in ids.iter().zip(replies.iter()) {
        let entries = value_to_array(reply)?;

        // The message may have been ACKed concurrently.
        let Some(entry) = entries.first() else {
            continue;
        };

        let parts = value_to_array(entry)?;

        if parts.len() < 4 {
            return Err(RecoveryError::Protocol(format!(
                "Invalid XPENDING entry for message {id}"
            )));
        }

        // [message_id, consumer, idle_time, delivery_count]
        counts.insert(id.clone(), value_to_u64(&parts[3])?);
    }

    Ok(counts)
}

// ============================================================
// XAUTOCLAIM
// ============================================================

/// Takes over pending messages that have been idle for at least `min_idle_ms`.
///
/// Ownership moves to `consumer_name`; nothing is ACKed. Returns at most
/// `max_claim` entries, each with its real delivery count.
pub async fn claim_stale(
    client: &Client,
    stream_name: &str,
    group_name: &str,
    consumer_name: &str,
    min_idle_ms: u64,
    max_claim: usize,
) -> Result<ClaimResult, RecoveryError> {
    if max_claim == 0 {
        return Ok(ClaimResult::default());
    }

    let mut con = client.get_multiplexed_async_connection().await?;

    // XAUTOCLAIM scans the pending list with a cursor, starting at "0-0".
    let mut cursor = "0-0".to_string();
    let mut result = ClaimResult::default();

    loop {
        let remaining = max_claim - result.entries.len();

        if remaining == 0 {
            break;
        }

        let reply: Value = redis::cmd("XAUTOCLAIM")
            .arg(stream_name)
            .arg(group_name)
            .arg(consumer_name)
            .arg(min_idle_ms)
            .arg(&cursor)
            .arg("COUNT")
            .arg(remaining)
            .query_async(&mut con)
            .await?;

        let parts = value_to_array(&reply)?;

        if parts.len() < 2 {
            return Err(RecoveryError::Protocol(
                "Invalid XAUTOCLAIM response".into(),
            ));
        }

        // Reply: [next_cursor, [entries...], [deleted_ids...]]
        cursor = value_to_string(&parts[0])?;

        for entry in value_to_array(&parts[1])? {
            if result.entries.len() >= max_claim {
                break;
            }

            // An unparsable entry must not stop the run, and must not be retried
            // either: `reclaim_and_process` quarantines it.
            match parse_claimed_entry(entry) {
                Ok(parsed) => result.entries.push(parsed),
                Err(error) => match entry_id(entry) {
                    Some(id) => result.unparsable.push((id, error.to_string())),
                    None => tracing::error!(
                        error = %error,
                        "Skipping unparsable XAUTOCLAIM entry without a readable ID"
                    ),
                },
            }
        }

        // Redis 7+ may return pending IDs whose stream entries were deleted.
        if let Some(deleted_section) = parts.get(2) {
            for id in value_to_array(deleted_section)? {
                result.deleted_ids.push(value_to_string(id)?);
            }
        }

        // "0-0" means the whole pending list has been scanned.
        if cursor == "0-0" {
            break;
        }
    }

    let ids: Vec<String> = result.entries.iter().map(|e| e.id.clone()).collect();
    let counts = fetch_delivery_counts(&mut con, stream_name, group_name, &ids).await?;

    // Entries missing from XPENDING were ACKed concurrently.
    let claimed = std::mem::take(&mut result.entries);

    for mut entry in claimed {
        match counts.get(&entry.id) {
            Some(count) => {
                entry.delivery_count = *count;
                result.entries.push(entry);
            }
            None => result.vanished_ids.push(entry.id),
        }
    }

    tracing::info!(
        consumer = consumer_name,
        entries = result.entries.len(),
        deleted = result.deleted_ids.len(),
        vanished = result.vanished_ids.len(),
        unparsable = result.unparsable.len(),
        "XAUTOCLAIM completed"
    );

    Ok(result)
}

// ============================================================
// Per-entry processing
// ============================================================

/// Runs the handler for a message we own.
///
/// Returns `true` if the ownership keys were already removed by `finish`.
async fn process_entry<H: MessageHandler>(
    con: &mut MultiplexedConnection,
    config: &RecoveryConfig,
    handler: &H,
    keys: &MessageKeys<'_>,
    entry: &ClaimedEntry,
    ownership_token: &str,
    stats: &mut RecoveryStats,
) -> Result<bool, RecoveryError> {
    // A timeout is treated exactly like a handler error, so a handler that
    // always hangs still reaches the DLQ after `max_deliveries`.
    let started = std::time::Instant::now();
    // Run the handler and renew the lease while it works.
    let work = timeout(
        Duration::from_secs(config.handler_timeout_secs),
        handler.handle(entry),
    );
    tokio::pin!(work);

    let lease = Duration::from_millis(config.lock_ttl_ms);
    let period = (lease / 3).max(Duration::from_millis(1));
    let mut beat_con = con.clone();

    // A separate future, so a slow `renew` never stops the handler from being
    // polled. It completes only when ownership can no longer be trusted.
    let lease_lost = async {
        let mut heartbeat = interval_at(Instant::now() + period, period);
        let mut renewed_at = Instant::now();

        loop {
            heartbeat.tick().await;
            let sent_at = Instant::now();
            let renewal = renew(&mut beat_con, keys, ownership_token, config.lock_ttl_ms);

            match timeout(period, renewal).await {
                Ok(Ok(true)) => {
                    renewed_at = sent_at;
                    continue;
                }
                Ok(Ok(false)) => return,
                Ok(Err(error)) => {
                    tracing::warn!(id = %entry.id, error = %error, "Lease renewal failed");
                }
                Err(_) => tracing::warn!(id = %entry.id, "Lease renewal timed out"),
            }

            // Give up once the lease may expire before the next attempt.
            if renewed_at.elapsed() + period >= lease {
                return;
            }
        }
    };

    let finished = tokio::select! {
        result = &mut work => result,
        () = lease_lost => {
            // Returning drops the handler future, which cancels it.
            metrics::counter!("valkey_flow_ownership_lost_total").increment(1);
            tracing::warn!(id = %entry.id, "Ownership lost; handler cancelled");

            return Ok(false);
        }
    };

    let outcome: Result<(), String> = match finished {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => {
            stats.timed_out += 1;

            Err(format!(
                "handler timed out after {}s",
                config.handler_timeout_secs
            ))
        }
    };

    metrics::histogram!("valkey_flow_handler_seconds").record(started.elapsed().as_secs_f64());

    match outcome {
        Ok(()) => match finish(con, keys, ownership_token, config.done_ttl_ms).await? {
            Some(acked) => {
                stats.processed += 1;

                if acked > 0 {
                    stats.acked += 1;
                }

                tracing::info!(id = %entry.id, "Message processed and ACKed");

                Ok(true)
            }

            // The marker expired while the handler ran. Do not commit.
            None => {
                stats.succeeded_but_ownership_lost += 1;

                tracing::warn!(
                    id = %entry.id,
                    "Handler succeeded but ownership was lost; left pending"
                );

                Ok(false)
            }
        },

        Err(error_message) => {
            stats.failed += 1;

            tracing::warn!(
                id = %entry.id,
                error = %error_message,
                deliveries = entry.delivery_count,
                "Message handling failed"
            );

            if entry.delivery_count >= config.max_deliveries {
                // We keep ownership while moving the message.
                let acked = move_to_dlq(
                    con,
                    keys,
                    ownership_token,
                    &config.dlq_stream,
                    entry,
                    &error_message,
                    config.dlq_dedupe_ttl_ms,
                )
                .await
                .inspect_err(|_| {
                    metrics::counter!("valkey_flow_dlq_errors_total").increment(1);
                })?;

                if acked {
                    stats.moved_to_dlq += 1;
                    stats.acked += 1;
                }
            }

            Ok(false)
        }
    }
}

// ============================================================
// Shared entry point (consumer and recovery)
// ============================================================

/// Claims one message, processes it, and releases ownership.
///
/// The connection is supplied by the caller, so the consumer can reuse its own.
pub(crate) async fn handle_one_entry<H: MessageHandler>(
    con: &mut MultiplexedConnection,
    config: &RecoveryConfig,
    handler: &H,
    stream_name: &str,
    group_name: &str,
    entry: &ClaimedEntry,
    stats: &mut RecoveryStats,
) -> Result<(), RecoveryError> {
    let keys = MessageKeys::new(stream_name, group_name, &entry.id);

    // One token per attempt, stored in both the lock and the in-flight marker.
    let ownership_token = Uuid::new_v4().to_string();

    match claim(
        con,
        &keys,
        &ownership_token,
        config.lock_ttl_ms,
        config.in_flight_ttl_ms,
    )
    .await?
    {
        Claim::Locked => {
            stats.skipped_locked += 1;
            tracing::debug!(id = %entry.id, "Another worker holds the lock");
        }

        Claim::AlreadyDone { acked } => {
            stats.skipped_idempotent += 1;

            if acked > 0 {
                stats.acked += 1;
            }

            tracing::info!(id = %entry.id, "Message already completed; ACKed only");
        }

        Claim::InFlight => {
            stats.skipped_in_flight += 1;
            tracing::debug!(id = %entry.id, "Message is in flight elsewhere; left pending");
        }

        Claim::Gone => {
            tracing::debug!(id = %entry.id, "Message is no longer pending; skipped");
        }

        Claim::Proceed => {
            let result =
                process_entry(con, config, handler, &keys, entry, &ownership_token, stats).await;

            // `finish` already released on success; every other path must.
            if !matches!(result, Ok(true))
                && let Err(error) = release(con, &keys, &ownership_token).await
            {
                tracing::error!(
                    id = %entry.id,
                    error = %error,
                    "Failed to release ownership; it will expire through its TTL"
                );
            }

            telemetry::record_entry(stats);

            return result.map(|_| ());
        }
    }

    telemetry::record_entry(stats);

    Ok(())
}

// ============================================================
// Statistics aggregation
// ============================================================

/// `claimed`, `deleted` and `vanished` are set once by the orchestrator.
fn merge_stats(target: &mut RecoveryStats, source: RecoveryStats) {
    target.processed += source.processed;
    target.failed += source.failed;
    target.moved_to_dlq += source.moved_to_dlq;
    target.skipped_locked += source.skipped_locked;
    target.skipped_idempotent += source.skipped_idempotent;
    target.skipped_in_flight += source.skipped_in_flight;
    target.acked += source.acked;
    target.timed_out += source.timed_out;
    target.errors += source.errors;
    target.succeeded_but_ownership_lost += source.succeeded_but_ownership_lost;
}

// ============================================================
// Recovery orchestration
// ============================================================

/// Runs one recovery pass: claim stale messages, then process them.
///
/// Per-entry errors are counted and logged; they never abort the run.
pub async fn reclaim_and_process<H>(
    client: &Client,
    stream_name: &str,
    group_name: &str,
    consumer_name: &str,
    config: &RecoveryConfig,
    handler: &H,
) -> Result<RecoveryStats, RecoveryError>
where
    H: MessageHandler,
{
    config.validate()?;
    let pass_started = std::time::Instant::now();

    if stream_name == config.dlq_stream {
        return Err(RecoveryError::Config(
            "dlq_stream must be different from the source stream".into(),
        ));
    }

    let claim_result = claim_stale(
        client,
        stream_name,
        group_name,
        consumer_name,
        config.min_idle_ms,
        // Never claim more than can start now: waiting claims grow stale.
        config.max_claim.min(config.max_concurrent),
    )
    .await?;

    metrics::counter!("valkey_flow_reclaimed_total").increment(claim_result.entries.len() as u64);

    let mut stats = RecoveryStats {
        claimed: claim_result.entries.len(),
        deleted: claim_result.deleted_ids.len(),
        vanished: claim_result.vanished_ids.len(),
        ..Default::default()
    };

    if !claim_result.deleted_ids.is_empty() {
        tracing::warn!(
            deleted_count = claim_result.deleted_ids.len(),
            deleted_ids = ?claim_result.deleted_ids,
            "Pending entries whose stream entries were deleted"
        );
    }

    // Malformed messages can never succeed, so they go straight to the DLQ.
    if !claim_result.unparsable.is_empty() {
        match client.get_multiplexed_async_connection().await {
            Ok(mut con) => {
                for (id, reason) in &claim_result.unparsable {
                    match quarantine(
                        &mut con,
                        stream_name,
                        group_name,
                        &config.dlq_stream,
                        id,
                        reason,
                        config.dlq_dedupe_ttl_ms,
                    )
                    .await
                    {
                        Ok(true) => {
                            stats.quarantined += 1;
                            stats.acked += 1;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            stats.errors += 1;
                            tracing::error!(id = %id, error = %error, "Quarantine failed");
                        }
                    }
                }
            }
            Err(error) => {
                stats.errors += claim_result.unparsable.len();
                tracing::error!(error = %error, "No connection to quarantine messages");
            }
        }
    }

    // Bounded concurrency; each task opens its own connection.
    let results: Vec<(RecoveryStats, Result<(), RecoveryError>)> =
        stream::iter(claim_result.entries.into_iter().map(|entry| {
            let client = client.clone();
            let config = config.clone();
            let stream = stream_name.to_string();
            let group = group_name.to_string();

            async move {
                let mut local_stats = RecoveryStats::default();

                let result = match client.get_multiplexed_async_connection().await {
                    Ok(mut con) => {
                        handle_one_entry(
                            &mut con,
                            &config,
                            handler,
                            &stream,
                            &group,
                            &entry,
                            &mut local_stats,
                        )
                        .await
                    }
                    Err(error) => Err(error.into()),
                };

                (local_stats, result)
            }
        }))
        .buffer_unordered(config.max_concurrent)
        .collect()
        .await;

    for (local_stats, result) in results {
        merge_stats(&mut stats, local_stats);

        if let Err(error) = result {
            stats.errors += 1;

            tracing::error!(error = %error, "Recovery task failed; continuing");
        }
    }

    metrics::histogram!("valkey_flow_recovery_seconds")
        .record(pass_started.elapsed().as_secs_f64());

    // Metrics must never fail a recovery pass.
    if let Err(error) =
        telemetry::record_queue_sizes(client, stream_name, group_name, &config.dlq_stream).await
    {
        tracing::debug!(error = %error, "could not sample queue sizes");
    }

    tracing::info!(
        claimed = stats.claimed,
        deleted = stats.deleted,
        vanished = stats.vanished,
        processed = stats.processed,
        failed = stats.failed,
        acked = stats.acked,
        dlq = stats.moved_to_dlq,
        quarantined = stats.quarantined,
        skipped_locked = stats.skipped_locked,
        skipped_idempotent = stats.skipped_idempotent,
        skipped_in_flight = stats.skipped_in_flight,
        timed_out = stats.timed_out,
        errors = stats.errors,
        succeeded_but_ownership_lost = stats.succeeded_but_ownership_lost,
        "Recovery run completed"
    );

    Ok(stats)
}
