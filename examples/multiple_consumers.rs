//! Two consumer groups reading the same stream.
//!
//! * Consumers inside the SAME group split the work.
//! * Different groups are independent: each group receives EVERY message.
//!
//! Requires a running Valkey on VALKEY_URL (default redis://127.0.0.1:6379).
//! Run with: cargo run --example multiple_consumers

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use redis::{AsyncCommands, Client};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use valkey_flow::reliability::config::RecoveryConfig;
use valkey_flow::{Message, MessageHandler, ValkeyConfig, create_group, run_consumer};

const MESSAGES: usize = 10;

/// Simulates 200 ms of work and counts the messages handled by its group.
struct Worker {
    name: &'static str,
    group_total: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl MessageHandler for Worker {
    async fn handle(
        &self,
        message: &Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        sleep(Duration::from_millis(200)).await;

        self.group_total.fetch_add(1, Ordering::SeqCst);

        let order = message
            .fields
            .get("order_id")
            .map(String::as_str)
            .unwrap_or("?");
        println!("{:<12} handled order {order}", self.name);

        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let cfg = ValkeyConfig::from_env();
    let client = Client::open(cfg.url.as_str())?;
    let mut con = client.get_multiplexed_async_connection().await?;

    let stream = "example-orders";
    let email_group = "email";
    let analytics_group = "analytics";

    // Local example only: start from a clean stream.
    let _: i32 = con.del(stream).await?;

    create_group(&client, stream, email_group).await?;
    create_group(&client, stream, analytics_group).await?;

    for i in 0..MESSAGES {
        let order_id = i.to_string();
        let _: String = con
            .xadd(stream, "*", &[("order_id", order_id.as_str())])
            .await?;
    }

    let email_total = Arc::new(AtomicUsize::new(0));
    let analytics_total = Arc::new(AtomicUsize::new(0));
    let token = CancellationToken::new();

    // Two consumers share "email", one serves "analytics".
    let layout = [
        ("email-1", email_group, email_total.clone()),
        ("email-2", email_group, email_total.clone()),
        ("analytics-1", analytics_group, analytics_total.clone()),
    ];

    let mut workers = Vec::new();

    for (name, group, group_total) in layout {
        let handle = run_consumer(
            &client,
            stream.to_string(),
            group.to_string(),
            name.to_string(),
            token.clone(),
            Arc::new(Worker { name, group_total }),
            RecoveryConfig::default(),
        )
        .await?;

        workers.push(handle);
    }

    // Wait until BOTH groups have handled every message.
    let finished = timeout(Duration::from_secs(15), async {
        while email_total.load(Ordering::SeqCst) < MESSAGES
            || analytics_total.load(Ordering::SeqCst) < MESSAGES
        {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    token.cancel();

    for worker in workers {
        worker.await??;
    }

    finished.map_err(|_| "timed out waiting for the groups to finish")?;

    println!(
        "email group handled {} messages, analytics group handled {}",
        email_total.load(Ordering::SeqCst),
        analytics_total.load(Ordering::SeqCst),
    );

    let _: i32 = con.del(stream).await?;

    Ok(())
}
