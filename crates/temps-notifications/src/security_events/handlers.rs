// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP surface of the security notification settings.

use std::sync::Arc;

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_audit::AuditService;
use temps_authz::{permission_guard, RequireAuth};
use temps_core::ai_tool_call::AiToolCall;
use temps_core::problemdetails::{self, Problem};
use temps_core::security_events::NOTIFICATION_SETTINGS_OPERATION;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use tracing::{error, info, warn};
use utoipa::{OpenApi, ToSchema};

use super::departed::{actor_name, departed_destination_notice};
use super::destinations::SecurityDestinationId;
use super::error::SecurityNotificationSettingsError;
use super::networks::MAX_REMEMBERED_NETWORKS_PER_ACCOUNT;
use super::queue::{SecurityEventStats, SECURITY_EVENT_QUEUE_CAPACITY};
use super::settings::{
    SecurityDestinationChange, SecurityNotificationChange, SecurityNotificationSetting,
    SecurityNotificationSettingsService, SecurityNotificationUpdate,
};
use crate::services::{DestinationSnapshot, NotificationService, SecurityDestination};

pub struct SecurityNotificationState {
    settings: Arc<SecurityNotificationSettingsService>,
    notifications: Arc<NotificationService>,
    stats: Arc<SecurityEventStats>,
    /// The audit writer itself, not the `AuditLogger` indirection: a settings
    /// change writes its record inside the settings transaction, which only
    /// the writer can do.
    audit_service: Arc<AuditService>,
}

impl SecurityNotificationState {
    pub fn new(
        settings: Arc<SecurityNotificationSettingsService>,
        notifications: Arc<NotificationService>,
        stats: Arc<SecurityEventStats>,
        audit_service: Arc<AuditService>,
    ) -> Self {
        Self {
            settings,
            notifications,
            stats,
            audit_service,
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(get_security_notifications, update_security_notifications),
    components(schemas(
        SecurityNotificationsResponse,
        SecurityNotificationEventResponse,
        SecurityNotificationDestinationResponse,
        UpdateSecurityNotificationsRequest,
        UpdateSecurityNotificationEvent,
        UpdateSecurityNotificationDestination,
    )),
    tags(
        (name = "Security Notifications", description = "Which security events notify, and which destinations an administrator approved to receive them")
    )
)]
pub struct SecurityNotificationsApiDoc;

/// One security notification and whether it is sent.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SecurityNotificationEventResponse {
    /// Stable identifier of the notification.
    pub key: String,
    pub label: String,
    pub description: String,
    /// Severity it is sent at.
    pub severity: String,
    pub enabled: bool,
    /// `false` for the notifications that report changes to these settings
    /// and to the providers that receive security notifications.
    pub can_be_turned_off: bool,
    /// When an administrator last changed it; absent when never changed.
    pub updated_at: Option<DateTime<Utc>>,
}

impl From<SecurityNotificationSetting> for SecurityNotificationEventResponse {
    fn from(setting: SecurityNotificationSetting) -> Self {
        Self {
            key: setting.rule.key.to_string(),
            label: setting.rule.label.to_string(),
            description: setting.rule.description.to_string(),
            severity: setting.rule.severity.as_str().to_string(),
            enabled: setting.enabled,
            can_be_turned_off: setting.rule.can_be_turned_off,
            updated_at: setting.updated_at,
        }
    }
}

/// A place security notifications can be sent to: a notification provider, or
/// Temps Cloud.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SecurityNotificationDestinationResponse {
    /// Stable identifier: `provider:<id>`, or `temps_cloud`.
    #[schema(example = "provider:3")]
    pub key: String,
    /// The notification provider; absent for Temps Cloud.
    pub provider_id: Option<i32>,
    pub name: String,
    /// The provider type; `cloud` for Temps Cloud.
    pub destination_type: String,
    /// Whether it delivers notifications at all.
    pub enabled: bool,
    /// Whether an administrator approved it to receive security
    /// notifications. They say who did what, with the email address and the
    /// IP address of the account.
    pub approved: bool,
}

impl From<SecurityDestination> for SecurityNotificationDestinationResponse {
    fn from(destination: SecurityDestination) -> Self {
        Self {
            key: destination.id.to_string(),
            provider_id: destination.id.provider_id(),
            name: destination.name,
            destination_type: destination.destination_type,
            enabled: destination.enabled,
            approved: destination.approved,
        }
    }
}

/// The security notifications, who receives them, and what the
/// notifier has had to give up on since the server started.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SecurityNotificationsResponse {
    /// Whether an approved destination would receive them.
    pub configured: bool,
    /// What is missing, when `configured` is false.
    pub reason: Option<String>,
    /// Console path that fixes it, when `configured` is false.
    pub setup_path: Option<String>,
    pub events: Vec<SecurityNotificationEventResponse>,
    /// Every destination that can be approved. Security notifications go to
    /// the approved ones only; notification routes do not apply to them.
    pub destinations: Vec<SecurityNotificationDestinationResponse>,
    /// Events not notified since the server started because the queue between
    /// the audit log and the notifier was full or the notifier had stopped.
    pub dropped_events: u64,
    /// Notifications since the server started that no destination accepted,
    /// or for which none was approved.
    pub undelivered_events: u64,
    /// Notifications since the server started that some approved destinations
    /// accepted and others did not.
    pub partly_delivered_events: u64,
    /// Events since the server started whose notification failed with an
    /// error.
    pub failed_events: u64,
    /// Events the queue holds before it drops new ones.
    pub queue_capacity: u64,
    /// Networks remembered per administrator for new-network sign-ins.
    pub remembered_networks_per_account: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSecurityNotificationEvent {
    /// Key of the notification, as listed by the GET endpoint.
    pub key: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSecurityNotificationDestination {
    /// Key of the destination, as listed by the GET endpoint.
    #[schema(example = "provider:3")]
    pub key: String,
    /// Whether it receives security notifications.
    pub approved: bool,
}

/// The notifications and destinations to change. Ones not listed keep their
/// setting.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSecurityNotificationsRequest {
    #[serde(default)]
    pub events: Vec<UpdateSecurityNotificationEvent>,
    #[serde(default)]
    pub destinations: Vec<UpdateSecurityNotificationDestination>,
}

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

impl From<SecurityNotificationSettingsError> for Problem {
    fn from(error: SecurityNotificationSettingsError) -> Self {
        let detail = error.to_string();
        match error {
            SecurityNotificationSettingsError::UnknownEvent { key } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_type("https://temps.sh/probs/unknown-security-notification")
                    .with_title("Unknown security notification")
                    .with_detail(detail)
                    .with_value("key", key)
            }
            SecurityNotificationSettingsError::DuplicateEvent { key } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_type("https://temps.sh/probs/duplicate-security-notification")
                    .with_title("Security notification listed twice")
                    .with_detail(detail)
                    .with_value("key", key)
            }
            SecurityNotificationSettingsError::CannotBeTurnedOff { key } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_type("https://temps.sh/probs/security-notification-always-on")
                    .with_title("Security notification cannot be turned off")
                    .with_detail(detail)
                    .with_value("key", key)
            }
            SecurityNotificationSettingsError::UnknownDestination { key } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_type("https://temps.sh/probs/unknown-security-notification-destination")
                    .with_title("Unknown notification destination")
                    .with_detail(detail)
                    .with_value("key", key)
            }
            SecurityNotificationSettingsError::DuplicateDestination { key } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_type("https://temps.sh/probs/duplicate-security-notification-destination")
                    .with_title("Notification destination listed twice")
                    .with_detail(detail)
                    .with_value("key", key)
            }
            SecurityNotificationSettingsError::NoChanges => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_type("https://temps.sh/probs/no-security-notification-changes")
                    .with_title("No security notification to change")
                    .with_detail(detail)
            }
            SecurityNotificationSettingsError::Database { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Security notification settings unavailable")
                    .with_detail("The security notification settings could not be read or stored")
            }
            SecurityNotificationSettingsError::NotRecorded { .. } => problemdetails::new(
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .with_title("Security notification settings not changed")
            .with_detail(
                "The audit record for this change could not be written, so nothing was changed",
            ),
        }
    }
}

/// Log a failure of the server's own (not a refused request). Called where
/// the failure happens, inside the task that outlives the request, so a
/// client that disconnected does not take the log line with it.
fn log_operational(error: &SecurityNotificationSettingsError, user_id: Option<i32>) {
    if matches!(
        error,
        SecurityNotificationSettingsError::Database { .. }
            | SecurityNotificationSettingsError::NotRecorded { .. }
    ) {
        error!(user_id, error = %error, "security notification settings operation failed");
    }
}

/// Why no approved destination would receive a security notification, and the
/// console path that fixes it. `None` when one would.
fn delivery_gap(destinations: &[SecurityDestination]) -> Option<(&'static str, &'static str)> {
    const SECURITY_TAB: &str = "/settings/notifications?tab=security";
    const PROVIDERS: &str = "/settings/notifications";
    const TEMPS_CLOUD: &str = "/settings/cloud";
    if destinations
        .iter()
        .any(|destination| destination.approved && destination.enabled)
    {
        return None;
    }
    Some(if destinations.is_empty() {
        (
            "No notification provider is configured",
            "/settings/notifications/new",
        )
    } else if destinations.iter().any(|destination| destination.approved) {
        (
            "Every destination approved for security notifications is disabled or not connected",
            // Approving another one helps only when that one can be sent to.
            if destinations.iter().any(|destination| destination.enabled) {
                SECURITY_TAB
            } else if destinations.iter().any(|destination| {
                destination.approved && destination.id != SecurityDestinationId::TempsCloud
            }) {
                PROVIDERS
            } else {
                TEMPS_CLOUD
            },
        )
    } else {
        (
            "No destination is approved to receive security notifications",
            SECURITY_TAB,
        )
    })
}

async fn load_response(
    state: &SecurityNotificationState,
) -> Result<SecurityNotificationsResponse, SecurityNotificationSettingsError> {
    let load = async {
        let events = state.settings.list().await?;
        let destinations = state.notifications.security_destinations().await.map_err(
            SecurityNotificationSettingsError::database("load the destinations of"),
        )?;
        Ok((events, destinations))
    };
    let (events, destinations) = load
        .await
        .inspect_err(|error| log_operational(error, None))?;
    let gap = delivery_gap(&destinations);
    Ok(SecurityNotificationsResponse {
        configured: gap.is_none(),
        reason: gap.map(|(reason, _)| reason.to_string()),
        setup_path: gap.map(|(_, setup_path)| setup_path.to_string()),
        events: events.into_iter().map(Into::into).collect(),
        destinations: destinations.into_iter().map(Into::into).collect(),
        dropped_events: state.stats.dropped(),
        undelivered_events: state.stats.undelivered(),
        partly_delivered_events: state.stats.partly_delivered(),
        failed_events: state.stats.failed(),
        queue_capacity: SECURITY_EVENT_QUEUE_CAPACITY as u64,
        remembered_networks_per_account: MAX_REMEMBERED_NETWORKS_PER_ACCOUNT,
    })
}

/// List the security notifications and the destinations that receive them
#[utoipa::path(
    get,
    path = "/security-notifications",
    responses(
        (status = 200, description = "Security notifications, their settings and destinations", body = SecurityNotificationsResponse),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    tag = "Security Notifications",
    security(("bearer_auth" = []))
)]
async fn get_security_notifications(
    State(state): State<Arc<SecurityNotificationState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<Json<SecurityNotificationsResponse>, Problem> {
    permission_guard!(auth, SettingsRead);
    Ok(Json(load_response(&state).await?))
}

/// Store the change and record it, or leave nothing changed.
///
/// The audit record is what notifies the other administrators that a
/// notification was turned off. It is written through the settings
/// transaction, so the change and its record commit together or not at all
/// on one connection, and it is offered to the notifier only once both are
/// committed: nobody is told of a change that was rolled back, and the
/// notifier never acts on a change nobody was told about. Where the request
/// came from is resolved before the transaction opens, since that lookup
/// reads the pool.
async fn apply_update(
    state: Arc<SecurityNotificationState>,
    request: UpdateSecurityNotificationsRequest,
    actor: Option<temps_entities::users::Model>,
    context: AuditContext,
) -> Result<(), SecurityNotificationSettingsError> {
    let user_id = context.user_id;
    let result = store_update(&state, request, actor, context).await;
    if let Err(error) = &result {
        log_operational(error, Some(user_id));
    }
    result
}

async fn store_update(
    state: &SecurityNotificationState,
    request: UpdateSecurityNotificationsRequest,
    actor: Option<temps_entities::users::Model>,
    context: AuditContext,
) -> Result<(), SecurityNotificationSettingsError> {
    let changes: Vec<_> = request
        .events
        .into_iter()
        .map(|event| SecurityNotificationChange {
            key: event.key,
            enabled: event.enabled,
        })
        .collect();
    let destination_changes: Vec<_> = request
        .destinations
        .into_iter()
        .map(|destination| SecurityDestinationChange {
            key: destination.key,
            approved: destination.approved,
        })
        .collect();
    // A request that will be refused costs nothing, not even the lookup.
    SecurityNotificationSettingsService::validate(&changes, &destination_changes)?;
    // Approving Temps Cloud while it delivers nothing would decide now where
    // notifications go once somebody turns it on.
    let cloud_key = SecurityDestinationId::TempsCloud.to_string();
    if !state.notifications.cloud_notifications_available()
        && destination_changes
            .iter()
            .any(|change| change.approved && change.key == cloud_key)
    {
        return Err(SecurityNotificationSettingsError::UnknownDestination { key: cloud_key });
    }

    let user_id = context.user_id;
    let ip_address = context.ip_address.clone();
    let audit_service = state.audit_service.clone();
    let origin = audit_service
        .resolve_origin(NOTIFICATION_SETTINGS_OPERATION, ip_address.clone())
        .await;
    // Taken by provider changes too, so an approval and an edit of the same
    // provider never overlap, and what this change takes away is its own.
    let channel_change = if destination_changes.is_empty() {
        None
    } else {
        let lock = state.notifications.lock_channel_changes().await;
        let before = state.notifications.snapshot_destinations().await.map_err(
            SecurityNotificationSettingsError::database("load the destinations of"),
        )?;
        Some((lock, before))
    };
    let writer = audit_service.clone();
    let (update, stored) = state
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
    audit_service.publish(stored);
    info!(
        user_id,
        turned_on = ?update.turned_on,
        turned_off = ?update.turned_off,
        destinations_approved = ?update.destinations_approved,
        destinations_removed = ?update.destinations_removed,
        "security notification settings changed"
    );
    if let Some((lock, before)) = channel_change {
        if !update.destinations_removed.is_empty() {
            tell_removed_destinations(state, lock, before, actor, &update, ip_address);
        }
    }
    Ok(())
}

/// Tell the destinations a change removed, on a task of its own: they no
/// longer receive the notification of the change itself.
fn tell_removed_destinations(
    state: &SecurityNotificationState,
    channel_change: tokio::sync::OwnedMutexGuard<()>,
    before: DestinationSnapshot,
    actor: Option<temps_entities::users::Model>,
    update: &SecurityNotificationUpdate,
    ip_address: Option<String>,
) {
    let Some(notice) = departed_destination_notice(
        NOTIFICATION_SETTINGS_OPERATION,
        &actor_name(actor.as_ref()),
        &[(
            "destinations_removed",
            update.destinations_removed.join("; "),
        )],
        ip_address.as_deref(),
        Utc::now(),
    ) else {
        return;
    };
    let notifications = state.notifications.clone();
    tokio::spawn(async move {
        let departures = notifications.departed_since(before).await;
        drop(channel_change);
        match departures {
            Ok(departures) if departures.is_empty() => {}
            // Each destination has its own time limit, so this ends.
            Ok(departures) => {
                notifications.tell_departed(departures, &notice).await;
            }
            Err(error) => warn!(
                error = %error,
                "could not work out which destinations no longer receive security notifications; they were not told"
            ),
        }
    });
}

/// Turn security notifications on or off, and approve who receives them
///
/// The change is itself a security event: the approved destinations are
/// notified of it, one it removes included, and that notification cannot be
/// turned off.
#[utoipa::path(
    put,
    path = "/security-notifications",
    request_body = UpdateSecurityNotificationsRequest,
    responses(
        (status = 200, description = "The settings after the change", body = SecurityNotificationsResponse),
        (status = 400, description = "Unknown or repeated notification or destination, a notification that cannot be turned off, or nothing to change", body = temps_core::problemdetails::ProblemDetails),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "Internal server error", body = temps_core::problemdetails::ProblemDetails)
    ),
    tag = "Security Notifications",
    security(("bearer_auth" = []))
)]
async fn update_security_notifications(
    State(state): State<Arc<SecurityNotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Json(request): Json<UpdateSecurityNotificationsRequest>,
) -> Result<Json<SecurityNotificationsResponse>, Problem> {
    permission_guard!(auth, SettingsWrite);
    if ai_call.is_some() {
        return Err(problemdetails::new(StatusCode::FORBIDDEN)
            .with_type(crate::handlers::SECURITY_DESTINATION_PROTECTED_PROBLEM_TYPE)
            .with_title("Security notification settings")
            .with_detail(
                "The assistant cannot change which security notifications are sent or who \
                 receives them. An administrator can, in the notification settings.",
            ));
    }
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // Run to completion in its own task: a client that disconnects after the
    // audit record is written must not roll back the change it announces.
    tokio::spawn(apply_update(
        state.clone(),
        request,
        auth.user.clone(),
        context,
    ))
    .await
    .map_err(|join_error| {
        error!(error = %join_error, "security notification settings update task failed");
        problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
            .with_title("Security notification settings update failed")
            .with_detail("The update did not finish; reload the settings to see their state")
    })??;
    Ok(Json(load_response(&state).await?))
}

pub fn configure_routes() -> Router<Arc<SecurityNotificationState>> {
    Router::new().route(
        "/security-notifications",
        get(get_security_notifications).put(update_security_notifications),
    )
}

#[cfg(test)]
mod tests;
