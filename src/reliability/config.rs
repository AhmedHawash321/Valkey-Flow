//! Configuration for the recovery process, plus validation of unsafe settings.
//!
//! Many values here depend on each other (a lock must outlive the handler, the
//! idle threshold must exceed normal processing time...). `validate()` checks
//! those relationships once, before any Redis call, so a bad configuration fails
//! fast instead of causing duplicate processing in production.

use super::types::RecoveryError;

/// Settings for one recovery worker.
///
/// Time values ending in `_ms` are milliseconds; `_secs` are seconds.
#[derive(Debug, Clone)]
pub struct RecoveryConfig {
    /// Maximum number of messages claimed per recovery run.
    ///
    /// Tip: keep it close to `max_concurrent`. Messages that are claimed but wait
    /// for a free slot keep getting "older", and another recovery worker could
    /// claim them again, which increases `delivery_count` unfairly.
    pub max_claim: usize,

    /// A pending message must be idle (untouched) for at least this long before
    /// recovery may take it. This is what separates a slow consumer from a
    /// crashed one.
    pub min_idle_ms: u64,

    /// Maximum number of DELIVERIES (not handler failures) before the message is
    /// moved to the dead-letter stream.
    pub max_deliveries: u64,

    /// Time-to-live of the per-message distributed lock.
    pub lock_ttl_ms: u64,

    /// Time-to-live of the "in flight" marker that says a worker is processing
    /// the message right now.
    pub in_flight_ttl_ms: u64,

    /// How long the DLQ deduplication marker is kept. While it exists, the same
    /// message is not written to the DLQ twice.
    pub dlq_dedupe_ttl_ms: u64,

    /// Name of the dead-letter stream. Must differ from the source stream.
    pub dlq_stream: String,

    /// Maximum time one handler call may run before it is treated as failed.
    pub handler_timeout_secs: u64,

    /// How long the "done" marker is kept. While it exists, a message that is
    /// delivered again is ACKed without running the handler a second time.
    pub done_ttl_ms: u64,

    /// Real upper bound of the NORMAL consumer's processing time. Used to make
    /// sure `min_idle_ms` is large enough that recovery never steals a message
    /// from a healthy but slow consumer.
    pub normal_consumer_max_processing_ms: u64,

    /// Maximum number of claimed entries processed at the same time.
    /// Each concurrent task opens its own Redis connection.
    pub max_concurrent: usize,

    /// How often the background recovery loop runs one pass.
    pub run_interval_ms: u64,
}

impl Default for RecoveryConfig {
    /// Conservative production-oriented defaults.
    fn default() -> Self {
        Self {
            max_claim: 10,
            // 30 s idle before a message is considered abandoned.
            min_idle_ms: 30_000,
            max_deliveries: 5,

            // 60 s lease for both the lock and the in-flight marker: twice the
            // 30 s handler timeout (see `validate`). Both are renewed together.
            lock_ttl_ms: 60_000,
            in_flight_ttl_ms: 60_000,

            // Remember DLQ moves for 7 days.
            dlq_dedupe_ttl_ms: 7 * 24 * 60 * 60 * 1000,
            dlq_stream: "dead-letter-stream".to_string(),

            handler_timeout_secs: 30,
            // Remember completed messages for 24 hours.
            done_ttl_ms: 24 * 60 * 60 * 1000,

            // 5 s: adjust this to the real worst case of your normal consumer.
            normal_consumer_max_processing_ms: 5_000,

            max_concurrent: 4,

            // Run a recovery pass every 10 seconds.
            run_interval_ms: 10_000,
        }
    }
}

impl RecoveryConfig {
    /// Checks the configuration and returns `RecoveryError::Config` describing the
    /// first problem found.
    ///
    /// Called at the start of every `reclaim_and_process`, before touching Redis.
    pub fn validate(&self) -> Result<(), RecoveryError> {
        // --- Basic "must not be zero" checks -------------------------------

        // A zero timeout would fail every handler immediately.
        if self.handler_timeout_secs == 0 {
            return Err(RecoveryError::Config(
                "handler_timeout_secs must be greater than zero".into(),
            ));
        }

        // Zero allowed deliveries would send every message straight to the DLQ.
        if self.max_deliveries == 0 {
            return Err(RecoveryError::Config(
                "max_deliveries must be greater than zero".into(),
            ));
        }

        // Zero concurrency would mean that nothing is ever processed.
        if self.max_concurrent == 0 {
            return Err(RecoveryError::Config(
                "max_concurrent must be greater than zero".into(),
            ));
        }

        // A zero interval would make the recovery loop spin without pause.
        if self.run_interval_ms == 0 {
            return Err(RecoveryError::Config(
                "run_interval_ms must be greater than zero".into(),
            ));
        }

        // A zero TTL makes a key expire immediately, which silently disables the
        // lock / marker it is meant to provide.
        if self.lock_ttl_ms == 0
            || self.in_flight_ttl_ms == 0
            || self.done_ttl_ms == 0
            || self.dlq_dedupe_ttl_ms == 0
        {
            return Err(RecoveryError::Config(
                "All TTL values must be greater than zero".into(),
            ));
        }

        // An empty stream name would make XADD fail at runtime.
        if self.dlq_stream.trim().is_empty() {
            return Err(RecoveryError::Config("dlq_stream must not be empty".into()));
        }

        // --- Relationships between values ----------------------------------

        // The lock and the in-flight marker must stay alive for the whole handler
        // run. We require at least twice the handler timeout as a safety margin.
        // `saturating_mul` avoids integer overflow on absurdly large values.
        let required_ttl_ms = self
            .handler_timeout_secs
            .saturating_mul(2)
            .saturating_mul(1000);

        if self.lock_ttl_ms != self.in_flight_ttl_ms {
            return Err(RecoveryError::Config(
                "lock_ttl_ms and in_flight_ttl_ms must be equal".into(),
            ));
        }

        if self.in_flight_ttl_ms < required_ttl_ms {
            return Err(RecoveryError::Config(format!(
                "in_flight_ttl_ms ({}) must be at least {}",
                self.in_flight_ttl_ms, required_ttl_ms
            )));
        }

        // Recovery must never claim a message that a healthy consumer is still
        // working on, so the idle threshold has to be well above the normal
        // processing time (twice as a safety margin).
        let required_idle_ms = self.normal_consumer_max_processing_ms.saturating_mul(2);

        if self.min_idle_ms < required_idle_ms {
            return Err(RecoveryError::Config(format!(
                "min_idle_ms ({}) must be at least twice \
                 normal_consumer_max_processing_ms ({})",
                self.min_idle_ms, required_idle_ms
            )));
        }

        Ok(())
    }
}
