<div align="center">

# VALKEY-FLOW

### Reliable message processing on Valkey Streams, in Rust

[![CI](https://github.com/AhmedHawash321/valkey-flow/actions/workflows/rust-tests.yml/badge.svg)](https://github.com/AhmedHawash321/valkey-flow/actions/workflows/rust-tests.yml)
[![Rust](https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white)](https://rust-lang.org)
[![Tokio](https://img.shields.io/badge/Tokio-async-informational?style=for-the-badge)](https://tokio.rs)
[![Valkey](https://img.shields.io/badge/Valkey_8.1-Streams-6983FF?style=for-the-badge)](https://valkey.io)
[![Prometheus](https://img.shields.io/badge/Prometheus-metrics-E6522C?style=for-the-badge&logo=prometheus&logoColor=white)](https://prometheus.io)
[![Docker](https://img.shields.io/badge/Docker-2496ED?style=for-the-badge&logo=docker&logoColor=white)](https://docker.com)

A Rust library that turns **Valkey / Redis Streams** into a reliable work queue: handler-based consumers, crash recovery, bounded retries, idempotent processing and a dead-letter queue. The main failure scenarios are covered by integration tests against a real Valkey instance.

[Features](#-features) · [Architecture](#-architecture) · [Getting Started](#-getting-started) · [Configuration](#-configuration) · [Performance](#-performance) · [Problems Solved](#-problems-found-and-fixed) · [Testing](#-testing) · [Limitations](#-limitations)

</div>

---

## 🎯 The Problem

Consumer groups give you a *pending entries list* (PEL): messages delivered but not yet acknowledged. They do **not** give you the logic around it:

- A consumer dies before `XACK`, and the message stays pending, owned by a dead consumer.
- A handler always fails, and the message is retried forever.
- Two workers pick up the same message, and the side effect happens twice.
- A payload cannot be parsed, and it sits in the PEL unnoticed.

`valkey-flow` implements that missing layer and documents what it does **not** guarantee.

---

## ✨ Features

- **Handler-based consumers**: implement `MessageHandler`; reading, ACKing and shutdown are handled for you.
- **ACK only after success**, with batched reads (`COUNT 16`).
- **Crash recovery** with `XAUTOCLAIM` in a background loop.
- **Bounded retries** and an **atomic dead-letter move**.
- **Malformed message quarantine**: unparsable entries go to the DLQ with their raw payload; the handler never sees partial data.
- **Idempotency and locking** with an ownership token, plus **lease renewal** while the handler runs. The handler is cancelled if ownership is lost.
- **Reconnection** with exponential backoff (consumer and recovery loop).
- **Graceful shutdown**: the current message finishes; the rest of the batch stays pending.
- **Prometheus metrics**, structured logs, config validation and a load test.

---

## 🧩 Architecture

```mermaid
flowchart LR
    P[Producer<br/>XADD] --> S[(Valkey Stream)]
    S --> G1[Group: email]
    S --> G2[Group: analytics]
    G1 --> C1[Consumer 1]
    G1 --> C2[Consumer 2]
    G2 --> C3[Consumer 3]
    C1 --> H[MessageHandler]
    C2 --> H
    C3 --> H
    R[Recovery loop<br/>XAUTOCLAIM] -->|claims idle messages| G1
    R --> H
    R -->|after max_deliveries| D[(Dead-letter stream)]
    C1 -->|malformed| D
```

Consumers in one group split the work. Different groups each receive every message.

### The per-message protocol

Regular consumers and recovery share the same steps:

1. **Claim** (one Lua script): skip if the message is no longer pending; only ACK if it is already done; skip if another worker owns it; otherwise take the lock and in-flight marker.
2. **Handle**: run under `handler_timeout_secs`, while a separate heartbeat renews the lease.
3. **Finish** (one Lua script): verify ownership, set the done marker, `XACK`, release.
4. **On failure**: move to the DLQ if `delivery_count >= max_deliveries`, then release.

A successful message costs one claim and one finish round trip, plus its share of a batched read.

```mermaid
sequenceDiagram
    participant A as Consumer A
    participant V as Valkey
    participant R as Recovery loop
    participant H as Handler
    A->>V: XREADGROUP (m1 becomes pending)
    A->>V: claim m1
    Note over A: crashes during the handler
    Note over V: lease expires
    R->>V: XAUTOCLAIM
    R->>V: claim m1
    R->>H: handle(m1)
    H-->>R: Ok
    R->>V: finish (done + XACK + release)
```

### Redis keys

| Key | Purpose |
|---|---|
| `recovery:lock:{stream}\|{group}\|{id}` | Mutual exclusion for one message |
| `recovery:proc:{stream}\|{group}\|{id}` | In-flight marker (owner token) |
| `recovery:done:{stream}\|{group}\|{id}` | Completion marker |
| `recovery:dlq-dedupe:{stream}\|{group}\|{id}` | Prevents duplicate DLQ writes |

### Guarantees and non-guarantees

| Guaranteed | Not guaranteed |
|---|---|
| At-least-once delivery | Exactly-once external side effects |
| A consumer crash leaves the message pending | Ordering across consumers |
| Completed messages are skipped while the done marker lives | Redis Cluster support |
| A stale owner cannot commit or move to the DLQ | Durability beyond Valkey's own persistence |

Make handlers idempotent and use `message.id` as the key for external calls.

---

## 🚀 Getting Started

Requirements: Rust **1.88+** and Docker.

```bash
git clone https://github.com/AhmedHawash321/valkey-flow.git
cd valkey-flow
docker compose up -d
cargo test
cargo run --example multiple_consumers
```

The connection URL comes from `VALKEY_URL` (default `redis://127.0.0.1:6379`); `.env` files are supported.

### Quick start

```rust
use std::sync::Arc;

use redis::Client;
use tokio_util::sync::CancellationToken;
use valkey_flow::reliability::config::RecoveryConfig;
use valkey_flow::{Message, MessageHandler, create_group, run_consumer, spawn_recovery_loop};

struct EmailHandler;

#[async_trait::async_trait]
impl MessageHandler for EmailHandler {
    async fn handle(
        &self,
        message: &Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("sending email for {:?}", message.fields);
        Ok(()) // Ok = ACK. Err = retried, then moved to the DLQ.
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::open("redis://127.0.0.1:6379")?;
    let (stream, group) = ("orders", "email-workers");
    create_group(&client, stream, group).await?;

    let token = CancellationToken::new();
    let handler = Arc::new(EmailHandler);
    let config = RecoveryConfig::default();

    let worker = run_consumer(
        &client,
        stream.into(),
        group.into(),
        "worker-1".into(),
        token.clone(),
        handler.clone(),
        config.clone(),
    )
    .await?;

    // Use a name different from every regular consumer.
    let recovery = spawn_recovery_loop(
        client.clone(),
        stream.into(),
        group.into(),
        "worker-1-recovery".into(),
        config,
        handler,
        token.clone(),
    )?;

    tokio::signal::ctrl_c().await?;
    token.cancel();
    worker.await??;
    recovery.await?;
    Ok(())
}
```

### Durability

For a queue, enable the append-only file (`valkey-server --appendonly yes`). With the default `appendfsync everysec`, about one second of writes can still be lost on a server crash.

---

## 🔧 Configuration

| Field | Default | Meaning |
|---|---|---|
| `max_claim` | 10 | Upper bound of claims per pass (also capped by `max_concurrent`) |
| `min_idle_ms` | 30 000 | Idle time before recovery may claim |
| `max_deliveries` | 5 | Deliveries (not failures) before the DLQ |
| `lock_ttl_ms` | 60 000 | Lease of the lock |
| `in_flight_ttl_ms` | 60 000 | Lease of the in-flight marker |
| `done_ttl_ms` | 24 h | How long completed messages are remembered |
| `dlq_stream` | `dead-letter-stream` | Must differ from the source stream |
| `dlq_dedupe_ttl_ms` | 7 d | DLQ deduplication window |
| `handler_timeout_secs` | 30 | Longer handlers count as failed |
| `normal_consumer_max_processing_ms` | 5 000 | Worst-case handler time of a consumer |
| `max_concurrent` | 4 | Parallel entries per recovery pass |
| `run_interval_ms` | 10 000 | Pause between recovery passes |

Validation rejects zero values, unequal lock and in-flight TTLs, leases shorter than 2 × the handler timeout, and `min_idle_ms` below 2 × the consumer processing time.

**Batching rule:** a batched message waits while earlier ones run. Keep `min_idle_ms` well above 16 × your longest handler time.

After a crash, recovery takes roughly `max(min_idle_ms, lock_ttl_ms)` plus up to one `run_interval_ms` (about 70 s with defaults).

---

## 📈 Observability

```rust
valkey_flow::init_metrics("127.0.0.1:9000".parse()?)?; // serves /metrics
```

| Metric | Description |
|---|---|
| `valkey_flow_processed_total` / `acked_total` | Successful and ACKed messages |
| `valkey_flow_failed_total` / `timed_out_total` | Handler failures and timeouts |
| `valkey_flow_dlq_total` / `dlq_errors_total` | DLQ moves and failed moves |
| `valkey_flow_reclaimed_total` | Messages claimed by recovery |
| `valkey_flow_lock_busy_total` / `ownership_lost_total` | Contention and lost leases |
| `valkey_flow_pending` / `dlq_size` | Queue gauges, sampled by recovery passes |
| `valkey_flow_handler_seconds` / `recovery_seconds` / `redis_seconds` | Latency histograms |

All names start with `valkey_flow_`. Message IDs are never used as labels.

---

## ⚡ Performance

Draining a preloaded backlog of 10,000 messages, 16 consumers, no-op handler, median of 5 runs. The timer stops when every message is ACKed.

| `XREADGROUP COUNT` | Median | Range |
|---:|---:|---:|
| 1 | 6,723 msg/s | 6,236 – 6,905 |
| 16 | 9,429 msg/s | 8,276 – 9,949 |

Batching gave about **40% more throughput** in this setup.

**Environment:** Windows on ARM64, Valkey 8.1.2 in Docker, release build. These figures were taken before the final pending check and lease renewal changes, and real handlers will be slower.

<img src="assets/count%20fn.png" width="900" alt="XREADGROUP COUNT 16 in worker.rs" />

<img src="assets/result%20for%20count%20%281%29%2016%20users.png" width="700" alt="One run with COUNT 1 and 16 consumers: 6,774 msg/s" />

<img src="assets/Highest%20result%20of%20count%2816%29%20for%2016%20users.png" width="700" alt="Best run with COUNT 16 and 16 consumers: 9,949 msg/s" />

### How we got there

| Stage | Throughput (16 consumers) | What limited it |
|---|---:|---|
| First benchmark | ~1,610 msg/s | The benchmark producer sent one `XADD` at a time |
| Preloaded backlog, `COUNT 1` | ~6,700 msg/s | One read round trip per message |
| Preloaded backlog, `COUNT 16` | ~9,400 msg/s | Claim and finish round trips |

The first figure used a **different benchmark**, so the jump from 1,610 is mostly a measurement fix, not a library speed-up. Only the `COUNT 1` and `COUNT 16` rows are a like-for-like comparison.

<img src="assets/first%20test%201610.jpeg" width="900" alt="First benchmark: 1,610 msg/s with 16 consumers" />

<img src="assets/load_test.png" width="900" alt="First benchmark runs with 4, 1, 8 and 16 consumers" />

```bash
# PowerShell
$env:CONSUMERS=16; cargo bench --bench load_test
# bash
CONSUMERS=16 cargo bench --bench load_test
```

---

## 🩺 Problems Found and Fixed

| Problem | Fix |
|---|---|
| Consumer and recovery used different protocols, so both could handle one message | One shared protocol for both |
| Six round trips per successful message | Merged into `claim` and `finish` Lua scripts |
| A long handler could outlive its lease | Heartbeat renewal, and cancellation when ownership is lost |
| A slow renewal could stall the handler | Renewal runs as a separate future with a timeout |
| A stale worker could move a message to the DLQ | The DLQ script checks the ownership token |
| With `COUNT 16`, a message removed while waiting in the batch was still handled | `claim` checks the message is still pending |
| Malformed messages stayed pending forever | Quarantine: move the raw payload to the DLQ, then ACK |
| One `XREADGROUP` error stopped the consumer | Reconnect with exponential backoff |
| The benchmark measured the producer instead of the consumers | Preload the backlog and time until the last ACK |

The fixes for stale batched messages, ownership at commit time and reconnection were checked by **removing the fix and watching the test fail**.

<img src="assets/quarantine_test.png" width="900" alt="Quarantine call sites in the source" />

<img src="assets/test%20After%20changing%20err%20to%20return%20Err%28error%29%20in%20worker.rs.png" width="900" alt="Reconnect test failing when the consumer returns on a read error" />

---

## 🧪 Testing

```bash
docker compose up -d
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

**19 integration tests** against a real Valkey:

| File | Tests | Covers |
|---|---:|---|
| `consumer_tests.rs` | 5 | Consumption, crash before ACK, `XAUTOCLAIM`, recovery, poison message |
| `recovery_tests.rs` | 11 | Idempotency, races, timeout, lost ownership, stale batch entry, quarantine |
| `reconnect_tests.rs` | 1 | Consumer survives a dropped connection |
| `latency_tests.rs` | 1 | A paused server during renewal does not stall the handler |
| `metrics_tests.rs` | 1 | Counters match what happened |

<img src="assets/reconnect_test.png" width="900" alt="Reconnect test passing" />

<img src="assets/latency_test.png" width="900" alt="Latency test passing" />

### Test isolation

`reconnect_tests` and `latency_tests` inject faults with `CLIENT KILL` and `CLIENT PAUSE`, which affect a whole server, not just the test that sends them. They therefore run against a **separate Valkey instance on port 6380** (`CHAOS_VALKEY_URL`, default `redis://127.0.0.1:6380`), while the other tests use port 6379. `docker compose up -d` and CI start both.

By default, Cargo runs integration test binaries one after another. That does not protect against a second test process, a parallel test runner or another CI job using the same Valkey instance, which could be disrupted and fail at random. The two fault-injection tests share port 6380, so do not run them at the same time.

**Run the tests only against local, disposable instances.**

---

## 🚧 Limitations

- Standalone Valkey / Redis only; no Cluster support.
- At-least-once: handlers must be idempotent.
- Each consumer handles one message at a time. Add consumers for parallelism.
- Cancellation happens at `.await` points; blocking code is not interrupted.
- The consumer retries every read error, including permanent ones such as a deleted group.
- Publishing has no retry.
- `delivery_count` includes claims, not only failures.
- No stream trimming; configure `MAXLEN` / `XTRIM` yourself.

### Roadmap

- [ ] Configurable batch size
- [ ] Concurrent processing inside one consumer
- [ ] Stop on permanent read errors
- [ ] Retry delay with backoff
- [ ] Redis Cluster support

---

## 📁 Project Structure

```
valkey-flow/
├── src/
│   ├── consumer/worker.rs     # Read, claim, handle, reconnect, shutdown
│   ├── producer/writer.rs     # XADD helper
│   ├── stream/                # create_group, MessageHandler
│   ├── reliability/           # config, idempotency, retry, recovery, runner
│   ├── message.rs
│   └── telemetry.rs
├── examples/
├── tests/
├── benches/load_test.rs
└── docker-compose.yml
```

---

## 🤝 Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## 📄 License

MIT © 2026 Ahmed Hawash

---

<div align="center">

Built in Cairo, Egypt

**[GitHub](https://github.com/AhmedHawash321)** · **[LinkedIn](https://www.linkedin.com/in/ahmed-hawash-21b992149/)**

</div>