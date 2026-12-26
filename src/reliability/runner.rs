//! Background loop that periodically runs recovery next to the consumers.
//!
//! The loop wakes up every `RecoveryConfig::run_interval_ms`, runs one
//! `reclaim_and_process` pass, and goes back to sleep.
//!
//! Shutdown: cancelling the token interrupts the sleep immediately, but a pass
//! that is already running is allowed to finish. Cutting it off mid-handler
//! would leave in-flight markers behind until their TTL expires.
//!
//! Failures: if a pass fails (for example Valkey is unreachable), the next
//! attempt is delayed with exponential backoff, capped at one minute, and
//! the delay resets after the first successful pass.

use std::sync::Arc;
use std::time::Duration;

use redis::Client;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::config::RecoveryConfig;
use super::recovery::reclaim_and_process;
use super::types::{MessageHandler, RecoveryError};

/// Upper bound for the delay between passes while failures continue.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Starts the recovery loop and returns its handle.
///
/// `consumer_name` is the identity under which stale messages are claimed. Use
/// a name that is different from every regular consumer in the group
/// (for example `"worker-1-recovery"`).
///
/// The configuration is validated before anything is spawned, so a wrong
/// setting is reported to the caller instead of failing silently in the
/// background.
pub fn spawn_recovery_loop<H>(
    client: Client,
    stream_name: String,
    group_name: String,
    consumer_name: String,
    config: RecoveryConfig,
    handler: Arc<H>,
    token: CancellationToken,
) -> Result<JoinHandle<()>, RecoveryError>
where
    H: MessageHandler + 'static,
{
    config.validate()?;

    if stream_name == config.dlq_stream {
        return Err(RecoveryError::Config(
            "dlq_stream must be different from the source stream".into(),
        ));
    }

    let interval = Duration::from_millis(config.run_interval_ms);

    let task = tokio::spawn(async move {
        tracing::info!(
            consumer = %consumer_name,
            group = %group_name,
            stream = %stream_name,
            interval_ms = config.run_interval_ms,
            "recovery loop started"
        );

        let mut consecutive_failures: u32 = 0;

        loop {
            let delay = backoff_delay(interval, consecutive_failures);

            tokio::select! {
                _ = token.cancelled() => break,
                _ = sleep(delay) => {}
            }

            // Not wrapped in `select!` on purpose: see the module docs.
            let outcome = reclaim_and_process(
                &client,
                &stream_name,
                &group_name,
                &consumer_name,
                &config,
                handler.as_ref(),
            )
            .await;

            match outcome {
                Ok(stats) => {
                    consecutive_failures = 0;

                    if stats.claimed > 0 {
                        tracing::info!(
                            claimed = stats.claimed,
                            processed = stats.processed,
                            failed = stats.failed,
                            dlq = stats.moved_to_dlq,
                            "recovery pass finished"
                        );
                    }
                }

                Err(error) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);

                    tracing::error!(
                        error = %error,
                        consecutive_failures,
                        "recovery pass failed; backing off"
                    );
                }
            }
        }

        tracing::info!(consumer = %consumer_name, "recovery loop stopped");
    });

    Ok(task)
}

/// Delay before the next pass: the base interval when healthy, doubling with
/// every consecutive failure (at most x64) and never more than `MAX_BACKOFF`.
fn backoff_delay(base: Duration, consecutive_failures: u32) -> Duration {
    let factor = 1u32 << consecutive_failures.min(6);

    base.saturating_mul(factor).min(MAX_BACKOFF)
}
