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
use temps_core::error_builder;
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, RequestMetadata};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

use super::changes::{log_operational, SecurityNotificationChangeService};
use super::destinations::SecurityDestinationId;
use super::error::SecurityNotificationSettingsError;
use super::networks::MAX_REMEMBERED_NETWORKS_PER_ACCOUNT;
use super::queue::{SecurityEventStats, SECURITY_EVENT_QUEUE_CAPACITY};
use super::settings::{
    SecurityDestinationChange, SecurityNotificationChange, SecurityNotificationSetting,
    SecurityNotificationSettingsService,
};
use crate::services::{NotificationService, SecurityDestination};

pub struct SecurityNotificationState {
    settings: Arc<SecurityNotificationSettingsService>,
    notifications: Arc<NotificationService>,
    stats: Arc<SecurityEventStats>,
    changes: Arc<SecurityNotificationChangeService>,
}

impl SecurityNotificationState {
    pub fn new(
        settings: Arc<SecurityNotificationSettingsService>,
        notifications: Arc<NotificationService>,
        stats: Arc<SecurityEventStats>,
        audit_service: Arc<AuditService>,
    ) -> Self {
        Self {
            changes: Arc::new(SecurityNotificationChangeService::new(
                settings.clone(),
                notifications.clone(),
                audit_service,
            )),
            settings,
            notifications,
            stats,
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

impl From<UpdateSecurityNotificationEvent> for SecurityNotificationChange {
    fn from(event: UpdateSecurityNotificationEvent) -> Self {
        Self {
            key: event.key,
            enabled: event.enabled,
        }
    }
}

impl From<UpdateSecurityNotificationDestination> for SecurityDestinationChange {
    fn from(destination: UpdateSecurityNotificationDestination) -> Self {
        Self {
            key: destination.key,
            approved: destination.approved,
        }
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
            // The error's own text ends with the database's, which stays in
            // the server log.
            SecurityNotificationSettingsError::Database { operation, .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Security notification settings unavailable")
                    .with_detail(format!(
                        "Failed to {operation} security notification settings. \
                         The server log has the database error."
                    ))
            }
            SecurityNotificationSettingsError::NotRecorded { change, .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Security notification settings not changed")
                    .with_detail(format!(
                        "Nothing was changed ({change}): the audit record of the change could \
                         not be written. The server log has the error."
                    ))
            }
        }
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
        return Err(error_builder::forbidden()
            .type_(crate::handlers::SECURITY_DESTINATION_PROTECTED_PROBLEM_TYPE)
            .title("Security notification settings")
            .detail(
                "The assistant cannot change which security notifications are sent or who \
                 receives them. An administrator can, in the notification settings.",
            )
            .build());
    }
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // Run to completion in its own task: a client that disconnects after the
    // audit record is written must not roll back the change it announces.
    let changes = state.changes.clone();
    let actor = auth.user.clone();
    tokio::spawn(async move {
        let events = request.events.into_iter().map(Into::into).collect();
        let destinations = request.destinations.into_iter().map(Into::into).collect();
        changes.apply(events, destinations, actor, context).await
    })
    .await
    .map_err(|join_error| {
        error!(error = %join_error, "security notification settings update task failed");
        error_builder::internal_server_error()
            .title("Security notification settings update failed")
            .detail("The update did not finish; reload the settings to see their state")
            .build()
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
