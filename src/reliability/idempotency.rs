//! Distributed lock + idempotency, shared by the consumer and recovery.
//!
//! Redis keys used (all end with `stream|group|message_id`):
//!
//! * `recovery:lock:...` - mutual-exclusion lock, stores the owner's token.
//! * `recovery:proc:...` - in-flight marker, stores the same token.
//! * `recovery:done:...` - the message completed successfully.
//!
//! Every attempt uses one random token. Commit and release check it, so a worker
//! whose TTL expired can never delete or commit what now belongs to another one.
//!
//! Each step is one Lua script: atomic, and only one network round trip.

use redis::aio::MultiplexedConnection;

use super::types::RecoveryError;

/// The stream, group and Redis keys of one message.
pub(crate) struct MessageKeys<'a> {
    pub(crate) stream: &'a str,
    pub(crate) group: &'a str,
    id: &'a str,
    done: String,
    pub(crate) proc: String,
    pub(crate) lock: String,
}

impl<'a> MessageKeys<'a> {
    pub(crate) fn new(stream: &'a str, group: &'a str, id: &'a str) -> Self {
        let suffix = format!("{stream}|{group}|{id}");

        Self {
            stream,
            group,
            id,
            done: format!("recovery:done:{suffix}"),
            proc: format!("recovery:proc:{suffix}"),
            lock: format!("recovery:lock:{suffix}"),
        }
    }
}

/// Result of trying to start processing a message.
pub(crate) enum Claim {
    /// Another worker holds the lock. Nothing was changed.
    Locked,
    /// Completed earlier. The script already ACKed it (`acked` entries removed).
    AlreadyDone { acked: i64 },
    /// An in-flight marker exists. Nothing was changed.
    InFlight,
    /// We now own the lock and the in-flight marker. Run the handler.
    Proceed,
    /// No longer pending (ACKed or moved to the DLQ by someone else).
    Gone,
}

/// Checks the done marker, the lock and the in-flight marker, and takes
/// ownership only when the message can be processed.
pub(crate) async fn claim(
    con: &mut MultiplexedConnection,
    keys: &MessageKeys<'_>,
    token: &str,
    lock_ttl_ms: u64,
    in_flight_ttl_ms: u64,
) -> Result<Claim, RecoveryError> {
    // KEYS: done, in-flight, lock, stream
    // ARGV: token, lock TTL, in-flight TTL, group, message ID
    let script = redis::Script::new(
        r#"
        -- Someone else may have ACKed it while it waited in our batch.
        if #redis.call("XPENDING", KEYS[4], ARGV[4], ARGV[5], ARGV[5], 1) == 0 then
            return {"gone", 0}
        end

        if redis.call("EXISTS", KEYS[1]) == 1 then
            return {"done", redis.call("XACK", KEYS[4], ARGV[4], ARGV[5])}
        end

        if redis.call("EXISTS", KEYS[3]) == 1 then
            return {"locked", 0}
        end

        if redis.call("EXISTS", KEYS[2]) == 1 then
            return {"inflight", 0}
        end

        redis.call("SET", KEYS[3], ARGV[1], "PX", ARGV[2])
        redis.call("SET", KEYS[2], ARGV[1], "PX", ARGV[3])

        return {"proceed", 0}
        "#,
    );

    let started = std::time::Instant::now();
    let (outcome, acked): (String, i64) = script
        .key(&keys.done)
        .key(&keys.proc)
        .key(&keys.lock)
        .key(keys.stream)
        .arg(token)
        .arg(lock_ttl_ms)
        .arg(in_flight_ttl_ms)
        .arg(keys.group)
        .arg(keys.id)
        .invoke_async(con)
        .await?;
    record_latency("claim", started);

    match outcome.as_str() {
        "locked" => Ok(Claim::Locked),
        "done" => Ok(Claim::AlreadyDone { acked }),
        "inflight" => Ok(Claim::InFlight),
        "proceed" => Ok(Claim::Proceed),
        "gone" => Ok(Claim::Gone),
        other => Err(RecoveryError::Protocol(format!(
            "Unexpected claim outcome: {other}"
        ))),
    }
}

/// Commits a success: done marker, XACK, and removal of both ownership keys.
///
/// Returns `None` if ownership was lost (nothing is written or ACKed),
/// otherwise the number of entries ACKed.
pub(crate) async fn finish(
    con: &mut MultiplexedConnection,
    keys: &MessageKeys<'_>,
    token: &str,
    done_ttl_ms: u64,
) -> Result<Option<i64>, RecoveryError> {
    // KEYS: done, in-flight, lock, stream
    // ARGV: token, done TTL, group, message ID
    let script = redis::Script::new(
        r#"
        if redis.call("GET", KEYS[2]) ~= ARGV[1]
            or redis.call("GET", KEYS[3]) ~= ARGV[1] then
            return -1
        end

        redis.call("SET", KEYS[1], "1", "PX", ARGV[2])
        local acked = redis.call("XACK", KEYS[4], ARGV[3], ARGV[4])
        redis.call("DEL", KEYS[2])

        if redis.call("GET", KEYS[3]) == ARGV[1] then
            redis.call("DEL", KEYS[3])
        end

        return acked
        "#,
    );

    let started = std::time::Instant::now();
    let result: i64 = script
        .key(&keys.done)
        .key(&keys.proc)
        .key(&keys.lock)
        .key(keys.stream)
        .arg(token)
        .arg(done_ttl_ms)
        .arg(keys.group)
        .arg(keys.id)
        .invoke_async(con)
        .await?;
    record_latency("finish", started);

    Ok((result >= 0).then_some(result))
}

/// Gives up ownership without committing: deletes the in-flight marker and the
/// lock, each only if it still holds our token.
pub(crate) async fn release(
    con: &mut MultiplexedConnection,
    keys: &MessageKeys<'_>,
    token: &str,
) -> Result<(), RecoveryError> {
    let script = redis::Script::new(
        r#"
        for _, key in ipairs(KEYS) do
            if redis.call("GET", key) == ARGV[1] then
                redis.call("DEL", key)
            end
        end

        return 0
        "#,
    );

    let _: i64 = script
        .key(&keys.proc)
        .key(&keys.lock)
        .arg(token)
        .invoke_async(con)
        .await?;

    Ok(())
}

/// Extends the lease (both keys) if both still hold our token.
///
/// Returns `false` if ownership was lost.
pub(crate) async fn renew(
    con: &mut MultiplexedConnection,
    keys: &MessageKeys<'_>,
    token: &str,
    ttl_ms: u64,
) -> Result<bool, RecoveryError> {
    let script = redis::Script::new(
        r#"
        if redis.call("GET", KEYS[1]) ~= ARGV[1] or redis.call("GET", KEYS[2]) ~= ARGV[1] then
            return 0
        end

        redis.call("PEXPIRE", KEYS[1], ARGV[2])
        redis.call("PEXPIRE", KEYS[2], ARGV[2])

        return 1
        "#,
    );

    let renewed: i64 = script
        .key(&keys.proc)
        .key(&keys.lock)
        .arg(token)
        .arg(ttl_ms)
        .invoke_async(con)
        .await?;

    Ok(renewed == 1)
}

/// Records how long one Redis operation took.
pub(crate) fn record_latency(op: &'static str, started: std::time::Instant) {
    metrics::histogram!("valkey_flow_redis_seconds", "op" => op)
        .record(started.elapsed().as_secs_f64());
}
