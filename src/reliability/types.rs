//! Shared data types for the reliability module.
//!
//! This file contains no Redis logic. It only defines the vocabulary the other
//! files use to talk to each other:
//!
//! * [`RecoveryError`]   - every error the recovery code can return.
//! * [`ClaimedEntry`]    - one stream message that recovery has taken over.
//! * [`ClaimResult`]     - everything one XAUTOCLAIM pass produced.
//! * [`RecoveryStats`]   - counters describing what one recovery run did.
//! * [`MessageHandler`]  - the trait the user implements to process a message.

// The message type and the handler trait are shared with the regular consumer,
// so they are defined once, outside of `reliability`, and re-exported here.
// Do NOT define them again in this file: two traits with the same name are two
// different traits, and a handler would only work with one of them.
pub use crate::message::Message;
pub use crate::stream::handler::MessageHandler;

/// Entry type used by recovery. Alias of the shared [`Message`].
pub type ClaimedEntry = Message;

// ============================================================
// Errors
// ============================================================

/// All errors that the recovery code can return.
///
/// `thiserror` generates the `Display` and `Error` implementations from the
/// `#[error(...)]` attributes, so we do not write them by hand.
#[derive(Debug, thiserror::Error)]
pub enum RecoveryError {
    /// A Redis/Valkey call failed (network error, wrong type, script error...).
    ///
    /// `#[from]` lets the `?` operator convert a `redis::RedisError` into this
    /// variant automatically.
    #[error("Redis error: {0}")]
    Redis(#[from] redis::RedisError),

    /// Redis answered, but the reply did not have the shape we expected
    /// (for example, an array was expected and a string came back).
    #[error("Invalid Redis response: {0}")]
    Protocol(String),

    /// The `RecoveryConfig` contains an invalid or unsafe combination of values.
    #[error("Invalid configuration: {0}")]
    Config(String),

    /// The worker no longer owns the in-flight marker of a message.
    ///
    /// This happens when the marker expired (TTL) while the handler was still
    /// running and another worker took over. The handler result must then be
    /// discarded instead of being committed.
    #[error("Lost ownership while processing message: {0}")]
    OwnershipLost(String),
}

// ============================================================
// Data structures
// ============================================================

/// The outcome of one `claim_stale` call.
#[derive(Debug, Default)]
pub struct ClaimResult {
    /// Messages that were claimed successfully and are ready to be processed.
    pub entries: Vec<ClaimedEntry>,

    /// Pending IDs whose stream entries were deleted (XDEL or trimming). There
    /// is no payload left to process.
    pub deleted_ids: Vec<String>,

    /// Entries that were claimed but disappeared from the PEL before their
    /// delivery count could be read, usually because another worker ACKed them
    /// in the meantime. They are skipped, not treated as an error.
    pub vanished_ids: Vec<String>,

    /// Entries whose raw XAUTOCLAIM reply could not be converted into a
    /// `ClaimedEntry` (for example, because a field contains invalid UTF-8).
    ///
    /// Each item contains the message ID and the parsing error. These entries
    /// must be handled separately because they cannot safely enter the normal
    /// message-processing pipeline.
    ///
    /// This collection only records parsing failures. It does not itself move
    /// messages to a quarantine stream or ACK them.
    pub unparsable: Vec<(String, String)>,
}

// ============================================================
// Recovery statistics
// ============================================================

/// Counters describing what one `reclaim_and_process` run did.
///
/// Useful for logging, metrics, and for asserting behaviour in tests.
#[derive(Debug, Default)]
pub struct RecoveryStats {
    /// Messages returned by XAUTOCLAIM and eligible for processing.
    pub claimed: usize,
    /// Pending IDs whose stream entries no longer exist.
    pub deleted: usize,
    /// Claimed entries that were ACKed by someone else before we processed them.
    pub vanished: usize,

    /// Messages whose handler succeeded and whose completion was committed.
    pub processed: usize,
    /// Messages whose handler returned an error or timed out.
    pub failed: usize,
    /// Messages moved to the dead-letter stream after too many deliveries.
    pub moved_to_dlq: usize,

    /// Skipped because another worker holds the per-message lock.
    pub skipped_locked: usize,
    /// Skipped because the message was already completed earlier
    /// (it is only ACKed, the handler does not run again).
    pub skipped_idempotent: usize,
    /// Skipped because another worker currently has the message in flight.
    pub skipped_in_flight: usize,

    /// Messages for which XACK actually removed an entry from the PEL.
    pub acked: usize,
    /// Handlers that exceeded `handler_timeout_secs`.
    pub timed_out: usize,

    /// Infrastructure and processing errors (Redis failures, etc.).
    pub errors: usize,

    /// The handler succeeded, but the in-flight marker had already been lost,
    /// so completion was NOT committed and the message stays pending.
    pub succeeded_but_ownership_lost: usize,

    /// Messages moved to the DLQ because they could not be parsed.
    pub quarantined: usize,
}
