// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What PostgreSQL still knows about logs from before ClickHouse was turned
//! on: the records, until their retention removes them, and for an hour the
//! receipts of records a sender may repeat.
//!
//! Nothing writes logs to PostgreSQL while this storage is in use, so both
//! only shrink. What was read once therefore stays a safe answer, and once
//! nothing is left PostgreSQL is not asked again.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tokio::sync::Mutex;

use super::ClickHouseOtelStorage;
use crate::storage::timescaledb::legacy_logs::{LegacyLogBounds, LegacySignals};
use crate::storage::timescaledb::TimescaleDbStorage;
use crate::storage::StorageResult;

/// How long the time range of the old logs is reused. Retention only moves
/// its start forward, so a stale range costs a read that finds nothing.
const BOUNDS_TTL: Duration = Duration::from_secs(600);

/// `receipts_until` before it was read.
const NOT_READ: i64 = i64::MAX;

#[derive(Debug)]
pub(in crate::storage::clickhouse) struct LegacyLogs {
    /// PostgreSQL holds no log any more, and never will.
    drained: AtomicBool,
    bounds: Mutex<Option<(LegacyLogBounds, Instant)>>,
    /// Unix microseconds at which the last log receipt expires, 0 when there
    /// was none, [`NOT_READ`] before the first look.
    receipts_until: AtomicI64,
    /// PostgreSQL holds no span and no metric point any more.
    signals_drained: AtomicBool,
}

impl Default for LegacyLogs {
    fn default() -> Self {
        Self {
            drained: AtomicBool::new(false),
            bounds: Mutex::new(None),
            receipts_until: AtomicI64::new(NOT_READ),
            signals_drained: AtomicBool::new(false),
        }
    }
}

impl LegacyLogs {
    /// The time range of the logs PostgreSQL holds, `None` when it holds none.
    async fn bounds(
        &self,
        postgres: &TimescaleDbStorage,
    ) -> StorageResult<Option<LegacyLogBounds>> {
        if self.drained.load(Ordering::Acquire) {
            return Ok(None);
        }
        // Held across the read, so that requests arriving together ask once.
        let mut cached = self.bounds.lock().await;
        if let Some((bounds, read_at)) = *cached {
            if read_at.elapsed() < BOUNDS_TTL {
                return Ok(Some(bounds));
            }
        }
        let bounds = postgres.legacy_log_bounds().await?;
        match bounds {
            Some(bounds) => *cached = Some((bounds, Instant::now())),
            None => {
                self.drained.store(true, Ordering::Release);
                tracing::info!(
                    "No OTel logs are left in PostgreSQL; log reads use ClickHouse alone"
                );
            }
        }
        Ok(bounds)
    }

    /// Whether PostgreSQL may still hold the receipt of a log. Read once: no
    /// receipt is added or extended while logs are written to ClickHouse.
    pub(super) async fn has_receipts(&self, postgres: &TimescaleDbStorage) -> StorageResult<bool> {
        let mut until = self.receipts_until.load(Ordering::Acquire);
        if until == NOT_READ {
            until = postgres
                .log_receipts_expire_at()
                .await?
                .map_or(0, |at| at.timestamp_micros());
            self.receipts_until.store(until, Ordering::Release);
        }
        Ok(until > Utc::now().timestamp_micros())
    }
}

impl ClickHouseOtelStorage {
    /// The project's spans and metric points of the time range that are still
    /// in PostgreSQL, where nothing writes them while this storage is in use.
    pub(super) async fn legacy_signals_for(
        &self,
        project_id: i32,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> StorageResult<LegacySignals> {
        if self.legacy_logs.signals_drained.load(Ordering::Acquire) {
            return Ok(LegacySignals::default());
        }
        let signals = self.inner.legacy_signals(project_id, start, end).await?;
        if !signals.any_left {
            self.legacy_logs
                .signals_drained
                .store(true, Ordering::Release);
        }
        Ok(signals)
    }

    /// The old logs' time range, when it overlaps `start..=end`.
    pub(super) async fn legacy_logs_for(
        &self,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
    ) -> StorageResult<Option<LegacyLogBounds>> {
        let bounds = self.legacy_logs.bounds(&self.inner).await?;
        Ok(bounds.filter(|bounds| {
            start.is_none_or(|start| start <= bounds.newest)
                && end.is_none_or(|end| end >= bounds.oldest)
        }))
    }

    /// Whether PostgreSQL holds any log.
    pub(in crate::storage::clickhouse) async fn has_legacy_logs(&self) -> StorageResult<bool> {
        Ok(self.legacy_logs.bounds(&self.inner).await?.is_some())
    }
}
