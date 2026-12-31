// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Changing which security notifications are sent and who receives them: the
//! change, its audit record and the notice to a destination it removes.

use std::sync::Arc;

use chrono::Utc;
use serde::Serialize;
use temps_audit::AuditService;
use temps_core::security_events::NOTIFICATION_SETTINGS_OPERATION;
use temps_core::{AuditContext, AuditOperation};
use tracing::{error, info};

use super::departed::{actor_name, departed_destination_notice};
use super::destinations::SecurityDestinationId;
use super::error::SecurityNotificationSettingsError;
use super::settings::{
    SecurityDestinationChange, SecurityNotificationChange, SecurityNotificationSettingsService,
};
use crate::services::NotificationService;

#[derive(Debug, Clone, Serialize)]
struct SecurityNotificationSettingsUpdatedAudit {
    context: AuditContext,
    turned_on: Vec<&'static str>,
    turned_off: Vec<&'static str>,
    destinations_approved: Vec<String>,
    destinations_removed: Vec<String>,
}

impl AuditOperation for SecurityNotificationSettingsUpdatedAudit {
    fn operation_type(&self) -> String {
        NOTIFICATION_SETTINGS_OPERATION.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }
    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }
    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Applies a change to the security notification settings.
pub struct SecurityNotificationChangeService {
    settings: Arc<SecurityNotificationSettingsService>,
    notifications: Arc<NotificationService>,
    /// The audit writer itself, not the `AuditLogger` indirection: a settings
    /// change writes its record inside the settings transaction, which only
    /// the writer can do.
    audit: Arc<AuditService>,
}

impl SecurityNotificationChangeService {
    pub fn new(
        settings: Arc<SecurityNotificationSettingsService>,
        notifications: Arc<NotificationService>,
        audit: Arc<AuditService>,
    ) -> Self {
        Self {
            settings,
            notifications,
            audit,
        }
    }

    /// Store the change and record it, or leave nothing changed.
    ///
    /// The audit record is what notifies the other administrators that a
    /// notification was turned off. It is written through the settings
    /// transaction, so the change and its record commit together or not at
    /// all on one connection, and it is offered to the notifier only once
    /// both are committed: nobody is told of a change that was rolled back,
    /// and the notifier never acts on a change nobody was told about. Where
    /// the request came from is resolved before the transaction opens, since
    /// that lookup reads the pool.
    pub async fn apply(
        &self,
        changes: Vec<SecurityNotificationChange>,
        destination_changes: Vec<SecurityDestinationChange>,
        actor: Option<temps_entities::users::Model>,
        context: AuditContext,
    ) -> Result<(), SecurityNotificationSettingsError> {
        let user_id = context.user_id;
        let result = self
            .store(changes, destination_changes, actor, context)
            .await;
        if let Err(error) = &result {
            log_operational(error, Some(user_id));
        }
        result
    }

    async fn store(
        &self,
        changes: Vec<SecurityNotificationChange>,
        destination_changes: Vec<SecurityDestinationChange>,
        actor: Option<temps_entities::users::Model>,
        context: AuditContext,
    ) -> Result<(), SecurityNotificationSettingsError> {
        // A request that will be refused costs nothing, not even the lookup.
        SecurityNotificationSettingsService::validate(&changes, &destination_changes)?;
        // Approving Temps Cloud while it delivers nothing would decide now
        // where notifications go once somebody turns it on.
        let cloud_key = SecurityDestinationId::TempsCloud.to_string();
        if !self.notifications.cloud_notifications_available()
            && destination_changes
                .iter()
                .any(|change| change.approved && change.key == cloud_key)
        {
            return Err(SecurityNotificationSettingsError::UnknownDestination { key: cloud_key });
        }

        let user_id = context.user_id;
        let ip_address = context.ip_address.clone();
        let origin = self
            .audit
            .resolve_origin(NOTIFICATION_SETTINGS_OPERATION, ip_address.clone())
            .await;
        // Taken by provider changes too, so an approval and an edit of the
        // same provider never overlap, and what this change takes away is its
        // own.
        let channel_change = if destination_changes.is_empty() {
            None
        } else {
            let lock = self.notifications.lock_channel_changes().await;
            let before = self.notifications.snapshot_destinations().await.map_err(
                SecurityNotificationSettingsError::database("load the destinations of"),
            )?;
            Some((lock, before))
        };
        let writer = self.audit.clone();
        let (update, stored) = self
            .settings
            .update(
                &changes,
                &destination_changes,
                Some(user_id).filter(|id| *id != 0),
                move |update, txn| {
                    Box::pin(async move {
                        let audit = SecurityNotificationSettingsUpdatedAudit {
                            context,
                            turned_on: update.turned_on,
                            turned_off: update.turned_off,
                            destinations_approved: update.destinations_approved,
                            destinations_removed: update.destinations_removed,
                        };
                        writer.insert_audit_log(origin, &audit, txn).await
                    })
                },
            )
            .await?;
        let Some(stored) = stored else {
            return Ok(());
        };
        self.audit.publish(stored);
        info!(
            user_id,
            turned_on = ?update.turned_on,
            turned_off = ?update.turned_off,
            destinations_approved = ?update.destinations_approved,
            destinations_removed = ?update.destinations_removed,
            "security notification settings changed"
        );
        if update.destinations_removed.is_empty() {
            return Ok(());
        }
        // A destination it removed no longer receives the notification of the
        // change itself.
        let notice = departed_destination_notice(
            NOTIFICATION_SETTINGS_OPERATION,
            &actor_name(actor.as_ref()),
            &[(
                "destinations_removed",
                update.destinations_removed.join("; "),
            )],
            ip_address.as_deref(),
            Utc::now(),
        );
        if let (Some((lock, before)), Some(notice)) = (channel_change, notice) {
            self.notifications.tell_departed_in_background(
                lock,
                before,
                notice,
                NOTIFICATION_SETTINGS_OPERATION,
            );
        }
        Ok(())
    }
}

/// Log a failure of the server's own (not a refused request). Called where
/// the failure happens, inside the task that outlives the request, so a
/// client that disconnected does not take the log line with it.
pub(super) fn log_operational(error: &SecurityNotificationSettingsError, user_id: Option<i32>) {
    if matches!(
        error,
        SecurityNotificationSettingsError::Database { .. }
            | SecurityNotificationSettingsError::NotRecorded { .. }
    ) {
        error!(user_id, error = %error, "security notification settings operation failed");
    }
}
