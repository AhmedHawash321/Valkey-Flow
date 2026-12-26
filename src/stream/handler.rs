//! The extension point for business logic.

use crate::message::Message;

/// Processes one message.
///
/// Contract:
/// * `Ok(())`  - the message is done and will be ACKed.
/// * `Err(..)` - the message is NOT ACKed. It stays pending and is retried by
///   the recovery process until `max_deliveries` is reached, after which it is
///   moved to the dead-letter stream.
///
/// Delivery is at-least-once, so `handle` may see the same message more than
/// once. Make the handler idempotent, using `message.id` as the key for
/// external side effects.
#[async_trait::async_trait]
pub trait MessageHandler: Send + Sync {
    async fn handle(
        &self,
        message: &Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}
