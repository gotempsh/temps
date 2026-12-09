// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Caps of the durable error-event spool (error tracking ingest).
//!
//! The Sentry envelope handler appends error events to an on-disk spool and
//! answers the SDK once they are durable; a background digester writes them
//! to the database. These values bound the spool's disk use, the memory held
//! by appends waiting for their fsync, and how the digester batches. Read
//! once when the error tracking plugin starts, so a change applies at the
//! next restart.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Default disk the spool may use before ingest answers 503: 256 MiB.
pub const DEFAULT_ERROR_SPOOL_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Default bytes of appends waiting for the spool writer: 32 MiB.
pub const DEFAULT_ERROR_SPOOL_MAX_INFLIGHT_BYTES: u64 = 32 * 1024 * 1024;
/// Default free disk the spool leaves for the rest of the host: 512 MiB.
pub const DEFAULT_ERROR_SPOOL_MIN_FREE_DISK_BYTES: u64 = 512 * 1024 * 1024;
/// Default events written per digester batch.
pub const DEFAULT_ERROR_SPOOL_BATCH_EVENTS: u32 = 200;
/// Default longest an acknowledged event waits before the digester sees it.
pub const DEFAULT_ERROR_SPOOL_BATCH_MAX_AGE_MS: u64 = 500;
/// Default events the digester writes at the same time.
pub const DEFAULT_ERROR_SPOOL_CONCURRENCY: u32 = 4;
/// Default attempts before an event that keeps failing moves to the
/// dead-letter area.
pub const DEFAULT_ERROR_SPOOL_MAX_ATTEMPTS: u32 = 5;

/// Caps of the durable error-event spool. Every field has a default, so an
/// existing settings row needs no migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ErrorIngestSettings {
    /// Disk the spool may hold, in bytes. Ingest answers 503 with
    /// `Retry-After` past it.
    #[schema(minimum = 1048576, example = 268435456)]
    pub spool_max_bytes: u64,
    /// Bytes of appends waiting for their fsync, held in memory. Ingest
    /// answers 503 past it.
    #[schema(minimum = 65536, example = 33554432)]
    pub spool_max_inflight_bytes: u64,
    /// Free disk the spool leaves for the rest of the host, in bytes.
    #[schema(example = 536870912)]
    pub spool_min_free_disk_bytes: u64,
    /// Events the digester writes per batch.
    #[schema(minimum = 1, maximum = 5000, example = 200)]
    pub batch_events: u32,
    /// Longest an acknowledged event waits before the digester reads it, in
    /// milliseconds.
    #[schema(minimum = 50, maximum = 60000, example = 500)]
    pub batch_max_age_ms: u64,
    /// Events the digester writes at the same time.
    #[schema(minimum = 1, maximum = 32, example = 4)]
    pub concurrency: u32,
    /// Attempts before an event that keeps failing moves to the dead-letter
    /// area. A database outage never counts as an attempt.
    #[schema(minimum = 1, maximum = 100, example = 5)]
    pub max_attempts: u32,
}

impl Default for ErrorIngestSettings {
    fn default() -> Self {
        Self {
            spool_max_bytes: DEFAULT_ERROR_SPOOL_MAX_BYTES,
            spool_max_inflight_bytes: DEFAULT_ERROR_SPOOL_MAX_INFLIGHT_BYTES,
            spool_min_free_disk_bytes: DEFAULT_ERROR_SPOOL_MIN_FREE_DISK_BYTES,
            batch_events: DEFAULT_ERROR_SPOOL_BATCH_EVENTS,
            batch_max_age_ms: DEFAULT_ERROR_SPOOL_BATCH_MAX_AGE_MS,
            concurrency: DEFAULT_ERROR_SPOOL_CONCURRENCY,
            max_attempts: DEFAULT_ERROR_SPOOL_MAX_ATTEMPTS,
        }
    }
}

impl ErrorIngestSettings {
    /// The settings with every value pulled into its supported range, so a
    /// hand-edited row can never start a spool with no room or no writer.
    pub fn clamped(&self) -> Self {
        Self {
            spool_max_bytes: self.spool_max_bytes.max(1024 * 1024),
            spool_max_inflight_bytes: self.spool_max_inflight_bytes.max(64 * 1024),
            spool_min_free_disk_bytes: self.spool_min_free_disk_bytes,
            batch_events: self.batch_events.clamp(1, 5000),
            batch_max_age_ms: self.batch_max_age_ms.clamp(50, 60_000),
            concurrency: self.concurrency.clamp(1, 32),
            max_attempts: self.max_attempts.clamp(1, 100),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_section_takes_the_defaults() {
        let parsed: ErrorIngestSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, ErrorIngestSettings::default());
    }

    #[test]
    fn clamped_pulls_out_of_range_values_into_range() {
        let settings = ErrorIngestSettings {
            spool_max_bytes: 0,
            spool_max_inflight_bytes: 1,
            spool_min_free_disk_bytes: 0,
            batch_events: 0,
            batch_max_age_ms: 1,
            concurrency: 1000,
            max_attempts: 0,
        }
        .clamped();
        assert_eq!(settings.spool_max_bytes, 1024 * 1024);
        assert_eq!(settings.spool_max_inflight_bytes, 64 * 1024);
        assert_eq!(settings.batch_events, 1);
        assert_eq!(settings.batch_max_age_ms, 50);
        assert_eq!(settings.concurrency, 32);
        assert_eq!(settings.max_attempts, 1);
    }
}
