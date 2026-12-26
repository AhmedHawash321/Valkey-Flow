//! Consumer worker: reads new messages from a consumer group and processes each
//! one through the same protocol recovery uses
//! (`reliability::recovery::handle_one_entry`): lock, idempotency check,
//! handler with timeout, mark done, XACK.
//!
//! Guarantees:
//! * At-least-once delivery. A message is ACKed only after successful handling,
//!   after it was already marked done, or after it was moved to the DLQ.
//! * Failed or abandoned messages stay pending and are picked up by recovery.
//! * A message that cannot be parsed is moved to the DLQ with its raw payload;
//!   the handler never runs on it.
//! * Graceful shutdown through a `CancellationToken`. The message being handled
//!   is finished first; the rest of its batch stays pending for recovery.
//!
//! Use the same `RecoveryConfig` for consumers and recovery.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use redis::streams::{StreamReadOptions, StreamReadReply};
use redis::{AsyncCommands, Client, RedisError};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::message::Message;
use crate::reliability::config::RecoveryConfig;
use crate::reliability::recovery::handle_one_entry;
use crate::reliability::retry::quarantine;
use crate::reliability::types::{RecoveryError, RecoveryStats};
use crate::stream::handler::MessageHandler;

/// Maximum time one XREADGROUP call blocks waiting for new messages.
const BLOCK_MS: usize = 2000;

/// Starts a consumer task and returns its handle.
///
/// The configuration is validated and the connection is opened before spawning,
/// so those errors are reported to the caller immediately.
///
/// The task resolves to `Ok(())` after a clean shutdown.
/// Transient XREADGROUP failures trigger reconnection attempts with
/// exponential backoff instead of terminating the consumer.
pub async fn run_consumer<H>(
    client: &Client,
    stream_name: String,
    group_name: String,
    consumer_name: String,
    token: CancellationToken,
    handler: Arc<H>,
    config: RecoveryConfig,
) -> Result<JoinHandle<Result<(), RedisError>>, Box<dyn std::error::Error>>
where
    H: MessageHandler + 'static,
{
    run_consumer_with_ack_counter(
        client,
        stream_name,
        group_name,
        consumer_name,
        token,
        handler,
        config,
        Arc::new(AtomicUsize::new(0)),
    )
    .await
}

/// Same as [`run_consumer`], and adds every confirmed XACK to `ack_counter`.
/// Share one counter between workers to get their total.
#[allow(clippy::too_many_arguments)]
pub async fn run_consumer_with_ack_counter<H>(
    client: &Client,
    stream_name: String,
    group_name: String,
    consumer_name: String,
    token: CancellationToken,
    handler: Arc<H>,
    config: RecoveryConfig,
    ack_counter: Arc<AtomicUsize>,
) -> Result<JoinHandle<Result<(), RedisError>>, Box<dyn std::error::Error>>
where
    H: MessageHandler + 'static,
{
    config.validate()?;

    if stream_name == config.dlq_stream {
        return Err(RecoveryError::Config(
            "dlq_stream must be different from the source stream".into(),
        )
        .into());
    }

    let mut con = client.get_multiplexed_async_connection().await?;

    let client = client.clone();
    let task = tokio::spawn(async move {
        let s = stream_name;
        let g = group_name;
        let c = consumer_name;

        tracing::info!(consumer = %c, group = %g, stream = %s, "consumer started");
        let mut backoff = std::time::Duration::from_millis(100);

        loop {
            // ">" requests only messages never delivered to this group.
            // Redelivery of pending messages is recovery's job.
            let options = StreamReadOptions::default()
                .count(16)
                .block(BLOCK_MS)
                .group(g.clone(), c.clone());

            let keys = [s.as_str()];
            let ids = [">"];

            tokio::select! {
            _ = token.cancelled() => {
                        tracing::info!(consumer = %c, "shutdown requested");
                        break;
                    }

                    res = async {
                        let started = std::time::Instant::now();
                        let result = con.xread_options(&keys, &ids, &options).await;

                        metrics::histogram!("valkey_flow_redis_seconds", "op" => "xreadgroup")
                            .record(started.elapsed().as_secs_f64());

                        result
                    } => {
                        if res.is_ok() {
                            backoff = std::time::Duration::from_millis(100);
                            }
                        match res {
                            Ok(Some(reply)) => {
                                let reply: StreamReadReply = reply;

                                for stream_key in reply.keys {
                                    for entry in stream_key.ids {
                                        if token.is_cancelled() {
                                            break;
                                        }

                                        // First delivery of this message.
                                        let message = match Message::from_stream_id(&entry, 1) {
                                            Ok(message) => message,

                                            // Retrying cannot fix a payload that cannot be
                                            // parsed, and the handler must never see partial
                                            // data: quarantine the raw message.
                                            Err(error) => {
                                                tracing::error!(
                                                    id = %entry.id,
                                                    error = %error,
                                                    "malformed message; moving to DLQ"
                                                );

                                                match quarantine(
                                                    &mut con,
                                                    &s,
                                                    &g,
                                                    &config.dlq_stream,
                                                    &entry.id,
                                                    &error,
                                                    config.dlq_dedupe_ttl_ms,
                                                )
                                                .await
                                                {
                                                    Ok(true) => {
                                                        ack_counter.fetch_add(1, Ordering::Relaxed);
                                                    }
                                                    Ok(false) => {}
                                                    // Stays pending; recovery quarantines it.
                                                    Err(error) => tracing::error!(
                                                        id = %entry.id,
                                                        error = %error,
                                                        "quarantine failed; message stays pending"
                                                    ),
                                                }

                                                continue;
                                            }
                                        };

                                        let mut stats = RecoveryStats::default();

                                        // Errors do not stop the consumer: the message
                                        // may stay pending for recovery.
                                        if let Err(error) = handle_one_entry(
                                            &mut con,
                                            &config,
                                            handler.as_ref(),
                                            &s,
                                            &g,
                                            &message,
                                            &mut stats,
                                        )
                                        .await
                                        {
                                            tracing::error!(
                                                consumer = %c,
                                                id = %message.id,
                                                error = %error,
                                                "processing failed"
                                            );
                                        }

                                        ack_counter.fetch_add(stats.acked, Ordering::Relaxed);
                                    }
                                }
                            }

                            // Block timeout with no new messages.
                            Ok(None) => continue,

                            Err(error) => {
                                tracing::error!(consumer = %c, error = %error, "XREADGROUP failed; reconnecting");

                                tokio::select! {
                                    _ = token.cancelled() => break,
                                    _ = tokio::time::sleep(backoff) => {}
                                }
                                backoff = (backoff * 2).min(std::time::Duration::from_secs(5));

                                match client.get_multiplexed_async_connection().await {
                                    Ok(new_con) => con = new_con,
                                    Err(error) => tracing::warn!(consumer = %c, error = %error, "reconnect failed"),
                                }
                            }
                        }
                    }
                }
        }

        tracing::info!(consumer = %c, "consumer stopped");
        Ok::<(), RedisError>(())
    });

    Ok(task)
}
