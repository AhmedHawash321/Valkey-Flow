//! Dead-letter queue: atomically moves a message that keeps failing.

use redis::aio::MultiplexedConnection;

use super::idempotency::{MessageKeys, record_latency};
use super::types::{ClaimedEntry, RecoveryError};

/// Moves a poisoned message to the DLQ, only if the caller still owns it.
///
/// One Lua script: verify ownership, verify the message is still pending, write
/// the DLQ entry once (deduplicated), then ACK the source.
///
/// Returns `true` only if the source message was ACKed.
pub(crate) async fn move_to_dlq(
    con: &mut MultiplexedConnection,
    keys: &MessageKeys<'_>,
    token: &str,
    dlq_stream: &str,
    entry: &ClaimedEntry,
    error_message: &str,
    dedupe_ttl_ms: u64,
) -> Result<bool, RecoveryError> {
    let marker_key = format!(
        "recovery:dlq-dedupe:{}|{}|{}",
        keys.stream, keys.group, entry.id
    );

    // KEYS: DLQ, source, dedupe marker, in-flight, lock
    // ARGV: group, id, delivery count, error, field/value pairs..., token, TTL
    let script = redis::Script::new(
        r#"
        -- A stale worker must not write or ACK anything.
        local token = ARGV[#ARGV - 1]
        if redis.call("GET", KEYS[4]) ~= token or redis.call("GET", KEYS[5]) ~= token then
            return -1
        end

        if #redis.call("XPENDING", KEYS[2], ARGV[1], ARGV[2], ARGV[2], 1) == 0 then
            return 0
        end

        -- The marker counts only while its DLQ entry still exists.
        local existing = redis.call("GET", KEYS[3])

        if not existing or #redis.call("XRANGE", KEYS[1], existing, existing) == 0 then
            local args = {
                KEYS[1],
                "*",
                "original_id", ARGV[2],
                "delivery_count", ARGV[3],
                "error", ARGV[4]
            }

            for i = 5, #ARGV - 2 do
                table.insert(args, ARGV[i])
            end

            local dlq_id = redis.call("XADD", unpack(args))
            redis.call("SET", KEYS[3], dlq_id, "PX", ARGV[#ARGV])
        end

        return redis.call("XACK", KEYS[2], ARGV[1], ARGV[2])
        "#,
    );

    let mut invocation = script.prepare_invoke();

    invocation
        .key(dlq_stream)
        .key(keys.stream)
        .key(&marker_key)
        .key(&keys.proc)
        .key(&keys.lock);

    invocation
        .arg(keys.group)
        .arg(&entry.id)
        .arg(entry.delivery_count)
        .arg(error_message);

    for (field, value) in &entry.fields {
        invocation.arg(field.as_str()).arg(value.as_str());
    }

    invocation.arg(token).arg(dedupe_ttl_ms);

    let started = std::time::Instant::now();
    let acked: i64 = invocation.invoke_async(con).await?;
    record_latency("move_to_dlq", started);

    if acked > 0 {
        tracing::warn!(id = %entry.id, deliveries = entry.delivery_count, "Moved to DLQ");
    } else {
        tracing::warn!(
            id = %entry.id,
            ownership_lost = acked < 0,
            "DLQ move skipped"
        );
    }

    Ok(acked > 0)
}

/// Moves a message that cannot be parsed to the DLQ, copying its raw fields.
///
/// No handler ever sees such a message, so there is nothing to own. The script
/// is atomic and idempotent: it verifies the message is still pending,
/// deduplicates the DLQ write, copies the raw field/value pairs inside Redis
/// (binary safe), and only then ACKs the source. A second worker racing for
/// the same message finds it no longer pending and writes nothing.
///
/// Returns `true` only if the source message was ACKed.
pub(crate) async fn quarantine(
    con: &mut MultiplexedConnection,
    stream: &str,
    group: &str,
    dlq_stream: &str,
    id: &str,
    reason: &str,
    dedupe_ttl_ms: u64,
) -> Result<bool, RecoveryError> {
    let marker_key = format!("recovery:dlq-dedupe:{stream}|{group}|{id}");

    // KEYS: DLQ, source, dedupe marker
    // ARGV: group, id, reason, dedupe TTL
    let script = redis::Script::new(
        r#"
        if #redis.call("XPENDING", KEYS[2], ARGV[1], ARGV[2], ARGV[2], 1) == 0 then
            return 0
        end

        -- The marker counts only while its DLQ entry still exists.
        local existing = redis.call("GET", KEYS[3])

        if not existing or #redis.call("XRANGE", KEYS[1], existing, existing) == 0 then
            local entry = redis.call("XRANGE", KEYS[2], ARGV[2], ARGV[2])

            local args = { KEYS[1], "*", "original_id", ARGV[2], "error", ARGV[3] }

            -- Copy the raw field/value pairs.
            if #entry > 0 then
                for _, item in ipairs(entry[1][2]) do
                    table.insert(args, item)
                end
            end

            local dlq_id = redis.call("XADD", unpack(args))
            redis.call("SET", KEYS[3], dlq_id, "PX", ARGV[4])
        end

        return redis.call("XACK", KEYS[2], ARGV[1], ARGV[2])
        "#,
    );

    let started = std::time::Instant::now();
    let acked: i64 = script
        .key(dlq_stream)
        .key(stream)
        .key(&marker_key)
        .arg(group)
        .arg(id)
        .arg(reason)
        .arg(dedupe_ttl_ms)
        .invoke_async(con)
        .await?;
    record_latency("quarantine", started);

    if acked > 0 {
        metrics::counter!("valkey_flow_malformed_total").increment(1);
        metrics::counter!("valkey_flow_dlq_total").increment(1);
        tracing::warn!(id = %id, reason = %reason, "Malformed message moved to DLQ");
    }

    Ok(acked > 0)
}
