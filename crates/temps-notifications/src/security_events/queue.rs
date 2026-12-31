// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The bounded queue between the audit write path and the notifier.
//!
//! Drop policy: the queue holds [`SECURITY_EVENT_QUEUE_CAPACITY`] events, a
//! quarter of them kept for critical ones: sign-ins, which every account
//! produces, cannot crowd out a new administrator. When there is no room, or
//! the notifier has stopped, the event being offered is dropped,
//! [`SecurityEventStats::dropped`] is incremented and a warning names its
//! audit log entry. Nothing waits and nothing is returned to the caller, so
//! the audited operation is unaffected and its audit row remains the record
//! of what happened. The queue is in memory: events in it when the server
//! stops are not notified.
//!
//! An event that repeats one still waiting (the same change by the same
//! account, such as a provider saved again and again) takes no place of its
//! own: it is counted on the waiting one, whose notification says how often
//! it was repeated and when last. So a change made, undone and made again
//! while the first event waits reads as what it was, although the
//! notification about undoing it comes after.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use temps_core::security_events::{
    is_security_operation, security_operation, SecurityEventCondition, SecurityEventSeverity,
};
use temps_core::{AuditEventSink, AuditedEvent};
use tokio::sync::mpsc::{self, error::TrySendError};
use tracing::warn;

/// Events waiting for the notifier. Each is one audit payload (a few hundred
/// bytes), so a full queue is well under a megabyte. The notifier sends one
/// at a time, so the queue only fills when notification providers stall for
/// longer than events keep arriving.
pub const SECURITY_EVENT_QUEUE_CAPACITY: usize = 256;

/// An event taken from the queue.
#[derive(Debug, Clone)]
pub struct QueuedSecurityEvent {
    pub event: AuditedEvent,
    /// Set when it happened again while it waited.
    pub repeats: Option<Repeats>,
}

/// How often an event happened again while it waited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repeats {
    pub count: u32,
    /// When the last of them was recorded, and its audit log entry.
    pub last_at: DateTime<Utc>,
    pub last_audit_log_id: i32,
}

impl Repeats {
    fn with(so_far: Option<Self>, event: &AuditedEvent) -> Self {
        Self {
            count: so_far.map_or(0, |repeats| repeats.count).saturating_add(1),
            last_at: event.recorded_at,
            last_audit_log_id: event.audit_log_id,
        }
    }
}

impl From<AuditedEvent> for QueuedSecurityEvent {
    fn from(event: AuditedEvent) -> Self {
        Self {
            event,
            repeats: None,
        }
    }
}

/// What makes two events the same change: the operation, the account and the
/// audit payload without the request it came from. For a sign-in, the address
/// as well, since the network is what it is judged by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RepeatKey {
    operation_type: String,
    actor_user_id: Option<i32>,
    sign_in_address: Option<String>,
    payload: String,
}

impl RepeatKey {
    /// `None` for a payload that cannot be read; it repeats nothing.
    fn of(event: &AuditedEvent) -> Option<Self> {
        let mut payload: serde_json::Value = serde_json::from_str(&event.data).ok()?;
        if let Some(fields) = payload.as_object_mut() {
            fields.remove("context");
        }
        let signs_in = security_operation(&event.operation_type)
            .is_some_and(|(rule, _)| rule.condition == SecurityEventCondition::NewSignInNetwork);
        Some(Self {
            operation_type: event.operation_type.clone(),
            actor_user_id: event.actor_user_id,
            sign_in_address: event.ip_address.clone().filter(|_| signs_in),
            payload: payload.to_string(),
        })
    }
}

/// The repeats of each event in the queue. No longer than the queue.
#[derive(Default)]
struct Waiting(Mutex<HashMap<RepeatKey, Option<Repeats>>>);

impl Waiting {
    fn lock(&self) -> MutexGuard<'_, HashMap<RepeatKey, Option<Repeats>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

type Entry = (AuditedEvent, Option<RepeatKey>);

/// Counters of what became of offered events, for the settings page and logs.
#[derive(Debug, Default)]
pub struct SecurityEventStats {
    /// Accepted into the queue.
    pub queued: AtomicU64,
    /// Not queued: the queue was full or the notifier had stopped.
    pub dropped: AtomicU64,
    /// Sent, and at least one destination accepted it.
    pub delivered: AtomicU64,
    /// Accepted by some approved destinations and not by others, after the
    /// retries. Also counted as delivered.
    pub partly_delivered: AtomicU64,
    /// No destination accepted it (none approved, or all failed).
    pub undelivered: AtomicU64,
    /// Could not be processed (a database or provider error, or a timeout).
    pub failed: AtomicU64,
}

impl SecurityEventStats {
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn partly_delivered(&self) -> u64 {
        self.partly_delivered.load(Ordering::Relaxed)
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
    sender: mpsc::Sender<Entry>,
    /// Places only critical events may take.
    reserved: usize,
    waiting: Arc<Waiting>,
    stats: Arc<SecurityEventStats>,
}

/// The notifier's side of the queue.
pub struct SecurityEventReceiver {
    receiver: mpsc::Receiver<Entry>,
    waiting: Arc<Waiting>,
}

impl SecurityEventReceiver {
    /// The next event, oldest first; `None` once the queue is closed.
    pub async fn recv(&mut self) -> Option<QueuedSecurityEvent> {
        let (event, key) = self.receiver.recv().await?;
        // From here on a repeat is an event of its own.
        let repeats = key.and_then(|key| self.waiting.lock().remove(&key).flatten());
        Some(QueuedSecurityEvent { event, repeats })
    }
}

/// A queue of `capacity` events: the sink to install on the audit event tap,
/// the receiver for the notifier and the counters both update.
pub fn security_event_queue(
    capacity: usize,
) -> (
    Arc<SecurityEventQueue>,
    SecurityEventReceiver,
    Arc<SecurityEventStats>,
) {
    let (sender, receiver) = mpsc::channel(capacity);
    let stats = Arc::new(SecurityEventStats::default());
    let waiting = Arc::new(Waiting::default());
    let queue = Arc::new(SecurityEventQueue {
        sender,
        reserved: capacity / 4,
        waiting: waiting.clone(),
        stats: stats.clone(),
    });
    (queue, SecurityEventReceiver { receiver, waiting }, stats)
}

impl SecurityEventQueue {
    fn drop_event(&self, event: &AuditedEvent, reason: &'static str) {
        let dropped = self.stats.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        warn!(
            audit_log_id = event.audit_log_id,
            operation_type = %event.operation_type,
            dropped_total = dropped,
            capacity = self.sender.max_capacity(),
            reason,
            "no security notification is sent for this audit log entry"
        );
    }
}

impl AuditEventSink for SecurityEventQueue {
    fn accepts(&self, operation_type: &str) -> bool {
        is_security_operation(operation_type)
    }

    fn offer(&self, event: AuditedEvent) {
        let critical = security_operation(&event.operation_type)
            .is_some_and(|(rule, _)| rule.severity == SecurityEventSeverity::Critical);
        let key = RepeatKey::of(&event);
        // Held until the event is queued, so offers are judged one at a time.
        let mut waiting = self.waiting.lock();
        // Before the repeats: nobody reads them any more either.
        if self.sender.is_closed() {
            drop(waiting);
            self.drop_event(&event, "the notifier has stopped");
            return;
        }
        if let Some(repeats) = key.as_ref().and_then(|key| waiting.get_mut(key)) {
            *repeats = Some(Repeats::with(*repeats, &event));
            return;
        }
        if !critical && self.sender.capacity() <= self.reserved {
            drop(waiting);
            self.drop_event(&event, "the queue only has room left for critical events");
            return;
        }
        match self.sender.try_send((event, key.clone())) {
            Ok(()) => {
                if let Some(key) = key {
                    waiting.insert(key, None);
                }
                self.stats.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full((event, _))) => {
                drop(waiting);
                self.drop_event(&event, "the queue is full");
            }
            Err(TrySendError::Closed((event, _))) => {
                drop(waiting);
                self.drop_event(&event, "the notifier has stopped");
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
            data: format!(r#"{{"target_user_id": {audit_log_id}}}"#),
            network: None,
            recorded_at: chrono::Utc::now(),
        }
    }

    fn sign_in(audit_log_id: i32, address: &str) -> AuditedEvent {
        AuditedEvent {
            operation_type: "LOGIN_SUCCESS".to_string(),
            ip_address: Some(address.to_string()),
            data: r#"{"success": true}"#.to_string(),
            ..event(audit_log_id)
        }
    }

    fn provider_saved(audit_log_id: i32, provider_id: i32, agent: &str) -> AuditedEvent {
        AuditedEvent {
            operation_type: "NOTIFICATION_PROVIDER_UPDATED".to_string(),
            data: serde_json::json!({
                "context": {"user_agent": agent},
                "provider_id": provider_id,
                "receives_security_events": true,
            })
            .to_string(),
            ..event(audit_log_id)
        }
    }

    fn count(queued: &QueuedSecurityEvent) -> u32 {
        queued.repeats.map_or(0, |repeats| repeats.count)
    }

    /// A repeat of an event that waits when the notifier stops is lost with
    /// it, and counted.
    #[test]
    fn a_repeat_offered_after_the_notifier_stopped_is_dropped() {
        let (queue, receiver, stats) = security_event_queue(8);
        queue.offer(provider_saved(1, 4, "browser"));
        queue.offer(provider_saved(2, 4, "browser"));
        assert_eq!(stats.dropped(), 0);

        drop(receiver);
        queue.offer(provider_saved(3, 4, "browser"));

        assert_eq!(stats.dropped(), 1);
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
        assert_eq!(receiver.recv().await.unwrap().event.audit_log_id, 1);
        assert_eq!(receiver.recv().await.unwrap().event.audit_log_id, 2);
        assert!(receiver.receiver.try_recv().is_err());
    }

    /// Saving the same provider over and over takes one place, and its
    /// notification can say how often. A save after that one was taken, and
    /// a save of another provider, are events of their own.
    #[tokio::test]
    async fn a_repeated_change_waits_once_and_is_counted() {
        let (queue, mut receiver, stats) = security_event_queue(8);
        for id in 1..=100 {
            // The caller chooses its user agent; it does not make a
            // different change.
            queue.offer(provider_saved(id, 4, &format!("agent-{id}")));
        }
        queue.offer(provider_saved(101, 5, "agent"));
        assert_eq!(stats.queued.load(Ordering::Relaxed), 2);
        assert_eq!(stats.dropped(), 0);

        let first = receiver.recv().await.unwrap();
        assert_eq!((first.event.audit_log_id, count(&first)), (1, 99));
        queue.offer(provider_saved(102, 4, "agent"));
        let second = receiver.recv().await.unwrap();
        assert_eq!((second.event.audit_log_id, count(&second)), (101, 0));
        let third = receiver.recv().await.unwrap();
        assert_eq!((third.event.audit_log_id, count(&third)), (102, 0));
        assert!(queue.waiting.lock().is_empty());
    }

    /// A role given, taken away and given again while the first event waits:
    /// the first one says it was given again after it was taken away.
    #[tokio::test]
    async fn a_change_undone_and_made_again_says_when_it_last_happened() {
        let (queue, mut receiver, _stats) = security_event_queue(8);
        let start = Utc::now();
        for (id, operation) in [
            (1, "ROLE_ASSIGNED"),
            (2, "ROLE_REMOVED"),
            (3, "ROLE_ASSIGNED"),
        ] {
            queue.offer(AuditedEvent {
                operation_type: operation.to_string(),
                data: r#"{"target_user_id": 7, "role": "admin"}"#.to_string(),
                recorded_at: start + chrono::Duration::seconds(id.into()),
                ..event(id)
            });
        }

        let given = receiver.recv().await.unwrap();
        let taken = receiver.recv().await.unwrap();
        assert_eq!(given.event.audit_log_id, 1);
        assert_eq!(taken.event.audit_log_id, 2);
        assert_eq!(taken.repeats, None);
        let again = given.repeats.unwrap();
        assert_eq!((again.count, again.last_audit_log_id), (1, 3));
        assert!(again.last_at > taken.event.recorded_at);
    }

    /// Sign-ins fill the queue only up to the part kept for critical events.
    #[tokio::test]
    async fn sign_ins_leave_room_for_critical_events() {
        let (queue, mut receiver, stats) = security_event_queue(8);
        for id in 0..20 {
            queue.offer(sign_in(id, &format!("203.0.113.{id}")));
        }
        assert_eq!(stats.queued.load(Ordering::Relaxed), 6);
        assert_eq!(stats.dropped(), 14);

        queue.offer(event(100));
        queue.offer(event(101));
        assert_eq!(stats.dropped(), 14);
        let mut taken = Vec::new();
        for _ in 0..8 {
            taken.push(receiver.recv().await.unwrap().event.audit_log_id);
        }
        assert_eq!(taken, vec![0, 1, 2, 3, 4, 5, 100, 101]);
    }

    /// The same account from two addresses may be on two networks.
    #[tokio::test]
    async fn sign_ins_from_two_addresses_are_two_events() {
        let (queue, mut receiver, _stats) = security_event_queue(8);
        queue.offer(sign_in(1, "203.0.113.9"));
        queue.offer(sign_in(2, "198.51.100.9"));
        queue.offer(sign_in(3, "203.0.113.9"));
        let first = receiver.recv().await.unwrap();
        assert_eq!((first.event.audit_log_id, count(&first)), (1, 1));
        assert_eq!(receiver.recv().await.unwrap().event.audit_log_id, 2);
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
