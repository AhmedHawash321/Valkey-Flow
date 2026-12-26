//! Idempotency, concurrency and timeout tests. Requires a running Valkey.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use redis::aio::MultiplexedConnection;
use redis::streams::{StreamPendingReply, StreamRangeReply};
use redis::{AsyncCommands, Client};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use valkey_flow::reliability::recovery::{RecoveryConfig, reclaim_and_process};
use valkey_flow::{Message, MessageHandler, ValkeyConfig, create_group, run_consumer};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const GROUP: &str = "test-group";

/// Counts calls. When `gated`, it blocks until the test releases it.
#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    gated: bool,
    started: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl MessageHandler for Probe {
    async fn handle(&self, _: &Message) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.gated {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

/// Never finishes within the handler timeout.
struct HangingHandler;

#[async_trait::async_trait]
impl MessageHandler for HangingHandler {
    async fn handle(&self, _: &Message) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        sleep(Duration::from_secs(30)).await;
        Ok(())
    }
}

/// Blocks until the test releases it, then succeeds or fails.
///
/// This allows a test to change lock ownership while the handler is still
/// running, so we can verify that a stale worker cannot commit its result.
struct GatedHandler {
    fail: bool,
    started: Notify,
    release: Notify,
}

impl GatedHandler {
    fn new(fail: bool) -> Self {
        Self {
            fail,
            started: Notify::new(),
            release: Notify::new(),
        }
    }
}

#[async_trait::async_trait]
impl MessageHandler for GatedHandler {
    async fn handle(&self, _: &Message) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.started.notify_one();
        self.release.notified().await;

        if self.fail {
            Err("always fails".into())
        } else {
            Ok(())
        }
    }
}

struct Fixture {
    client: Client,
    con: MultiplexedConnection,
    stream: String,
    id: String,
    config: RecoveryConfig,
}

/// Creates a stream with one message and a consumer group.
async fn fixture(name: &str) -> Result<Fixture, Box<dyn std::error::Error>> {
    let client = Client::open(ValkeyConfig::from_env().url.as_str())?;
    let mut con = client.get_multiplexed_async_connection().await?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let stream = format!("{name}-{nanos}");

    create_group(&client, &stream, GROUP).await?;
    let id: String = con.xadd(&stream, "*", &[("val", "1")]).await?;

    let config = RecoveryConfig {
        min_idle_ms: 200,
        normal_consumer_max_processing_ms: 100,
        handler_timeout_secs: 5,
        lock_ttl_ms: 10_000,
        in_flight_ttl_ms: 10_000,
        dlq_stream: format!("{stream}-dlq"),
        ..Default::default()
    };

    Ok(Fixture {
        client,
        con,
        stream,
        id,
        config,
    })
}

/// Delivers the message without ACKing it, like a consumer that crashed.
async fn deliver_without_ack(f: &mut Fixture) -> TestResult {
    let _: redis::Value = redis::cmd("XREADGROUP")
        .arg("GROUP")
        .arg(GROUP)
        .arg("crasher")
        .arg("COUNT")
        .arg(1)
        .arg("STREAMS")
        .arg(&f.stream)
        .arg(">")
        .query_async(&mut f.con)
        .await?;

    // Pass min_idle_ms so recovery can claim it.
    sleep(Duration::from_millis(300)).await;
    Ok(())
}

async fn pending_count(f: &mut Fixture) -> Result<usize, redis::RedisError> {
    let reply: StreamPendingReply = f.con.xpending(&f.stream, GROUP).await?;
    Ok(reply.count())
}

/// Builds the Redis key used by the recovery protocol for a specific message.
fn key(kind: &str, f: &Fixture) -> String {
    format!("recovery:{kind}:{}|{GROUP}|{}", f.stream, f.id)
}

#[tokio::test]
async fn completed_message_is_not_handled_again() -> TestResult {
    let mut f = fixture("test-idempotency").await?;
    let probe = Probe::default();

    deliver_without_ack(&mut f).await?;
    let first = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &probe).await?;
    assert_eq!(first.processed, 1);

    // Rewind the group so the SAME message ID is delivered again.
    let _: () = redis::cmd("XGROUP")
        .arg("SETID")
        .arg(&f.stream)
        .arg(GROUP)
        .arg("0")
        .query_async(&mut f.con)
        .await?;
    deliver_without_ack(&mut f).await?;

    let second = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &probe).await?;

    assert_eq!(second.skipped_idempotent, 1);
    assert_eq!(second.acked, 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(pending_count(&mut f).await?, 0);

    let _: () = f.con.del(&f.stream).await?;
    Ok(())
}

#[tokio::test]
async fn concurrent_recovery_workers_run_handler_once() -> TestResult {
    let mut f = fixture("test-concurrent").await?;
    let probe = Probe {
        gated: true,
        ..Default::default()
    };
    deliver_without_ack(&mut f).await?;

    let first = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &probe);
    let second = async {
        probe.started.notified().await;
        sleep(Duration::from_millis(300)).await; // make it claimable again
        let stats = reclaim_and_process(&f.client, &f.stream, GROUP, "r2", &f.config, &probe).await;
        probe.release.notify_one();
        stats
    };

    let (first, second) = timeout(Duration::from_secs(10), async {
        tokio::join!(first, second)
    })
    .await?;

    assert_eq!(first?.processed, 1);
    assert_eq!(second?.skipped_locked, 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(pending_count(&mut f).await?, 0);

    let _: () = f.con.del(&f.stream).await?;
    Ok(())
}

#[tokio::test]
async fn recovery_does_not_duplicate_a_busy_consumer() -> TestResult {
    let mut f = fixture("test-race").await?;
    let probe = Arc::new(Probe {
        gated: true,
        ..Default::default()
    });
    let token = CancellationToken::new();

    let consumer = run_consumer(
        &f.client,
        f.stream.clone(),
        GROUP.to_string(),
        "normal".to_string(),
        token.clone(),
        probe.clone(),
        f.config.clone(),
    )
    .await?;

    timeout(Duration::from_secs(5), probe.started.notified()).await?;
    sleep(Duration::from_millis(300)).await; // consumer is now "stale"

    let stats =
        reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, probe.as_ref()).await?;
    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.skipped_locked, 1);

    probe.release.notify_one();
    token.cancel();
    consumer.await??;

    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    assert_eq!(pending_count(&mut f).await?, 0);

    let _: () = f.con.del(&f.stream).await?;
    Ok(())
}

#[tokio::test]
async fn timed_out_message_stays_pending_and_is_unlocked() -> TestResult {
    let mut f = fixture("test-timeout").await?;
    f.config.handler_timeout_secs = 1;
    deliver_without_ack(&mut f).await?;

    let stats = reclaim_and_process(
        &f.client,
        &f.stream,
        GROUP,
        "r1",
        &f.config,
        &HangingHandler,
    )
    .await?;

    assert_eq!(stats.timed_out, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.acked, 0);
    assert_eq!(pending_count(&mut f).await?, 1);

    for kind in ["lock", "proc"] {
        let key = format!("recovery:{kind}:{}|{GROUP}|{}", f.stream, f.id);
        let exists: bool = f.con.exists(key).await?;
        assert!(!exists, "{kind} key should be released");
    }

    let _: () = f.con.del(&f.stream).await?;
    Ok(())
}

#[tokio::test]
async fn losing_the_lease_cancels_the_handler() -> TestResult {
    let mut f = fixture("test-lease").await?;
    let probe = Probe {
        gated: true,
        ..Default::default()
    };
    deliver_without_ack(&mut f).await?;

    let lock = format!("recovery:lock:{}|{GROUP}|{}", f.stream, f.id);
    let mut other = f.client.get_multiplexed_async_connection().await?;

    let run = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &probe);
    let steal = async {
        probe.started.notified().await;
        let deleted: redis::RedisResult<()> = other.del(&lock).await;
        deleted
    };
    let (stats, deleted) =
        timeout(Duration::from_secs(10), async { tokio::join!(run, steal) }).await?;
    deleted?;

    assert_eq!(stats?.processed, 0);
    assert_eq!(pending_count(&mut f).await?, 1);

    let _: () = f.con.del(&f.stream).await?;
    Ok(())
}

#[tokio::test]
async fn done_marker_wins_over_a_leftover_lock() -> TestResult {
    let mut f: Fixture = fixture("test-done-first").await?;
    let probe = Probe::default();
    deliver_without_ack(&mut f).await?;

    for kind in ["done", "lock"] {
        let key = format!("recovery:{kind}:{}|{GROUP}|{}", f.stream, f.id);
        let _: () = f.con.set_ex(key, "1", 60).await?;
    }

    let stats = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &probe).await?;

    assert_eq!(stats.acked, 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);

    let _: () = f.con.del(&f.stream).await?;
    Ok(())
}

/// While handling a message, ACKs the second one behind the consumer's back.
struct AckOther {
    calls: AtomicUsize,
    con: MultiplexedConnection,
    stream: String,
    second_id: String,
}

#[async_trait::async_trait]
impl MessageHandler for AckOther {
    async fn handle(&self, _: &Message) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut con = self.con.clone();
        let _: usize = con.xack(&self.stream, GROUP, &[&self.second_id]).await?;
        Ok(())
    }
}

#[tokio::test]
async fn batched_message_acked_elsewhere_is_not_handled() -> TestResult {
    let mut f = fixture("test-gone").await?; // adds message 1
    let second_id: String = f.con.xadd(&f.stream, "*", &[("val", "2")]).await?;

    let handler = Arc::new(AckOther {
        calls: AtomicUsize::new(0),
        con: f.con.clone(),
        stream: f.stream.clone(),
        second_id,
    });
    let token = CancellationToken::new();

    // Both messages already exist, so they arrive in one batch.
    let consumer = run_consumer(
        &f.client,
        f.stream.clone(),
        GROUP.to_string(),
        "batch".to_string(),
        token.clone(),
        handler.clone(),
        f.config.clone(),
    )
    .await?;

    timeout(Duration::from_secs(5), async {
        while handler.calls.load(Ordering::SeqCst) == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // Give the consumer time to reach the second message.
    sleep(Duration::from_millis(500)).await;

    token.cancel();
    consumer.await??;

    assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
    assert_eq!(pending_count(&mut f).await?, 0);

    let _: () = f.con.del(&f.stream).await?;
    Ok(())
}

#[tokio::test]
async fn success_is_not_committed_after_ownership_is_lost() -> TestResult {
    let mut f = fixture("test-ownership-finish").await?;
    let handler = GatedHandler::new(false);
    deliver_without_ack(&mut f).await?;

    let lock = key("lock", &f);
    let done = key("done", &f);
    let mut other = f.client.get_multiplexed_async_connection().await?;

    let run = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &handler);
    let intrude = async {
        handler.started.notified().await;

        // Another worker now owns the lock. The handler finishes right after,
        // long before the first lease renewal could notice (lease / 3).
        let taken: redis::RedisResult<()> = other.set(&lock, "intruder").await;
        handler.release.notify_one();
        taken
    };

    let (stats, taken) = timeout(Duration::from_secs(10), async {
        tokio::join!(run, intrude)
    })
    .await?;
    taken?;
    let stats = stats?;

    assert_eq!(stats.processed, 0);
    assert_eq!(stats.acked, 0);
    assert_eq!(stats.errors, 0);
    assert_eq!(stats.succeeded_but_ownership_lost, 1);
    assert_eq!(pending_count(&mut f).await?, 1);

    let done_exists: bool = f.con.exists(&done).await?;
    assert!(
        !done_exists,
        "a stale worker must not write the done marker"
    );

    // The stale worker must not delete the new owner's lock either.
    let lock_value: Option<String> = f.con.get(&lock).await?;
    assert_eq!(lock_value.as_deref(), Some("intruder"));

    let _: () = f.con.del(&f.stream).await?;
    let _: () = f.con.del(&lock).await?;
    Ok(())
}

#[tokio::test]
async fn dlq_move_is_rejected_when_ownership_is_lost() -> TestResult {
    let mut f = fixture("test-ownership-dlq").await?;

    // Delivery 1 (crasher) + the claim = 2, which reaches the limit.
    f.config.max_deliveries = 2;

    let handler = GatedHandler::new(true);
    deliver_without_ack(&mut f).await?;

    let lock = key("lock", &f);
    let mut other = f.client.get_multiplexed_async_connection().await?;

    let run = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &handler);
    let intrude = async {
        handler.started.notified().await;

        let taken: redis::RedisResult<()> = other.set(&lock, "intruder").await;
        handler.release.notify_one();
        taken
    };

    let (stats, taken) = timeout(Duration::from_secs(10), async {
        tokio::join!(run, intrude)
    })
    .await?;
    taken?;
    let stats = stats?;

    assert_eq!(stats.failed, 1);
    assert_eq!(stats.moved_to_dlq, 0);
    assert_eq!(stats.acked, 0);
    assert_eq!(stats.errors, 0);
    assert_eq!(pending_count(&mut f).await?, 1);

    let dlq_len: usize = f.con.xlen(&f.config.dlq_stream).await?;
    assert_eq!(dlq_len, 0, "a stale worker must not write to the DLQ");

    let _: () = f.con.del(&f.stream).await?;
    let _: () = f.con.del(&lock).await?;
    Ok(())
}

/// Adds an entry whose value is not valid UTF-8.
async fn add_malformed(f: &mut Fixture) -> Result<String, redis::RedisError> {
    redis::cmd("XADD")
        .arg(&f.stream)
        .arg("*")
        .arg("payload")
        // A byte slice is sent as ONE binary argument.
        .arg(&[0xffu8, 0xfe, 0xfd][..])
        .query_async(&mut f.con)
        .await
}

/// The DLQ must hold exactly one entry: original id, a reason and the raw bytes.
async fn assert_quarantined(f: &mut Fixture, original_id: &str) -> TestResult {
    let entries: StreamRangeReply = f.con.xrange_all(&f.config.dlq_stream).await?;
    assert_eq!(entries.ids.len(), 1, "DLQ should hold exactly one entry");

    let entry = &entries.ids[0];

    assert_eq!(
        entry.get::<String>("original_id").as_deref(),
        Some(original_id)
    );
    assert!(
        entry.get::<String>("error").is_some(),
        "reason must be kept"
    );
    assert_eq!(
        entry.map.get("payload"),
        Some(&redis::Value::BulkString(vec![0xff, 0xfe, 0xfd])),
        "the raw bytes must survive"
    );
    Ok(())
}

#[tokio::test]
async fn consumer_quarantines_a_malformed_message() -> TestResult {
    let mut f = fixture("test-malformed-consumer").await?;
    let bad_id = add_malformed(&mut f).await?;

    let probe = Arc::new(Probe::default());
    let token = CancellationToken::new();

    let consumer = run_consumer(
        &f.client,
        f.stream.clone(),
        GROUP.to_string(),
        "c1".to_string(),
        token.clone(),
        probe.clone(),
        f.config.clone(),
    )
    .await?;

    let dlq = f.config.dlq_stream.clone();
    let settled = timeout(Duration::from_secs(5), async {
        loop {
            let dlq_len: usize = f.con.xlen(&dlq).await?;

            if dlq_len == 1 && pending_count(&mut f).await? == 0 {
                break Ok::<(), redis::RedisError>(());
            }

            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    token.cancel();
    consumer.await??;

    assert!(matches!(settled, Ok(Ok(()))), "message was not quarantined");
    assert_eq!(
        probe.calls.load(Ordering::SeqCst),
        1,
        "only the valid message may reach the handler"
    );
    assert_quarantined(&mut f, &bad_id).await?;

    let _: () = f.con.del(&f.stream).await?;
    let _: () = f.con.del(&f.config.dlq_stream).await?;
    Ok(())
}

#[tokio::test]
async fn recovery_quarantines_a_malformed_message() -> TestResult {
    let mut f = fixture("test-malformed-recovery").await?;
    let bad_id = add_malformed(&mut f).await?;
    let probe = Probe::default();

    // A consumer receives both messages and then "crashes".
    let _: redis::Value = redis::cmd("XREADGROUP")
        .arg("GROUP")
        .arg(GROUP)
        .arg("crasher")
        .arg("COUNT")
        .arg(10)
        .arg("STREAMS")
        .arg(&f.stream)
        .arg(">")
        .query_async(&mut f.con)
        .await?;
    sleep(Duration::from_millis(300)).await; // pass min_idle_ms

    let stats = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &probe).await?;

    assert_eq!(
        stats.claimed, 1,
        "only the valid message is a regular entry"
    );
    assert_eq!(stats.processed, 1);
    assert_eq!(stats.quarantined, 1);
    assert_eq!(stats.acked, 2);
    assert_eq!(stats.errors, 0);
    assert_eq!(pending_count(&mut f).await?, 0);
    assert_quarantined(&mut f, &bad_id).await?;

    // The old behaviour: claimed and logged again on every pass, forever.
    sleep(Duration::from_millis(300)).await;
    let again = reclaim_and_process(&f.client, &f.stream, GROUP, "r1", &f.config, &probe).await?;

    assert_eq!(again.claimed, 0);
    assert_eq!(again.quarantined, 0);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);

    let _: () = f.con.del(&f.stream).await?;
    let _: () = f.con.del(&f.config.dlq_stream).await?;
    Ok(())
}
