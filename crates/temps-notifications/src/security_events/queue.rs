// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The bounded queue between the audit write path and the notifier.
//!
//! Drop policy: the queue holds [`SECURITY_EVENT_QUEUE_CAPACITY`] events.
//! When it is full, or the notifier has stopped, the event being offered is
//! dropped, [`SecurityEventStats::dropped`] is incremented and a warning
//! names its audit log entry. Nothing waits and nothing is returned to the
//! caller, so the audited operation is unaffected and its audit row remains
//! the record of what happened.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use temps_core::security_events::is_security_operation;
use temps_core::{AuditEventSink, AuditedEvent};
use tokio::sync::mpsc::{self, error::TrySendError};
use tracing::warn;

/// Events waiting for the notifier. Each is one audit payload (a few hundred
/// bytes), so a full queue is well under a megabyte. The notifier sends one
/// at a time, so the queue only fills when notification providers stall for
/// longer than events keep arriving.
pub const SECURITY_EVENT_QUEUE_CAPACITY: usize = 256;

/// Counters of what became of offered events, for the settings page and logs.
#[derive(Debug, Default)]
pub struct SecurityEventStats {
    /// Accepted into the queue.
    pub queued: AtomicU64,
    /// Not queued: the queue was full or the notifier had stopped.
    pub dropped: AtomicU64,
    /// Sent, and at least one destination accepted it.
    pub delivered: AtomicU64,
    /// Sent, and no destination accepted it (none configured, or all failed).
    pub undelivered: AtomicU64,
    /// Could not be processed (a database or provider error, or a timeout).
    pub failed: AtomicU64,
}

impl SecurityEventStats {
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn undelivered(&self) -> u64 {
        self.undelivered.load(Ordering::Relaxed)
    }

    pub fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

/// The audit writer's side of the queue.
pub struct SecurityEventQueue {
    sender: mpsc::Sender<AuditedEvent>,
    stats: Arc<SecurityEventStats>,
}

/// A queue of `capacity` events: the sink to install on the audit event tap,
/// the receiver for the notifier and the counters both update.
pub fn security_event_queue(
    capacity: usize,
) -> (
    Arc<SecurityEventQueue>,
    mpsc::Receiver<AuditedEvent>,
    Arc<SecurityEventStats>,
) {
    let (sender, receiver) = mpsc::channel(capacity);
    let stats = Arc::new(SecurityEventStats::default());
    let queue = Arc::new(SecurityEventQueue {
        sender,
        stats: stats.clone(),
    });
    (queue, receiver, stats)
}

impl AuditEventSink for SecurityEventQueue {
    fn accepts(&self, operation_type: &str) -> bool {
        is_security_operation(operation_type)
    }

    fn offer(&self, event: AuditedEvent) {
        match self.sender.try_send(event) {
            Ok(()) => {
                self.stats.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(event)) => {
                let dropped = self.stats.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                warn!(
                    audit_log_id = event.audit_log_id,
                    operation_type = %event.operation_type,
                    dropped_total = dropped,
                    capacity = self.sender.max_capacity(),
                    "security event queue is full; no notification is sent for this audit log entry"
                );
            }
            Err(TrySendError::Closed(event)) => {
                let dropped = self.stats.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                warn!(
                    audit_log_id = event.audit_log_id,
                    operation_type = %event.operation_type,
                    dropped_total = dropped,
                    "security event notifier has stopped; no notification is sent for this audit log entry"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(audit_log_id: i32) -> AuditedEvent {
        AuditedEvent {
            audit_log_id,
            operation_type: "USER_CREATED".to_string(),
            actor_user_id: Some(1),
            ip_address: None,
            user_agent: "test".to_string(),
            data: "{}".to_string(),
            network: None,
            recorded_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn only_declared_operations_are_accepted() {
        let (queue, _receiver, _stats) = security_event_queue(1);
        assert!(queue.accepts("USER_CREATED"));
        assert!(queue.accepts("LOGIN_SUCCESS"));
        assert!(!queue.accepts("PROJECT_CREATED"));
        assert!(!queue.accepts("PERMISSION_DENIED"));
    }

    #[tokio::test]
    async fn a_full_queue_drops_the_new_event_and_counts_it() {
        let (queue, mut receiver, stats) = security_event_queue(2);

        queue.offer(event(1));
        queue.offer(event(2));
        queue.offer(event(3));
        queue.offer(event(4));

        assert_eq!(stats.queued.load(Ordering::Relaxed), 2);
        assert_eq!(stats.dropped(), 2);
        // The events already queued are the ones kept.
        assert_eq!(receiver.recv().await.unwrap().audit_log_id, 1);
        assert_eq!(receiver.recv().await.unwrap().audit_log_id, 2);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_stopped_notifier_drops_and_counts_instead_of_failing() {
        let (queue, receiver, stats) = security_event_queue(2);
        drop(receiver);

        queue.offer(event(1));

        assert_eq!(stats.queued.load(Ordering::Relaxed), 0);
        assert_eq!(stats.dropped(), 1);
    }
}
