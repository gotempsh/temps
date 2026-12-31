// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Turns queued audit events into notifications.
//!
//! One task drains the queue and handles one event at a time: classify it
//! against the declared rules, apply the settings, look up who acted, and
//! send to the destinations an administrator approved. Nothing here can reach back into
//! the audited operation: by the time an event is read, that request has
//! finished.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use sea_orm::{DatabaseBackend, DatabaseConnection, DbErr, FromQueryResult, Statement};
use temps_core::notifications::{
    NotificationData, NotificationError as CoreNotificationError, NotificationPriority,
    NotificationSource, NotificationType,
};
use temps_core::retry::RetryConfig;
use temps_core::security_events::{
    classify_security_event, SecurityEventCondition, SecurityEventMatch, SecurityEventSeverity,
    ADMINISTRATOR_ROLES,
};
use temps_core::AuditedEvent;
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, error, info, warn};

use super::destinations::{SecurityDeliveryAttempt, SecurityDestinationId, SecurityEventDelivery};
use super::error::SecurityEventDispatchError;
use super::networks::{describe_origin, network_key, SignInNetworkService};
use super::queue::{QueuedSecurityEvent, SecurityEventReceiver, SecurityEventStats};
use super::settings::SecurityNotificationSettingsService;

/// Longest one event may take, provider calls included. Providers have their
/// own timeouts; this only keeps a stuck one from holding the queue forever.
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(300);

/// What became of one queued event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// No rule accepts this audit row (a user created without an
    /// administrator role, say).
    NotASecurityEvent,
    /// The notification is turned off in settings.
    TurnedOff,
    /// A sign-in by an account that is not an administrator.
    NotAnAdministrator,
    /// A sign-in whose audit row carries no usable IP address.
    UnknownNetwork,
    /// A sign-in from a network already remembered for the account.
    KnownNetwork,
    /// Every approved destination accepted it, for all its recipients.
    Delivered,
    /// Some approved destinations accepted it and others still had not after
    /// the retries, or an email provider reached only some recipients.
    PartlyDelivered,
    /// No administrator has approved a destination that can be sent to.
    NoDestination,
    /// Sent, and no destination accepted it.
    Undelivered,
    /// Not accepted by every approved destination yet, and the sender of one
    /// goes on trying by itself. The event is counted and logged as one of
    /// the four above once that sender is done; the events behind it do not
    /// wait for that.
    StillSending {
        /// Whether another destination has accepted it already.
        reached_someone: bool,
    },
}

impl DispatchOutcome {
    /// Whether somebody received the notification. A sign-in whose only
    /// copy is still being sent has reached nobody yet: its network is
    /// remembered if that copy arrives, and a sign-in from it before then is
    /// reported again.
    fn reached_someone(self) -> bool {
        match self {
            Self::Delivered | Self::PartlyDelivered => true,
            Self::StillSending { reached_someone } => reached_someone,
            _ => false,
        }
    }
}

/// The destinations of a list, for a log line.
struct Destinations<'a>(&'a [SecurityDestinationId]);

impl fmt::Display for Destinations<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, destination) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{destination}")?;
        }
        Ok(())
    }
}

/// What the attempts to send one notification did so far.
#[derive(Default)]
struct SendProgress {
    accepted: HashSet<SecurityDestinationId>,
    timed_out: HashSet<SecurityDestinationId>,
    /// Not delivered and not tried again: rejected for good, out of the
    /// attempts its own sender makes, or asking for a longer wait than one
    /// notification is given.
    gave_up: HashSet<SecurityDestinationId>,
    /// Not delivered when their attempt returned, and still being tried by
    /// their own sender, which reports what comes of it.
    still_trying: HashSet<SecurityDestinationId>,
    /// Whether a destination that accepted it missed some of its recipients.
    missed_recipients: bool,
}

/// What the next attempt is for.
struct NextAttempt {
    /// The destinations it tries again.
    destinations: Vec<SecurityDestinationId>,
    /// The longest wait any of them asked for first.
    wait: Duration,
}

impl SendProgress {
    /// The destinations the next attempt leaves out.
    fn skip(&self) -> HashSet<SecurityDestinationId> {
        let mut skip = self.accepted.clone();
        skip.extend(&self.gave_up);
        skip.extend(&self.still_trying);
        if !self.accepted.is_empty() {
            skip.extend(&self.timed_out);
        }
        skip
    }

    /// Add an attempt; returns what another one would be for, if anything.
    /// A destination that asks to wait longer than `longest_wait` is given
    /// up: asking it sooner is what it said not to do, and waiting that long
    /// would hold up every event behind this one.
    fn record(
        &mut self,
        attempt: SecurityDeliveryAttempt,
        longest_wait: Duration,
    ) -> Option<NextAttempt> {
        for id in &attempt.accepted {
            self.timed_out.remove(id);
        }
        self.accepted.extend(attempt.accepted);
        self.missed_recipients |= !attempt.partly.is_empty();
        self.timed_out.extend(&attempt.timed_out);
        self.gave_up.extend(attempt.gave_up);
        self.still_trying.extend(attempt.still_trying);
        let mut wait = Duration::ZERO;
        for (id, asked) in attempt.retry_after {
            if asked > longest_wait {
                self.gave_up.insert(id);
            } else {
                wait = wait.max(asked);
            }
        }
        let mut destinations: Vec<SecurityDestinationId> = attempt
            .refused
            .into_iter()
            .filter(|id| !self.gave_up.contains(id))
            .collect();
        if self.accepted.is_empty() {
            destinations.extend(attempt.timed_out);
        }
        (!destinations.is_empty()).then_some(NextAttempt { destinations, wait })
    }

    /// Add what became of the destinations whose sender went on trying:
    /// delivered in the end or not, and not when nothing is said of one.
    fn settle(&mut self, settled: Vec<(SecurityDestinationId, bool)>) {
        for (id, delivered) in settled {
            if !self.still_trying.remove(&id) {
                continue;
            }
            if delivered {
                self.accepted.insert(id);
            } else {
                self.gave_up.insert(id);
            }
        }
        self.gave_up.extend(self.still_trying.drain());
    }

    /// What the attempts came to, once no sender is still trying.
    /// `nothing_left` says whether the last attempt left no destination to
    /// try again, or why it failed as a whole.
    fn outcome<E>(&self, nothing_left: Result<bool, E>) -> Result<DispatchOutcome, E> {
        let reached_someone = !self.accepted.is_empty();
        let everyone =
            self.timed_out.is_empty() && self.gave_up.is_empty() && !self.missed_recipients;
        match nothing_left {
            Ok(true) if reached_someone && everyone => Ok(DispatchOutcome::Delivered),
            _ if reached_someone => Ok(DispatchOutcome::PartlyDelivered),
            Ok(true) if everyone => Ok(DispatchOutcome::NoDestination),
            Ok(_) => Ok(DispatchOutcome::Undelivered),
            Err(error) => Err(error),
        }
    }
}

/// The account an audit row names as its actor.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
struct Actor {
    name: String,
    email: String,
    is_administrator: bool,
}

impl Actor {
    fn display(&self) -> String {
        match (self.name.trim(), self.email.trim()) {
            ("", "") => "A user".to_string(),
            (name, "") => name.to_string(),
            ("", email) => email.to_string(),
            (name, email) if name == email => name.to_string(),
            (name, email) => format!("{name} <{email}>"),
        }
    }
}

/// A completed administrator sign-in from a network not remembered for the
/// account.
#[derive(Clone)]
struct NewNetworkSignIn {
    user_id: i32,
    network: String,
    /// `None` when the account was deleted since.
    actor: Option<Actor>,
}

enum SignIn {
    New(NewNetworkSignIn),
    NotNotified(DispatchOutcome),
}

pub struct SecurityEventDispatcher {
    db: Arc<DatabaseConnection>,
    settings: Arc<SecurityNotificationSettingsService>,
    networks: Arc<SignInNetworkService>,
    delivery: Arc<dyn SecurityEventDelivery>,
    stats: Arc<SecurityEventStats>,
    send_retry: RetryConfig,
    timeout: Duration,
    /// The events waiting for a sender that went on trying, to be counted
    /// when it is done. Dropped, and so stopped, with the dispatcher.
    settling: Mutex<JoinSet<()>>,
}

impl SecurityEventDispatcher {
    pub fn new(
        db: Arc<DatabaseConnection>,
        settings: Arc<SecurityNotificationSettingsService>,
        delivery: Arc<dyn SecurityEventDelivery>,
        stats: Arc<SecurityEventStats>,
    ) -> Self {
        Self {
            networks: Arc::new(SignInNetworkService::new(db.clone())),
            db,
            settings,
            delivery,
            stats,
            send_retry: RetryConfig::new(3),
            timeout: DISPATCH_TIMEOUT,
            settling: Mutex::new(JoinSet::new()),
        }
    }

    /// Handle one event to the end: dispatch it under the timeout, count the
    /// result and log it. Never returns an error; there is nobody to give
    /// one to.
    pub async fn process(&self, queued: impl Into<QueuedSecurityEvent>) {
        let queued = queued.into();
        let event = &queued.event;
        let audit_log_id = event.audit_log_id;
        let operation_type = event.operation_type.clone();
        let result = match tokio::time::timeout(self.timeout, self.dispatch_queued(&queued)).await {
            Ok(result) => result,
            Err(_) => Err(SecurityEventDispatchError::TimedOut {
                audit_log_id,
                operation_type: operation_type.clone(),
                timeout_secs: self.timeout.as_secs(),
            }),
        };
        Self::conclude(&self.stats, audit_log_id, &operation_type, result);
    }

    /// Count and log what became of one event.
    fn conclude(
        stats: &SecurityEventStats,
        audit_log_id: i32,
        operation_type: &str,
        result: Result<DispatchOutcome, SecurityEventDispatchError>,
    ) {
        match result {
            Ok(DispatchOutcome::Delivered) => {
                stats.delivered.fetch_add(1, Ordering::Relaxed);
                info!(audit_log_id, %operation_type, "security notification delivered");
            }
            Ok(DispatchOutcome::PartlyDelivered) => {
                stats.delivered.fetch_add(1, Ordering::Relaxed);
                stats.partly_delivered.fetch_add(1, Ordering::Relaxed);
                warn!(
                    audit_log_id,
                    %operation_type,
                    "security notification delivered, but not to every approved destination or recipient"
                );
            }
            Ok(DispatchOutcome::NoDestination) => {
                stats.undelivered.fetch_add(1, Ordering::Relaxed);
                warn!(
                    audit_log_id,
                    %operation_type,
                    "security notification not sent: no administrator has approved an enabled destination for security notifications"
                );
            }
            Ok(DispatchOutcome::Undelivered) => {
                stats.undelivered.fetch_add(1, Ordering::Relaxed);
                warn!(
                    audit_log_id,
                    %operation_type,
                    "security notification accepted by no destination; check the approved notification providers"
                );
            }
            // Counted by `conclude_when_settled`, as what it finally is.
            Ok(DispatchOutcome::StillSending { reached_someone }) => {
                info!(
                    audit_log_id,
                    %operation_type,
                    reached_someone,
                    "security notification still being sent to a destination that could not take it yet"
                );
            }
            Ok(outcome) => {
                debug!(audit_log_id, %operation_type, ?outcome, "no security notification for this audit log entry");
            }
            Err(error) => {
                stats.failed.fetch_add(1, Ordering::Relaxed);
                error!(audit_log_id, %operation_type, %error, "security notification failed");
            }
        }
    }

    /// Decide whether `event` is notified and send it.
    pub async fn dispatch(
        &self,
        event: &AuditedEvent,
    ) -> Result<DispatchOutcome, SecurityEventDispatchError> {
        self.dispatch_queued(&event.clone().into()).await
    }

    async fn dispatch_queued(
        &self,
        queued: &QueuedSecurityEvent,
    ) -> Result<DispatchOutcome, SecurityEventDispatchError> {
        let event = &queued.event;
        let audit_log_id = event.audit_log_id;
        let Some(matched) =
            classify_security_event(&event.operation_type, event.actor_user_id, &event.data)
                .map_err(|source| SecurityEventDispatchError::Classify {
                    audit_log_id,
                    source,
                })?
        else {
            return Ok(DispatchOutcome::NotASecurityEvent);
        };

        // A sign-in is judged before the setting is read: its network is
        // remembered even while the notification is off, so turning it back
        // on does not report every network used in the meantime.
        let new_network = if matched.rule.condition == SecurityEventCondition::NewSignInNetwork {
            match self.judge_sign_in(event, &matched).await? {
                SignIn::New(sign_in) => Some(sign_in),
                SignIn::NotNotified(outcome) => return Ok(outcome),
            }
        } else {
            None
        };

        let enabled = self
            .settings
            .notifies_event_recorded_at(matched.rule, event.recorded_at)
            .await
            .map_err(|source| SecurityEventDispatchError::Settings {
                event_key: matched.rule.key,
                audit_log_id,
                source,
            })?;
        if !enabled {
            if let Some(sign_in) = &new_network {
                Self::remember(&self.networks, sign_in, audit_log_id).await?;
            }
            return Ok(DispatchOutcome::TurnedOff);
        }

        let actor = match (&new_network, event.actor_user_id) {
            (Some(sign_in), _) => sign_in.actor.clone(),
            (None, Some(user_id)) => self.load_actor(user_id, audit_log_id).await?,
            (None, None) => None,
        };
        let notification = build_notification(&matched, queued, actor.as_ref());
        let outcome = self
            .send(&matched, audit_log_id, &notification, new_network.as_ref())
            .await?;
        // Only now: a network remembered before anybody was told of it would
        // hide the next sign-in from it as well. One that reaches somebody
        // later is remembered by `conclude_when_settled`.
        if let Some(sign_in) = new_network.filter(|_| outcome.reached_someone()) {
            Self::remember(&self.networks, &sign_in, audit_log_id).await?;
        }
        Ok(outcome)
    }

    /// Whether a completed sign-in is by an administrator from a network not
    /// remembered for the account.
    async fn judge_sign_in(
        &self,
        event: &AuditedEvent,
        matched: &SecurityEventMatch,
    ) -> Result<SignIn, SecurityEventDispatchError> {
        let audit_log_id = event.audit_log_id;
        let Some(user_id) = event.actor_user_id else {
            return Ok(SignIn::NotNotified(DispatchOutcome::NotAnAdministrator));
        };
        let actor = self.load_actor(user_id, audit_log_id).await?;
        // What the row recorded when the account signed in decides, so a role
        // removed since does not hide the sign-in. Only a row that could not
        // record it is judged by the role held now.
        let administrator = matched
            .signed_in_as_administrator
            .unwrap_or_else(|| actor.as_ref().is_some_and(|actor| actor.is_administrator));
        if !administrator {
            return Ok(SignIn::NotNotified(DispatchOutcome::NotAnAdministrator));
        }
        let Some(network) = event
            .ip_address
            .as_deref()
            .and_then(|ip| network_key(ip, event.network.as_ref()))
        else {
            return Ok(SignIn::NotNotified(DispatchOutcome::UnknownNetwork));
        };
        let known = self
            .networks
            .is_known(user_id, &network)
            .await
            .map_err(|source| SecurityEventDispatchError::SignInNetwork {
                operation: "look up",
                user_id,
                audit_log_id,
                source,
            })?;
        if known {
            return Ok(SignIn::NotNotified(DispatchOutcome::KnownNetwork));
        }
        Ok(SignIn::New(NewNetworkSignIn {
            user_id,
            network,
            actor,
        }))
    }

    async fn remember(
        networks: &SignInNetworkService,
        sign_in: &NewNetworkSignIn,
        audit_log_id: i32,
    ) -> Result<(), SecurityEventDispatchError> {
        networks
            .remember(sign_in.user_id, &sign_in.network)
            .await
            .map_err(|source| SecurityEventDispatchError::SignInNetwork {
                operation: "remember",
                user_id: sign_in.user_id,
                audit_log_id,
                source,
            })
    }

    /// Send `notification` to every approved destination, trying again the
    /// ones worth it ([`super::destinations::DeliveryOutcome::TryAgain`]):
    /// this loop is the only one that does, so a destination whose sender
    /// makes attempts of its own is not started again here, whether they are
    /// used up or still going on. While one is still going on (Temps Cloud's
    /// copy), the answer is [`DispatchOutcome::StillSending`] and the event is
    /// counted when that sender is done. A destination
    /// that said how long to wait is not asked sooner, and is given up when
    /// that is longer than `send_retry.max_delay`. One that accepted it is
    /// never sent it twice. One that did not answer in time is tried again
    /// only while nobody has accepted it: it may have the notification, and
    /// waiting for it again would hold up the events behind this one.
    async fn send(
        &self,
        matched: &SecurityEventMatch,
        audit_log_id: i32,
        notification: &NotificationData,
        new_network: Option<&NewNetworkSignIn>,
    ) -> Result<DispatchOutcome, SecurityEventDispatchError> {
        let attempts = self.send_retry.max_attempts.max(1);
        let mut progress = SendProgress::default();
        // What the last attempt left to do, or why it failed as a whole.
        let mut left: Result<Option<NextAttempt>, CoreNotificationError> = Ok(None);
        for attempt in 0..attempts {
            left = self
                .delivery
                .deliver(notification, &progress.skip())
                .await
                .map(|delivered| progress.record(delivered, self.send_retry.max_delay));
            let wait = match &left {
                Ok(None) => break,
                Ok(Some(next)) => next.wait,
                Err(_) => Duration::ZERO,
            };
            if attempt + 1 == attempts {
                break;
            }
            let wait = wait.max(self.send_retry.compute_delay(attempt));
            match &left {
                Ok(Some(next)) => warn!(
                    audit_log_id,
                    attempt = attempt + 1,
                    attempts,
                    retry_in_ms = wait.as_millis() as u64,
                    destinations = %Destinations(&next.destinations),
                    "security notification not accepted by every destination; trying those again"
                ),
                Ok(None) => {}
                Err(error) => warn!(
                    audit_log_id,
                    attempt = attempt + 1,
                    attempts,
                    retry_in_ms = wait.as_millis() as u64,
                    %error,
                    "sending the security notification failed; trying again"
                ),
            }
            tokio::time::sleep(wait).await;
        }
        let nothing_left = left.map(|next| next.is_none());
        if !progress.still_trying.is_empty() {
            let reached_someone = !progress.accepted.is_empty();
            self.conclude_when_settled(
                matched,
                audit_log_id,
                notification,
                // Remembered by the caller when somebody has it already.
                new_network.filter(|_| !reached_someone).cloned(),
                progress,
                nothing_left,
            );
            return Ok(DispatchOutcome::StillSending { reached_someone });
        }
        progress
            .outcome(nothing_left)
            .map_err(|source| SecurityEventDispatchError::Send {
                event_key: matched.rule.key,
                audit_log_id,
                source,
            })
    }

    /// Count and log the event once the senders that went on trying are
    /// done, in a task of its own: the queue goes on with the next event.
    /// One that does not settle within the time an event has is counted as
    /// not delivered there. The network of `new_network` is remembered when
    /// the notification of it reaches somebody only now.
    fn conclude_when_settled(
        &self,
        matched: &SecurityEventMatch,
        audit_log_id: i32,
        notification: &NotificationData,
        new_network: Option<NewNetworkSignIn>,
        mut progress: SendProgress,
        nothing_left: Result<bool, CoreNotificationError>,
    ) {
        let (delivery, stats, within) = (self.delivery.clone(), self.stats.clone(), self.timeout);
        let networks = self.networks.clone();
        let (event_key, operation_type) = (matched.rule.key, matched.operation.audit_operation);
        let notification = notification.clone();
        let settle = async move {
            let settled = tokio::time::timeout(within, delivery.settled(&notification))
                .await
                .unwrap_or_default();
            progress.settle(settled);
            let mut result =
                progress
                    .outcome(nothing_left)
                    .map_err(|source| SecurityEventDispatchError::Send {
                        event_key,
                        audit_log_id,
                        source,
                    });
            let reached_someone = matches!(&result, Ok(outcome) if outcome.reached_someone());
            if let Some(sign_in) = new_network.filter(|_| reached_someone) {
                if let Err(error) = Self::remember(&networks, &sign_in, audit_log_id).await {
                    result = Err(error);
                }
            }
            Self::conclude(&stats, audit_log_id, operation_type, result);
        };
        let mut settling = self.settling.lock().unwrap_or_else(PoisonError::into_inner);
        while settling.try_join_next().is_some() {}
        settling.spawn(settle);
    }

    /// Wait until every event waiting for a sender has been counted.
    #[cfg(test)]
    async fn all_settled(&self) {
        let mut settling =
            std::mem::take(&mut *self.settling.lock().unwrap_or_else(PoisonError::into_inner));
        while settling.join_next().await.is_some() {}
    }

    async fn load_actor(
        &self,
        user_id: i32,
        audit_log_id: i32,
    ) -> Result<Option<Actor>, SecurityEventDispatchError> {
        // `$2` onwards are the administrator role names, one parameter each.
        let role_params = (0..ADMINISTRATOR_ROLES.len())
            .map(|index| format!("${}", index + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let mut values: Vec<sea_orm::Value> = vec![user_id.into()];
        values.extend(ADMINISTRATOR_ROLES.iter().map(|role| (*role).into()));
        Actor::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!(
                "SELECT u.name, u.email, EXISTS (
                   SELECT 1 FROM user_roles ur
                   JOIN roles r ON r.id = ur.role_id
                   WHERE ur.user_id = u.id AND r.name IN ({role_params})
               ) AS is_administrator
               FROM users u WHERE u.id = $1"
            ),
            values,
        ))
        .one(self.db.as_ref())
        .await
        .map_err(|source: DbErr| SecurityEventDispatchError::Actor {
            user_id,
            audit_log_id,
            source,
        })
    }
}

/// The notification for a matched event: who did what to which object, from
/// where and when. Built only from the actor's account, the rule's declared
/// details and the request's origin; the audit payload is never copied
/// wholesale, and the request's user agent (free text the caller chose) is
/// left out.
fn build_notification(
    matched: &SecurityEventMatch,
    queued: &QueuedSecurityEvent,
    actor: Option<&Actor>,
) -> NotificationData {
    let event = &queued.event;
    let who = match (actor, event.actor_user_id) {
        (Some(actor), _) => actor.display(),
        // The account was deleted after the event was audited.
        (None, Some(user_id)) => format!("User #{user_id}"),
        (None, None) => "A caller without a user account".to_string(),
    };

    // Email providers send a message that starts like an HTML document as
    // raw HTML; an account name must not be able to choose that.
    let who = if who.trim_start().starts_with('<') {
        format!("User {who}")
    } else {
        who
    };
    let mut lines = vec![
        format!("{who} {}.", matched.operation.action),
        String::new(),
    ];
    lines.extend(
        matched
            .details
            .iter()
            .map(|(label, value)| format!("{label}: {value}")),
    );
    if let Some(ip_address) = event.ip_address.as_deref() {
        lines.push(format!(
            "From: {}",
            describe_origin(ip_address, event.network.as_ref())
        ));
    }
    lines.push(format!(
        "When: {}",
        event
            .recorded_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    ));
    if let Some(repeats) = queued.repeats {
        lines.push(format!(
            "Repeated: {} more {}, last at {} (audit log entry {})",
            repeats.count,
            if repeats.count == 1 { "time" } else { "times" },
            repeats
                .last_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            repeats.last_audit_log_id
        ));
    }
    lines.push(format!(
        "Audit log entry: {} ({})",
        event.audit_log_id, event.operation_type
    ));

    let mut metadata = HashMap::new();
    metadata.insert("event_kind".to_string(), matched.rule.key.to_string());
    metadata.insert("resource_type".to_string(), "security_event".to_string());
    metadata.insert("audit_operation".to_string(), event.operation_type.clone());
    metadata.insert("audit_log_id".to_string(), event.audit_log_id.to_string());
    if let Some(user_id) = event.actor_user_id {
        metadata.insert("actor_user_id".to_string(), user_id.to_string());
    }

    NotificationData {
        id: uuid::Uuid::new_v4().to_string(),
        title: matched.rule.label.to_string(),
        message: lines.join("\n"),
        notification_type: NotificationType::Alert,
        priority: match matched.rule.severity {
            SecurityEventSeverity::Warning => NotificationPriority::Normal,
            SecurityEventSeverity::Critical => NotificationPriority::Critical,
        },
        severity: Some(matched.rule.severity.as_str().to_string()),
        timestamp: event.recorded_at,
        metadata,
        // Repeated alerts are normally batched for a while. A security event
        // must not be: one harmless event would hide the next one.
        bypass_throttling: true,
        // About the instance, whatever project it touched: it goes to the
        // approved destinations, and routes do not apply to it.
        project_id: None,
        environment_id: None,
        source: Some(NotificationSource::Platform),
        extra_sources: Vec::new(),
    }
}

/// The running notifier task. Dropping it stops the task; events still
/// queued are not sent.
pub struct SecurityEventWorker {
    handle: JoinHandle<()>,
}

impl SecurityEventWorker {
    /// Start draining `receiver` with `dispatcher`, one event at a time.
    pub fn spawn(dispatcher: SecurityEventDispatcher, mut receiver: SecurityEventReceiver) -> Self {
        let handle = tokio::spawn(async move {
            while let Some(queued) = receiver.recv().await {
                dispatcher.process(queued).await;
            }
            debug!("security event queue closed; notifier stopped");
        });
        Self { handle }
    }
}

impl Drop for SecurityEventWorker {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[cfg(test)]
mod tests;
