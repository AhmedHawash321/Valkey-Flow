use redis::streams::{StreamPendingReply, StreamRangeReply};
use redis::{AsyncCommands, Client, Value};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use valkey_flow::reliability::recovery::{
    ClaimedEntry, MessageHandler, RecoveryConfig, claim_stale, reclaim_and_process,
};
use valkey_flow::{ValkeyConfig, create_group, run_consumer};

// ============================================================
// TEST HELPERS
// ============================================================

// Unique stream name per test run, so parallel tests do not collide.
fn unique_stream_name(prefix: &str) -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();

    format!("{prefix}-{timestamp}")
}

fn redis_value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::BulkString(bytes) => String::from_utf8(bytes.clone()).ok(),
        Value::SimpleString(s) => Some(s.clone()),
        _ => None,
    }
}

// Read last-delivered-id from XINFO GROUPS.
async fn get_last_delivered_id(
    client: &Client,
    stream: &str,
    group: &str,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let mut con = client.get_multiplexed_async_connection().await?;

    let reply: Value = redis::cmd("XINFO")
        .arg("GROUPS")
        .arg(stream)
        .query_async(&mut con)
        .await?;

    let groups = match reply {
        Value::Array(groups) => groups,
        _ => return Ok(None),
    };

    for group_info in groups {
        let fields = match group_info {
            Value::Array(fields) => fields,
            _ => continue,
        };

        let mut group_name = None;
        let mut last_delivered_id = None;

        for pair in fields.as_chunks::<2>().0 {
            match redis_value_to_string(&pair[0]).as_deref() {
                Some("name") => group_name = redis_value_to_string(&pair[1]),
                Some("last-delivered-id") => {
                    last_delivered_id = redis_value_to_string(&pair[1]);
                }
                _ => {}
            }
        }

        if group_name.as_deref() == Some(group) {
            return Ok(last_delivered_id);
        }
    }

    Ok(None)
}

// Wait (max 5s) until at least one message is in the PEL.
async fn wait_until_delivered(
    con: &mut redis::aio::MultiplexedConnection,
    stream: &str,
    group: &str,
) -> bool {
    let result = timeout(Duration::from_secs(5), async {
        loop {
            let pending: Result<StreamPendingReply, _> = con.xpending(stream, group).await;

            if let Ok(StreamPendingReply::Data(_)) = pending {
                break true;
            }

            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    matches!(result, Ok(true))
}

// Always succeeds.
struct OkHandler;

#[async_trait::async_trait]
impl MessageHandler for OkHandler {
    async fn handle(
        &self,
        entry: &ClaimedEntry,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("HANDLER - processing {}", entry.id);
        Ok(())
    }
}

// Always fails (poison message).
struct FailHandler;

#[async_trait::async_trait]
impl MessageHandler for FailHandler {
    async fn handle(
        &self,
        entry: &ClaimedEntry,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("HANDLER - failing {}", entry.id);
        Err("always fails".into())
    }
}

// Slow enough for crash tests to interrupt it.
struct SlowHandler;

#[async_trait::async_trait]
impl MessageHandler for SlowHandler {
    async fn handle(
        &self,
        _entry: &ClaimedEntry,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        sleep(Duration::from_millis(400)).await;
        Ok(())
    }
}

fn slow() -> Arc<SlowHandler> {
    Arc::new(SlowHandler)
}

// Recovery config for fast tests.
fn test_config(dlq_stream: &str) -> RecoveryConfig {
    RecoveryConfig {
        min_idle_ms: 200,
        normal_consumer_max_processing_ms: 100,
        handler_timeout_secs: 1,
        lock_ttl_ms: 5_000,
        in_flight_ttl_ms: 5_000,
        dlq_stream: dlq_stream.to_string(),
        ..Default::default()
    }
}

// An aborted consumer never releases its lock, so keep the TTLs short.
fn crash_config() -> RecoveryConfig {
    RecoveryConfig {
        lock_ttl_ms: 2_000,
        in_flight_ttl_ms: 2_000,
        ..test_config("unused-dlq")
    }
}

// ============================================================
// TEST 1: Normal consumption + successful ACK
// ============================================================

#[tokio::test]
async fn consumes_all_messages_and_pending_is_zero() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = ValkeyConfig::from_env();
    let client = Client::open(cfg.url.as_str())?;

    let stream = unique_stream_name("test-basic");
    let group = "test-group";

    let mut con = client.get_multiplexed_async_connection().await?;

    create_group(&client, &stream, group).await?;

    let mut last_message_id = String::new();

    for i in 0..5 {
        let value = i.to_string();
        last_message_id = con.xadd(&stream, "*", &[("val", value.as_str())]).await?;
    }

    let token = CancellationToken::new();

    let handle = run_consumer(
        &client,
        stream.clone(),
        group.to_string(),
        "consumer-1".to_string(),
        token.clone(),
        slow(),
        RecoveryConfig::default(),
    )
    .await?;

    let completion = timeout(Duration::from_secs(10), async {
        loop {
            let last_delivered = get_last_delivered_id(&client, &stream, group).await?;
            let pending: StreamPendingReply = con.xpending(&stream, group).await?;

            let all_delivered = last_delivered.as_deref() == Some(last_message_id.as_str());
            let all_acknowledged = matches!(pending, StreamPendingReply::Empty);

            if all_delivered && all_acknowledged {
                break Ok::<(), Box<dyn std::error::Error>>(());
            }

            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    // Shut down before asserting the result.
    token.cancel();
    handle.await??;
    completion??;

    let _: i32 = con.del(&stream).await?;

    Ok(())
}

// ============================================================
// TEST 2: Consumer crash before ACK
// ============================================================

#[tokio::test]
async fn crashed_consumer_leaves_message_pending() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = ValkeyConfig::from_env();
    let client = Client::open(cfg.url.as_str())?;

    let stream = unique_stream_name("test-crash");
    let group = "test-group";

    let mut con = client.get_multiplexed_async_connection().await?;

    create_group(&client, &stream, group).await?;

    let _: String = con.xadd(&stream, "*", &[("val", "crash-test")]).await?;

    let handle = run_consumer(
        &client,
        stream.clone(),
        group.to_string(),
        "crasher".to_string(),
        CancellationToken::new(),
        slow(),
        crash_config(),
    )
    .await?;

    assert!(
        wait_until_delivered(&mut con, &stream, group).await,
        "Consumer did not receive the message within 5 seconds"
    );

    // Simulate a crash during processing.
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());

    let pending: StreamPendingReply = con.xpending(&stream, group).await?;

    match pending {
        StreamPendingReply::Data(data) => assert_eq!(data.count, 1),
        StreamPendingReply::Empty => panic!("Message disappeared from PEL after crash"),
    }

    let _: i32 = con.del(&stream).await?;

    Ok(())
}

// ============================================================
// TEST 3: Recover stale message using XAUTOCLAIM
// ============================================================

#[tokio::test]
async fn claim_stale_takes_over_crashed_messages() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = ValkeyConfig::from_env();
    let client = Client::open(cfg.url.as_str())?;

    let stream = unique_stream_name("test-claim");
    let group = "test-group";

    let mut con = client.get_multiplexed_async_connection().await?;

    create_group(&client, &stream, group).await?;

    let message_id: String = con.xadd(&stream, "*", &[("val", "recovery-test")]).await?;

    let handle = run_consumer(
        &client,
        stream.clone(),
        group.to_string(),
        "crasher".to_string(),
        CancellationToken::new(),
        slow(),
        crash_config(),
    )
    .await?;

    assert!(
        wait_until_delivered(&mut con, &stream, group).await,
        "Original consumer did not receive the message"
    );

    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());

    // Wait until the message is claimable (idle > 200ms).
    sleep(Duration::from_millis(500)).await;

    let result = claim_stale(&client, &stream, group, "rescuer", 200, 10).await?;

    assert_eq!(result.entries.len(), 1);
    assert_eq!(result.entries[0].id, message_id);
    // Delivered to "crasher" + claimed by XAUTOCLAIM.
    assert_eq!(result.entries[0].delivery_count, 2);

    // XAUTOCLAIM transfers ownership but does not ACK.
    let pending: StreamPendingReply = con.xpending(&stream, group).await?;

    match pending {
        StreamPendingReply::Data(data) => assert_eq!(data.count, 1),
        StreamPendingReply::Empty => panic!("Claimed message should remain pending"),
    }

    let acked: usize = con.xack(&stream, group, &[message_id.as_str()]).await?;
    assert_eq!(acked, 1);

    let pending: StreamPendingReply = con.xpending(&stream, group).await?;
    assert!(matches!(pending, StreamPendingReply::Empty));

    let _: i32 = con.del(&stream).await?;

    Ok(())
}

// ============================================================
// TEST 4: Full recovery (claim + handler + ACK)
// ============================================================

#[tokio::test]
async fn recovery_processes_and_acks_crashed_message() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = ValkeyConfig::from_env();
    let client = Client::open(cfg.url.as_str())?;

    let stream = unique_stream_name("test-full-recovery");
    let dlq = unique_stream_name("test-dlq");
    let group = "test-group";

    let mut con = client.get_multiplexed_async_connection().await?;

    create_group(&client, &stream, group).await?;

    let _: String = con.xadd(&stream, "*", &[("val", "0")]).await?;

    let handle = run_consumer(
        &client,
        stream.clone(),
        group.to_string(),
        "crasher".to_string(),
        CancellationToken::new(),
        slow(),
        crash_config(),
    )
    .await?;

    assert!(
        wait_until_delivered(&mut con, &stream, group).await,
        "Consumer did not receive the message"
    );

    handle.abort();
    let _ = handle.await;

    // Wait for the crashed consumer's lock and marker (2s) to expire.
    sleep(Duration::from_millis(2500)).await;

    let stats = reclaim_and_process(
        &client,
        &stream,
        group,
        "rescuer",
        &test_config(&dlq),
        &OkHandler,
    )
    .await?;

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.processed, 1);
    assert_eq!(stats.acked, 1);
    assert_eq!(stats.errors, 0);

    let pending: StreamPendingReply = con.xpending(&stream, group).await?;
    assert!(matches!(pending, StreamPendingReply::Empty));

    let _: i32 = con.del(&stream).await?;

    Ok(())
}

// ============================================================
// TEST 5: Poison message moves to the DLQ
// ============================================================
//
// max_deliveries = 3:
//   crasher reads                  -> delivery_count = 1
//   recovery round 1 (XAUTOCLAIM)  -> 2 -> fails, stays pending
//   recovery round 2 (XAUTOCLAIM)  -> 3 -> fails, moved to DLQ

#[tokio::test]
async fn poison_message_moves_to_dlq() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = ValkeyConfig::from_env();
    let client = Client::open(cfg.url.as_str())?;

    let stream = unique_stream_name("test-poison");
    let dlq = unique_stream_name("test-poison-dlq");
    let group = "test-group";

    let mut con = client.get_multiplexed_async_connection().await?;

    create_group(&client, &stream, group).await?;

    let message_id: String = con.xadd(&stream, "*", &[("val", "poison")]).await?;

    let handle = run_consumer(
        &client,
        stream.clone(),
        group.to_string(),
        "crasher".to_string(),
        CancellationToken::new(),
        slow(),
        crash_config(),
    )
    .await?;

    assert!(
        wait_until_delivered(&mut con, &stream, group).await,
        "Consumer did not receive the message"
    );

    handle.abort();
    let _ = handle.await;

    let mut config = test_config(&dlq);
    config.max_deliveries = 3;

    // Round 1: wait for the crashed consumer's lock to expire.
    sleep(Duration::from_millis(2500)).await;

    let stats =
        reclaim_and_process(&client, &stream, group, "rescuer", &config, &FailHandler).await?;

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.moved_to_dlq, 0);

    let pending: StreamPendingReply = con.xpending(&stream, group).await?;
    assert!(matches!(pending, StreamPendingReply::Data(_)));

    // Round 2: third delivery reaches the limit.
    sleep(Duration::from_millis(500)).await;

    let stats =
        reclaim_and_process(&client, &stream, group, "rescuer", &config, &FailHandler).await?;

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.moved_to_dlq, 1);
    assert_eq!(stats.acked, 1);
    assert_eq!(stats.errors, 0);

    let pending: StreamPendingReply = con.xpending(&stream, group).await?;
    assert!(matches!(pending, StreamPendingReply::Empty));

    let dlq_entries: StreamRangeReply = con.xrange_all(&dlq).await?;
    assert_eq!(dlq_entries.ids.len(), 1);

    let dlq_entry = &dlq_entries.ids[0];
    assert_eq!(dlq_entry.get::<String>("original_id"), Some(message_id));
    assert_eq!(dlq_entry.get::<String>("val"), Some("poison".to_string()));

    let _: i32 = con.del(&stream).await?;
    let _: i32 = con.del(&dlq).await?;

    Ok(())
}
