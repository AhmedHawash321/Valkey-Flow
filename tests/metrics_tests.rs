use std::time::Duration;

use metrics_exporter_prometheus::PrometheusBuilder;
use redis::{AsyncCommands, Client};
use tokio::time::sleep;
use valkey_flow::reliability::recovery::{RecoveryConfig, reclaim_and_process};
use valkey_flow::{Message, MessageHandler, ValkeyConfig, create_group};

/// Fails messages whose `val` is "bad".
struct FailBad;

#[async_trait::async_trait]
impl MessageHandler for FailBad {
    async fn handle(&self, m: &Message) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        match m.fields.get("val").map(String::as_str) {
            Some("bad") => Err("bad message".into()),
            _ => Ok(()),
        }
    }
}

#[tokio::test]
async fn counters_match_what_happened() -> Result<(), Box<dyn std::error::Error>> {
    let metrics = PrometheusBuilder::new().install_recorder()?;
    let client = Client::open(ValkeyConfig::from_env().url.as_str())?;
    let mut con = client.get_multiplexed_async_connection().await?;
    let stream = format!("test-metrics-{}", std::process::id());
    let _: () = con.del(&stream).await?;
    create_group(&client, &stream, "g").await?;

    for val in ["good", "bad"] {
        let _: String = con.xadd(&stream, "*", &[("val", val)]).await?;
    }
    // Deliver both without ACK, then let them become claimable.
    let _: redis::Value = redis::cmd("XREADGROUP")
        .arg(&["GROUP", "g", "crasher", "STREAMS", stream.as_str(), ">"])
        .query_async(&mut con)
        .await?;
    sleep(Duration::from_millis(300)).await;

    let config = RecoveryConfig {
        min_idle_ms: 200,
        normal_consumer_max_processing_ms: 100,
        dlq_stream: format!("{stream}-dlq"),
        ..Default::default()
    };
    reclaim_and_process(&client, &stream, "g", "r", &config, &FailBad).await?;

    let text = metrics.render();
    for expected in [
        "valkey_flow_reclaimed_total 2",
        "valkey_flow_processed_total 1",
        "valkey_flow_failed_total 1",
        "valkey_flow_acked_total 1",
        "valkey_flow_dlq_total 0",
    ] {
        assert!(
            text.lines().any(|line| line == expected),
            "missing `{expected}` in:\n{text}"
        );
    }

    let _: () = con.del(&stream).await?;
    Ok(())
}
