use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use redis::{AsyncCommands, Client};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use valkey_flow::reliability::config::RecoveryConfig;
use valkey_flow::{Message, MessageHandler, create_group, run_consumer};

#[derive(Default)]
struct Count(AtomicUsize);

#[async_trait::async_trait]
impl MessageHandler for Count {
    async fn handle(&self, _: &Message) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn consumer_survives_a_dropped_connection() -> Result<(), Box<dyn std::error::Error>> {
    // Fault injection affects the whole server, so use a dedicated one.
    let url =
        std::env::var("CHAOS_VALKEY_URL").unwrap_or_else(|_| "redis://127.0.0.1:6380".to_string());
    let client = Client::open(url.as_str())?;
    let mut con = client.get_multiplexed_async_connection().await?;
    let stream = format!("test-reconnect-{}", std::process::id());
    let _: () = con.del(&stream).await?;
    create_group(&client, &stream, "g").await?;

    let handler = Arc::new(Count::default());
    let token = CancellationToken::new();
    let consumer = run_consumer(
        &client,
        stream.clone(),
        "g".to_string(),
        "c".to_string(),
        token.clone(),
        handler.clone(),
        RecoveryConfig::default(),
    )
    .await?;

    for expected in 1..=2 {
        let _: String = con.xadd(&stream, "*", &[("val", "1")]).await?;
        timeout(Duration::from_secs(10), async {
            while handler.0.load(Ordering::SeqCst) < expected {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;

        if expected == 1 {
            // Drop every client connection except this one.
            let _: i64 = redis::cmd("CLIENT")
                .arg(&["KILL", "TYPE", "normal", "SKIPME", "yes"])
                .query_async(&mut con)
                .await?;
        }
    }

    token.cancel();
    consumer.await??;
    let _: () = con.del(&stream).await?;
    Ok(())
}
