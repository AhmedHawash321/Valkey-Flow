//! Prometheus metrics. Labels never contain message IDs (high cardinality).

use std::net::SocketAddr;

use metrics::{counter, gauge};
use metrics_exporter_prometheus::{BuildError, PrometheusBuilder};
use redis::{AsyncCommands, Client, RedisError};

use crate::reliability::types::RecoveryStats;

/// Serves `/metrics` on `addr`. Call once, inside a Tokio runtime.
pub fn init_metrics(addr: SocketAddr) -> Result<(), BuildError> {
    PrometheusBuilder::new()
        .with_http_listener(addr)
        .set_buckets(&[
            0.0005, 0.001, 0.0025, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0, 10.0, 30.0,
        ])?
        .install()
}

/// Adds the counters of ONE processed entry.
pub(crate) fn record_entry(stats: &RecoveryStats) {
    counter!("valkey_flow_processed_total").increment(stats.processed as u64);
    counter!("valkey_flow_failed_total").increment(stats.failed as u64);
    counter!("valkey_flow_timed_out_total").increment(stats.timed_out as u64);
    counter!("valkey_flow_dlq_total").increment(stats.moved_to_dlq as u64);
    counter!("valkey_flow_lock_busy_total").increment(stats.skipped_locked as u64);
    counter!("valkey_flow_ownership_lost_total")
        .increment(stats.succeeded_but_ownership_lost as u64);
    counter!("valkey_flow_acked_total").increment(stats.acked as u64);
}

/// Samples the pending count and DLQ length.
pub(crate) async fn record_queue_sizes(
    client: &Client,
    stream: &str,
    group: &str,
    dlq: &str,
) -> Result<(), RedisError> {
    let mut con = client.get_multiplexed_async_connection().await?;
    let pending: redis::streams::StreamPendingReply = con.xpending(stream, group).await?;
    let dlq_len: u64 = con.xlen(dlq).await?;

    gauge!("valkey_flow_pending", "stream" => stream.to_string(), "group" => group.to_string())
        .set(pending.count() as f64);
    gauge!("valkey_flow_dlq_size", "stream" => dlq.to_string()).set(dlq_len as f64);
    Ok(())
}
