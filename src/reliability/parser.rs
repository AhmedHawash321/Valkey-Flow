//! Helpers that convert raw Redis replies (`redis::Value`) into Rust types.
//!
//! When we send a hand-built command with `redis::cmd(...)` (XAUTOCLAIM,
//! XPENDING...), the client does not know the reply shape, so it gives us the
//! generic `Value` tree. This file turns that tree into strings, numbers, and
//! `ClaimedEntry` values, and returns `RecoveryError::Protocol` whenever the
//! reply does not look the way we expect.
//!
//! None of these functions talk to Redis. They are pure and easy to unit test.

use std::collections::HashMap;

use redis::Value;

use super::types::{ClaimedEntry, RecoveryError};

/// Converts a Redis string-like value into a Rust `String`.
///
/// Redis normally answers with a `BulkString` (raw bytes). Short status replies
/// arrive as `SimpleString`. Anything else is a protocol error.
///
/// Fails if the bytes are not valid UTF-8, for example when a producer wrote
/// binary data into the stream.
pub(crate) fn value_to_string(value: &Value) -> Result<String, RecoveryError> {
    match value {
        // Raw bytes: we must check that they are valid UTF-8.
        Value::BulkString(bytes) => {
            String::from_utf8(bytes.clone()).map_err(|e| RecoveryError::Protocol(e.to_string()))
        }

        // Already text.
        Value::SimpleString(value) => Ok(value.clone()),

        _ => Err(RecoveryError::Protocol("Expected a string value".into())),
    }
}

/// Converts a Redis value into a non-negative integer (`u64`).
///
/// Redis may send numbers either as a real integer (`Int`) or as a decimal
/// string inside a `BulkString`, so both forms are accepted. Negative numbers
/// are rejected because every counter we read (delivery count, idle time) is
/// never negative.
pub(crate) fn value_to_u64(value: &Value) -> Result<u64, RecoveryError> {
    match value {
        // Real integer reply. The guard rejects negative numbers, which makes
        // the `as u64` cast below safe.
        Value::Int(number) if *number >= 0 => Ok(*number as u64),

        // Number encoded as text: first decode the bytes, then parse the digits.
        Value::BulkString(bytes) => {
            let value = String::from_utf8(bytes.clone()).map_err(|e| {
                RecoveryError::Protocol(format!(
                    "Invalid UTF-8 in numeric field (raw={:?}): {}",
                    bytes, e
                ))
            })?;

            value.parse::<u64>().map_err(|e| {
                RecoveryError::Protocol(format!("Failed to parse numeric field {:?}: {}", value, e))
            })
        }

        // Include the offending value in the message to make debugging easier.
        other => Err(RecoveryError::Protocol(format!(
            "Expected a non-negative integer, got {:?}",
            other
        ))),
    }
}

/// Returns the items of a Redis array reply as a slice.
///
/// It borrows the data (no copy). The slice lives as long as the `Value` it
/// came from.
pub(crate) fn value_to_array(value: &Value) -> Result<&[Value], RecoveryError> {
    match value {
        Value::Array(items) => Ok(items.as_slice()),

        _ => Err(RecoveryError::Protocol("Expected an array response".into())),
    }
}

/// Parses one entry from the XAUTOCLAIM reply into a [`ClaimedEntry`].
///
/// Expected shape of one entry:
///
/// ```text
/// [ message_id, [ field1, value1, field2, value2, ... ] ]
/// ```
///
/// XAUTOCLAIM does not report the delivery count in this structure, so
/// `delivery_count` is set to `0` here. `claim_stale` fills in the real value
/// afterwards from XPENDING.
///
/// Fails if the entry has the wrong shape or if any ID/field/value is not valid
/// UTF-8. The caller (`claim_stale`) logs and skips such entries so that one bad
/// message cannot block the whole recovery run.
pub(crate) fn parse_claimed_entry(value: &Value) -> Result<ClaimedEntry, RecoveryError> {
    let parts = value_to_array(value)?;

    // We need at least the ID and the field list.
    if parts.len() < 2 {
        return Err(RecoveryError::Protocol("Invalid XAUTOCLAIM entry".into()));
    }

    let id = value_to_string(&parts[0])?;
    let field_data = value_to_array(&parts[1])?;

    // Fields come as a flat list: key, value, key, value, ... so the length
    // must be even, otherwise one key has no value.
    if field_data.len() % 2 != 0 {
        return Err(RecoveryError::Protocol(
            "Incomplete field-value pair".into(),
        ));
    }

    let mut fields = HashMap::new();

    // `as_chunks::<2>()` splits the flat list into `[key, value]` pairs at
    // compile-time-known size. The length was checked to be even above, so the
    // second element of the returned tuple (the remainder) is always empty and
    // can be ignored.
    let (pairs, _remainder) = field_data.as_chunks::<2>();

    for [field_name, field_value] in pairs {
        fields.insert(value_to_string(field_name)?, value_to_string(field_value)?);
    }

    Ok(ClaimedEntry {
        id,
        fields,
        // Placeholder. The real number comes from XPENDING later.
        delivery_count: 0,
    })
}

/// Best-effort extraction of the message ID from a raw XAUTOCLAIM entry.
///
/// Used when the full entry cannot be parsed, so the message can still be
/// identified (and quarantined) by its ID. Stream IDs are plain ASCII.
pub(crate) fn entry_id(value: &Value) -> Option<String> {
    value_to_array(value)
        .ok()?
        .first()
        .and_then(|id| value_to_string(id).ok())
}
