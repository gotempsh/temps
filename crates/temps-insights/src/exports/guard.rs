// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The slot an event export holds, and the watchdog that takes it back.
//!
//! An export holds one of [`MAX_CONCURRENT_EVENT_EXPORTS`] slots while its
//! body streams. A client that stops reading without closing the connection
//! would otherwise hold its slot until the TCP connection times out, which
//! can take hours, and two such clients would refuse every export on the
//! server. The watchdog ends the export and frees the slot when the client
//! has not taken a chunk for [`EXPORT_STALL_TIMEOUT`], or when the export
//! has run for [`EXPORT_DEADLINE`]; a disconnect drops the stream and frees
//! it at once.
//!
//! [`MAX_CONCURRENT_EVENT_EXPORTS`]: super::types::MAX_CONCURRENT_EVENT_EXPORTS

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::warn;

/// Longest a client may go without taking the next chunk.
pub const EXPORT_STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest one export may run, however steadily it is read.
pub const EXPORT_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// Why the watchdog ended an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportExpiry {
    /// The client stopped taking chunks.
    Stalled,
    /// The export ran past its deadline.
    Deadline,
}

impl ExportExpiry {
    pub fn describe(self, limits: ExportLimits) -> String {
        match self {
            ExportExpiry::Stalled => format!(
                "the client took no data for {}s",
                limits.stall_timeout.as_secs_f64()
            ),
            ExportExpiry::Deadline => format!(
                "the export ran longer than {}s",
                limits.deadline.as_secs_f64()
            ),
        }
    }
}

/// The stall timeout and the deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportLimits {
    pub stall_timeout: Duration,
    pub deadline: Duration,
}

impl Default for ExportLimits {
    fn default() -> Self {
        Self {
            stall_timeout: EXPORT_STALL_TIMEOUT,
            deadline: EXPORT_DEADLINE,
        }
    }
}

impl ExportLimits {
    /// Whether an export started `elapsed` ago, last read `idle` ago, has
    /// expired. Time spent reading a page from storage is not the client's
    /// stall, so `reading` suspends the stall check (never the deadline).
    pub fn expiry(self, elapsed: Duration, idle: Duration, reading: bool) -> Option<ExportExpiry> {
        if elapsed >= self.deadline {
            Some(ExportExpiry::Deadline)
        } else if !reading && idle >= self.stall_timeout {
            Some(ExportExpiry::Stalled)
        } else {
            None
        }
    }

    fn check_every(self) -> Duration {
        (self.stall_timeout.min(self.deadline) / 4).max(Duration::from_millis(10))
    }
}

/// One export's slot. Released exactly once: by the watchdog, or when the
/// stream is dropped (finished, failed or disconnected).
pub struct ExportSlot {
    semaphore: Arc<Semaphore>,
    released: AtomicBool,
    expired: std::sync::OnceLock<ExportExpiry>,
    reading: AtomicBool,
    started: Instant,
    /// Milliseconds after `started` when the client last asked for a chunk.
    last_read_ms: AtomicU64,
    project_id: i32,
}

impl ExportSlot {
    /// Take a slot, or `None` when every slot is in use. With a slot comes
    /// a watchdog task that exits when the slot is dropped.
    pub fn acquire(
        semaphore: &Arc<Semaphore>,
        project_id: i32,
        limits: ExportLimits,
    ) -> Option<Arc<Self>> {
        let permit = semaphore.clone().try_acquire_owned().ok()?;
        // Given back by `release`, never by the permit's drop.
        permit.forget();
        let slot = Arc::new(Self {
            semaphore: semaphore.clone(),
            released: AtomicBool::new(false),
            expired: std::sync::OnceLock::new(),
            reading: AtomicBool::new(false),
            started: Instant::now(),
            last_read_ms: AtomicU64::new(0),
            project_id,
        });
        tokio::spawn(watch(Arc::downgrade(&slot), limits));
        Some(slot)
    }

    /// Why the watchdog ended the export, if it did.
    pub fn expired(&self) -> Option<ExportExpiry> {
        self.expired.get().copied()
    }

    /// The client asked for the next chunk.
    pub fn touch(&self) {
        let ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_read_ms.store(ms, Ordering::Relaxed);
    }

    /// A page is being read from storage (not the client's stall).
    pub fn set_reading(&self, reading: bool) {
        self.reading.store(reading, Ordering::Relaxed);
        self.touch();
    }

    fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.semaphore.add_permits(1);
        }
    }

    fn check(&self, limits: ExportLimits) -> Option<ExportExpiry> {
        let elapsed = self.started.elapsed();
        let last = Duration::from_millis(self.last_read_ms.load(Ordering::Relaxed));
        let idle = elapsed.saturating_sub(last);
        limits.expiry(elapsed, idle, self.reading.load(Ordering::Relaxed))
    }
}

impl Drop for ExportSlot {
    fn drop(&mut self) {
        self.release();
    }
}

async fn watch(slot: Weak<ExportSlot>, limits: ExportLimits) {
    let every = limits.check_every();
    loop {
        tokio::time::sleep(every).await;
        let Some(slot) = slot.upgrade() else {
            return;
        };
        if let Some(expiry) = slot.check(limits) {
            let _ = slot.expired.set(expiry);
            slot.release();
            warn!(
                project_id = slot.project_id,
                reason = %expiry.describe(limits),
                "Event export ended by its watchdog; its slot is free"
            );
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: ExportLimits = ExportLimits {
        stall_timeout: Duration::from_secs(60),
        deadline: Duration::from_secs(1800),
    };
    const fn s(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn an_idle_client_expires_but_a_slow_page_read_does_not() {
        assert_eq!(LIMITS.expiry(s(100), s(59), false), None);
        assert_eq!(
            LIMITS.expiry(s(100), s(60), false),
            Some(ExportExpiry::Stalled)
        );
        assert_eq!(LIMITS.expiry(s(100), s(600), true), None);
    }

    #[test]
    fn the_deadline_applies_even_while_reading() {
        assert_eq!(
            LIMITS.expiry(s(1800), s(0), true),
            Some(ExportExpiry::Deadline)
        );
        assert_eq!(LIMITS.expiry(s(1799), s(0), false), None);
    }

    #[tokio::test]
    async fn a_slot_is_given_back_once_whether_expired_or_dropped() {
        let semaphore = Arc::new(Semaphore::new(1));
        let limits = ExportLimits {
            stall_timeout: Duration::from_millis(40),
            deadline: s(60),
        };
        let slot = ExportSlot::acquire(&semaphore, 1, limits).expect("slot");
        assert!(ExportSlot::acquire(&semaphore, 1, limits).is_none());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(slot.expired(), Some(ExportExpiry::Stalled));
        assert_eq!(semaphore.available_permits(), 1);
        // Dropping the expired slot does not give a second permit back.
        drop(slot);
        assert_eq!(semaphore.available_permits(), 1);
    }
}
