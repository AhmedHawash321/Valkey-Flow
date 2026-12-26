//! Preloaded consumer benchmark.
//!
//! Measures consumer throughput with all messages already present in the stream
//! before the measurement starts, so producer writes are not included.
//!
//! The benchmark completes when every preloaded message has been ACKed.
//! Consumer time includes worker startup and backlog draining.
//!
//! PowerShell:
//!   $env:MESSAGES=10000
//!   $env:CONSUMERS=1
//!   $env:BATCH_SIZE=1000
//!   cargo bench --bench load_test
//!
//! Metrics (while it runs): http://127.0.0.1:9000/metrics

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use redis::{AsyncCommands, Client, pipe};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use valkey_flow::consumer::worker::run_consumer_with_ack_counter;
use valkey_flow::reliability::config::RecoveryConfig;
use valkey_flow::telemetry::init_metrics;
use valkey_flow::{Message, MessageHandler, ValkeyConfig, create_group};

// ============================================================
// Configuration
// ============================================================

fn env_or(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

// ============================================================
// Benchmark recorder
// ============================================================

struct Recorder {
    // Number of messages that entered the handler.
    processed: AtomicUsize,

    // Time from benchmark start until each message enters the handler.
    // These are handler-start offsets, NOT per-message latency.
    handler_start_offsets_us: Mutex<Vec<u128>>,

    benchmark_start: Instant,
}

impl Recorder {
    fn new(benchmark_start: Instant) -> Self {
        Self {
            processed: AtomicUsize::new(0),
            handler_start_offsets_us: Mutex::new(Vec::new()),
            benchmark_start,
        }
    }

    fn processed_count(&self) -> usize {
        self.processed.load(Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl MessageHandler for Recorder {
    async fn handle(
        &self,
        _message: &Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let offset_us = self.benchmark_start.elapsed().as_micros();

        self.handler_start_offsets_us
            .lock()
            .unwrap()
            .push(offset_us);

        self.processed.fetch_add(1, Ordering::Relaxed);

        Ok(())
    }
}

// ============================================================
// Preload messages
// ============================================================

async fn preload_messages(
    con: &mut redis::aio::MultiplexedConnection,
    stream: &str,
    messages: usize,
    batch_size: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut inserted = 0;

    while inserted < messages {
        let current_batch = (messages - inserted).min(batch_size);
        let mut batch = pipe();

        for _ in 0..current_batch {
            batch
                .cmd("XADD")
                .arg(stream)
                .arg("*")
                .arg("payload")
                .arg("benchmark")
                .ignore();
        }

        let _: () = batch.query_async(con).await?;

        inserted += current_batch;

        println!("preloaded={inserted}/{messages}");
    }

    Ok(())
}

// ============================================================
// Percentile helper
// ============================================================

fn percentile(sorted: &[u128], p: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }

    let index = (sorted.len() - 1) * p / 100;

    // Convert microseconds to milliseconds.
    sorted[index] as f64 / 1000.0
}

// ============================================================
// Main
// ============================================================

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_metrics("127.0.0.1:9000".parse()?)?;

    let messages = env_or("MESSAGES", 10_000);
    let consumers = env_or("CONSUMERS", 4);
    let batch_size = env_or("BATCH_SIZE", 1_000);

    if messages == 0 || consumers == 0 || batch_size == 0 {
        return Err("MESSAGES, CONSUMERS and BATCH_SIZE must be greater than zero".into());
    }

    let client = Client::open(ValkeyConfig::from_env().url.as_str())?;
    let mut con = client.get_multiplexed_async_connection().await?;

    let stream = format!("load-test-{}", std::process::id());

    println!("Preparing benchmark...");
    println!("messages={messages}");
    println!("consumers={consumers}");
    println!("batch_size={batch_size}");

    // The group starts at "0", so it sees every preloaded message.
    create_group(&client, &stream, "load").await?;

    // --------------------------------------------------------
    // Phase 1: preload messages.
    // --------------------------------------------------------

    let preload_start = Instant::now();

    preload_messages(&mut con, &stream, messages, batch_size).await?;

    let preload_elapsed = preload_start.elapsed();

    println!(
        "Preload complete in {:.2} seconds",
        preload_elapsed.as_secs_f64()
    );

    // --------------------------------------------------------
    // Phase 2: consumer benchmark.
    // --------------------------------------------------------

    // The timer starts before worker creation.
    // Therefore, consumer_time includes worker startup and backlog draining.
    let benchmark_start = Instant::now();

    let recorder = Arc::new(Recorder::new(benchmark_start));
    let ack_completed = Arc::new(AtomicUsize::new(0));
    let token = CancellationToken::new();

    let mut workers = Vec::with_capacity(consumers);

    for i in 0..consumers {
        let worker = run_consumer_with_ack_counter(
            &client,
            stream.clone(),
            "load".to_string(),
            format!("c{i}"),
            token.clone(),
            recorder.clone(),
            RecoveryConfig::default(),
            Arc::clone(&ack_completed),
        )
        .await?;

        workers.push(worker);
    }

    // Wait until every message has been ACKed.
    let completion = timeout(Duration::from_secs(300), async {
        while ack_completed.load(Ordering::Relaxed) < messages {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    // Fail immediately on timeout, but stop all workers first.
    if completion.is_err() {
        token.cancel();

        for worker in workers {
            worker.await??;
        }

        return Err("Benchmark timed out before all messages were ACKed".into());
    }

    // Capture the measurement endpoint as soon as all ACKs are confirmed.
    let elapsed = benchmark_start.elapsed();
    let total_acked = ack_completed.load(Ordering::Relaxed);

    // Stop workers after successful completion.
    token.cancel();

    for worker in workers {
        worker.await??;
    }

    // Ensure that the benchmark completed successfully.
    if total_acked != messages {
        return Err(
            format!("Benchmark incomplete: expected {messages} ACKs, got {total_acked}").into(),
        );
    }

    // --------------------------------------------------------
    // Phase 3: results.
    // --------------------------------------------------------

    let processed = recorder.processed_count();

    let mut offsets = recorder.handler_start_offsets_us.lock().unwrap().clone();

    offsets.sort_unstable();

    let throughput = total_acked as f64 / elapsed.as_secs_f64();

    println!();
    println!("========== PRELOADED CONSUMER BENCHMARK ==========");
    println!("messages       = {messages}");
    println!("processed      = {processed}");
    println!("acked          = {total_acked}");
    println!("consumers      = {consumers}");
    println!("preload_time   = {:.2} sec", preload_elapsed.as_secs_f64());
    println!("consumer_time  = {:.2} sec", elapsed.as_secs_f64());
    println!("throughput     = {throughput:.0} msg/s");
    println!();

    println!("Handler start offset (ms):");
    println!("p50 = {:.2}", percentile(&offsets, 50));
    println!("p95 = {:.2}", percentile(&offsets, 95));
    println!("p99 = {:.2}", percentile(&offsets, 99));

    println!("==================================================");
    // Cleanup the benchmark stream.
    let _: usize = con.del(&stream).await?;

    Ok(())
}
