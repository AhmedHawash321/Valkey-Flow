use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use redis::{AsyncCommands, Client};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep};
use valkey_flow::reliability::recovery::{RecoveryConfig, reclaim_and_process};
use valkey_flow::{Message, MessageHandler, create_group};

#[derive(Default)]
struct Timed {
    started: Notify,
    took_ms: AtomicU64,
}

#[async_trait::async_trait]
impl MessageHandler for Timed {
    async fn handle(&self, _: &Message) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let start = Instant::now();
        self.started.notify_one();
        sleep(Duration::from_millis(1600)).await;
        self.took_ms
            .store(start.elapsed().as_millis() as u64, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn slow_renewal_does_not_stall_the_handler() -> Result<(), Box<dyn std::error::Error>> {
    // Fault injection affects the whole server, so use a dedicated one.
    let url =
        std::env::var("CHAOS_VALKEY_URL").unwrap_or_else(|_| "redis://127.0.0.1:6380".to_string());
    let client = Client::open(url.as_str())?;
    let mut con = client.get_multiplexed_async_connection().await?;
    let stream = format!("test-latency-{}", std::process::id());
    let _: () = con.del(&stream).await?;
    create_group(&client, &stream, "g").await?;
    let _: String = con.xadd(&stream, "*", &[("val", "1")]).await?;

    // Put the message in the pending list and let it become claimable.
    let _: redis::Value = redis::cmd("XREADGROUP")
        .arg(&["GROUP", "g", "crasher", "STREAMS", stream.as_str(), ">"])
        .query_async(&mut con)
        .await?;
    sleep(Duration::from_millis(300)).await;

    let config = RecoveryConfig {
        min_idle_ms: 200,
        normal_consumer_max_processing_ms: 100,
        handler_timeout_secs: 2,
        lock_ttl_ms: 4_000, // heartbeat every ~1.33s
        in_flight_ttl_ms: 4_000,
        dlq_stream: format!("{stream}-dlq"),
        ..Default::default()
    };
    let handler = Timed::default();

    let run = reclaim_and_process(&client, &stream, "g", "r", &config, &handler);
    let pause = async {
        handler.started.notified().await;
        sleep(Duration::from_millis(1200)).await;
        redis::cmd("CLIENT")
            .arg(&["PAUSE", "1500", "ALL"])
            .query_async::<()>(&mut con)
            .await
    };
    let (stats, paused) = tokio::join!(run, pause);
    paused?;

    assert_eq!(stats?.processed, 1);
    let took = handler.took_ms.load(Ordering::SeqCst);
    assert!(took < 2200, "handler was stalled: {took} ms");

    let _: () = con.del(&stream).await?;
    Ok(())
}
