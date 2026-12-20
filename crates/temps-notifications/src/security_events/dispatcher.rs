// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Turns queued audit events into notifications.
//!
//! One task drains the queue and handles one event at a time: classify it
//! against the declared rules, apply the settings, look up who acted, and
//! send through the notification service. Nothing here can reach back into
//! the audited operation: by the time an event is read, that request has
//! finished.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{DatabaseBackend, DatabaseConnection, DbErr, FromQueryResult, Statement};
use temps_core::notifications::{
    NotificationData, NotificationError as CoreNotificationError, NotificationPriority,
    NotificationService as CoreNotificationService, NotificationType,
};
use temps_core::retry::RetryConfig;
use temps_core::security_events::{
    classify_security_event, SecurityEventCondition, SecurityEventMatch, SecurityEventSeverity,
    ADMINISTRATOR_ROLES,
};
use temps_core::AuditedEvent;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use super::error::SecurityEventDispatchError;
use super::networks::{describe_origin, network_key, SignInNetworkService};
use super::queue::SecurityEventStats;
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
    /// Sent, and at least one destination accepted it.
    Delivered,
    /// Sent, and no destination accepted it.
    Undelivered,
}

/// Why one send attempt reached nobody.
#[derive(Debug)]
enum SendAttemptError {
    /// The send worked and no destination accepted the notification.
    NotAccepted,
    /// The send failed.
    Failed(CoreNotificationError),
}

impl fmt::Display for SendAttemptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAccepted => f.write_str("no destination accepted the security notification"),
            Self::Failed(source) => write!(f, "sending the security notification failed: {source}"),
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

pub struct SecurityEventDispatcher {
    db: Arc<DatabaseConnection>,
    settings: Arc<SecurityNotificationSettingsService>,
    networks: SignInNetworkService,
    notifier: Arc<dyn CoreNotificationService>,
    stats: Arc<SecurityEventStats>,
    send_retry: RetryConfig,
    timeout: Duration,
}

impl SecurityEventDispatcher {
    pub fn new(
        db: Arc<DatabaseConnection>,
        settings: Arc<SecurityNotificationSettingsService>,
        notifier: Arc<dyn CoreNotificationService>,
        stats: Arc<SecurityEventStats>,
    ) -> Self {
        Self {
            networks: SignInNetworkService::new(db.clone()),
            db,
            settings,
            notifier,
            stats,
            send_retry: RetryConfig::new(3),
            timeout: DISPATCH_TIMEOUT,
        }
    }

    /// Handle one event to the end: dispatch it under the timeout, count the
    /// result and log it. Never returns an error; there is nobody to give
    /// one to.
    pub async fn process(&self, event: AuditedEvent) {
        let audit_log_id = event.audit_log_id;
        let operation_type = event.operation_type.clone();
        let result = match tokio::time::timeout(self.timeout, self.dispatch(&event)).await {
            Ok(result) => result,
            Err(_) => Err(SecurityEventDispatchError::TimedOut {
                audit_log_id,
                operation_type: operation_type.clone(),
                timeout_secs: self.timeout.as_secs(),
            }),
        };
        match result {
            Ok(DispatchOutcome::Delivered) => {
                self.stats.delivered.fetch_add(1, Ordering::Relaxed);
                info!(audit_log_id, %operation_type, "security notification delivered");
            }
            Ok(DispatchOutcome::Undelivered) => {
                self.stats.undelivered.fetch_add(1, Ordering::Relaxed);
                warn!(
                    audit_log_id,
                    %operation_type,
                    "security notification reached no destination; check the notification providers and routes"
                );
            }
            Ok(outcome) => {
                debug!(audit_log_id, %operation_type, ?outcome, "no security notification for this audit log entry");
            }
            Err(error) => {
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                error!(audit_log_id, %operation_type, %error, "security notification failed");
            }
        }
    }

    /// Decide whether `event` is notified and send it.
    pub async fn dispatch(
        &self,
        event: &AuditedEvent,
    ) -> Result<DispatchOutcome, SecurityEventDispatchError> {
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

        let is_sign_in = matched.rule.condition == SecurityEventCondition::NewSignInNetwork;
        // A sign-in is resolved before the setting is read: the network is
        // remembered even while the notification is off, so turning it back
        // on does not report every network used in the meantime.
        let actor = if is_sign_in {
            let Some(user_id) = event.actor_user_id else {
                return Ok(DispatchOutcome::NotAnAdministrator);
            };
            let Some(actor) = self.load_actor(user_id, audit_log_id).await? else {
                return Ok(DispatchOutcome::NotAnAdministrator);
            };
            if !actor.is_administrator {
                return Ok(DispatchOutcome::NotAnAdministrator);
            }
            let Some(network) = event
                .ip_address
                .as_deref()
                .and_then(|ip| network_key(ip, event.network.as_ref()))
            else {
                return Ok(DispatchOutcome::UnknownNetwork);
            };
            let first_seen = self
                .networks
                .observe(user_id, &network)
                .await
                .map_err(|source| SecurityEventDispatchError::SignInNetwork {
                    user_id,
                    audit_log_id,
                    source,
                })?;
            if !first_seen {
                return Ok(DispatchOutcome::KnownNetwork);
            }
            Some(actor)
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
            return Ok(DispatchOutcome::TurnedOff);
        }

        let actor = match (actor, event.actor_user_id) {
            (Some(actor), _) => Some(actor),
            (None, Some(user_id)) => self.load_actor(user_id, audit_log_id).await?,
            (None, None) => None,
        };
        let notification = build_notification(&matched, event, actor.as_ref());
        let notifier = &self.notifier;
        // A send no destination accepted is retried like a failed one: the
        // providers absorb their own errors, so a transient outage of every
        // destination looks like this.
        let attempt = self
            .send_retry
            .retry(|| {
                let notification = notification.clone();
                async move {
                    match notifier.send_notification_confirmed(notification).await {
                        Ok(true) => Ok(()),
                        Ok(false) => Err(SendAttemptError::NotAccepted),
                        Err(source) => Err(SendAttemptError::Failed(source)),
                    }
                }
            })
            .await;
        match attempt {
            Ok(()) => Ok(DispatchOutcome::Delivered),
            Err(SendAttemptError::NotAccepted) => Ok(DispatchOutcome::Undelivered),
            Err(SendAttemptError::Failed(source)) => Err(SecurityEventDispatchError::Send {
                event_key: matched.rule.key,
                audit_log_id,
                source,
            }),
        }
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
    event: &AuditedEvent,
    actor: Option<&Actor>,
) -> NotificationData {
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
    }
}

/// The running notifier task. Dropping it stops the task; events still
/// queued are not sent.
pub struct SecurityEventWorker {
    handle: JoinHandle<()>,
}

impl SecurityEventWorker {
    /// Start draining `receiver` with `dispatcher`, one event at a time.
    pub fn spawn(
        dispatcher: SecurityEventDispatcher,
        mut receiver: mpsc::Receiver<AuditedEvent>,
    ) -> Self {
        let handle = tokio::spawn(async move {
            while let Some(event) = receiver.recv().await {
                dispatcher.process(event).await;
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
