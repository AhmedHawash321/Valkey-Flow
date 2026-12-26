//! The message type shared by the consumer and the recovery pipeline.

use std::collections::HashMap;

use redis::streams::StreamId;

/// A single stream entry delivered to a [`MessageHandler`](crate::stream::handler::MessageHandler).
#[derive(Debug, Clone)]
pub struct Message {
    /// Stream entry ID. Stable across redeliveries, so it is the right
    /// idempotency key for calls to external systems.
    pub id: String,

    /// Field/value pairs written by the producer with XADD.
    pub fields: HashMap<String, String>,

    /// How many times this entry was delivered (`1` on first delivery).
    pub delivery_count: u64,
}

impl Message {
    /// Builds a message from a raw XREADGROUP entry.
    ///
    /// Fails if any value is not a valid UTF-8 string, so a handler never sees
    /// a message with silently missing fields.
    pub(crate) fn from_stream_id(entry: &StreamId, delivery_count: u64) -> Result<Self, String> {
        let mut fields = HashMap::with_capacity(entry.map.len());

        for key in entry.map.keys() {
            let value = entry
                .get::<String>(key)
                .ok_or_else(|| format!("field {key:?} is not valid UTF-8"))?;

            fields.insert(key.clone(), value);
        }

        Ok(Self {
            id: entry.id.clone(),
            fields,
            delivery_count,
        })
    }
}
