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
use temps_core::problemdetails::{self, Problem};
use temps_core::security_events::{
    SecurityEventSeverity, NOTIFICATION_SETTINGS_OPERATION, SECURITY_EVENT_RULES,
};
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use tracing::{error, info};
use utoipa::{OpenApi, ToSchema};

use super::error::SecurityNotificationSettingsError;
use super::networks::MAX_REMEMBERED_NETWORKS_PER_ACCOUNT;
use super::queue::{SecurityEventStats, SECURITY_EVENT_QUEUE_CAPACITY};
use super::settings::{
    SecurityNotificationChange, SecurityNotificationSetting, SecurityNotificationSettingsService,
    SecurityNotificationUpdate,
};
use crate::handlers::delivery_coverage_response;
use crate::routing::NotificationRoutingService;
use crate::services::NotificationService;
use crate::types::NotificationSeverity;

pub struct SecurityNotificationState {
    settings: Arc<SecurityNotificationSettingsService>,
    routing: Arc<NotificationRoutingService>,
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
        routing: Arc<NotificationRoutingService>,
        notifications: Arc<NotificationService>,
        stats: Arc<SecurityEventStats>,
        audit_service: Arc<AuditService>,
    ) -> Self {
        Self {
            settings,
            routing,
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
        SecurityNotificationDeliveryResponse,
        UpdateSecurityNotificationsRequest,
        UpdateSecurityNotificationEvent,
    )),
    tags(
        (name = "Security Notifications", description = "Which security events notify the instance's administrators")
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
    /// Severity it is sent at: notification routes select providers by it.
    pub severity: String,
    pub enabled: bool,
    /// `false` for the notifications that report changes to these settings
    /// and to the notification providers and routes.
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

/// Whether security notifications of one severity would reach anyone.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SecurityNotificationDeliveryResponse {
    pub severity: String,
    /// Whether at least one destination would receive them.
    pub configured: bool,
    /// Enabled providers the matching routes deliver to.
    pub provider_count: usize,
    /// Whether Temps Cloud also delivers notifications from this instance.
    pub cloud_delivery: bool,
    /// Why nothing would be delivered, when `configured` is false.
    pub reason: Option<String>,
    /// Console path that fixes the gap, when `configured` is false.
    pub setup_path: Option<String>,
}

/// The security notifications, whether they can be delivered, and what the
/// notifier has had to give up on since the server started.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SecurityNotificationsResponse {
    /// Whether every severity in use reaches at least one destination.
    pub configured: bool,
    /// What is missing, when `configured` is false.
    pub reason: Option<String>,
    /// Console path that fixes it, when `configured` is false.
    pub setup_path: Option<String>,
    pub events: Vec<SecurityNotificationEventResponse>,
    /// Delivery per severity the events use.
    pub delivery: Vec<SecurityNotificationDeliveryResponse>,
    /// Events not notified since the server started because the queue between
    /// the audit log and the notifier was full or the notifier had stopped.
    pub dropped_events: u64,
    /// Notifications sent since the server started that no destination
    /// accepted.
    pub undelivered_events: u64,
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

/// The notifications to change. Ones not listed keep their setting.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSecurityNotificationsRequest {
    pub events: Vec<UpdateSecurityNotificationEvent>,
}

#[derive(Debug, Clone, Serialize)]
struct SecurityNotificationSettingsUpdatedAudit {
    context: AuditContext,
    turned_on: Vec<&'static str>,
    turned_off: Vec<&'static str>,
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
            SecurityNotificationSettingsError::NoEvents => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_type("https://temps.sh/probs/no-security-notification-changes")
                    .with_title("No security notification to change")
                    .with_detail(detail)
            }
            SecurityNotificationSettingsError::Database { .. } => {
                error!(error = %detail, "security notification settings database error");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Security notification settings unavailable")
                    .with_detail("The security notification settings could not be read or stored")
            }
            SecurityNotificationSettingsError::NotRecorded { .. } => {
                error!(error = %detail, "security notification settings change not recorded");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Security notification settings not changed")
                    .with_detail(
                        "The audit record for this change could not be written, so nothing was changed",
                    )
            }
            SecurityNotificationSettingsError::Delivery { .. } => {
                error!(error = %detail, "security notification delivery check failed");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Security notification delivery unavailable")
                    .with_detail("Could not check where security notifications are delivered")
            }
        }
    }
}

fn route_severity(severity: SecurityEventSeverity) -> NotificationSeverity {
    match severity {
        SecurityEventSeverity::Warning => NotificationSeverity::Warning,
        SecurityEventSeverity::Critical => NotificationSeverity::Critical,
    }
}

/// The severities the declared events use, lowest first, each once.
fn severities_in_use() -> Vec<SecurityEventSeverity> {
    let mut severities: Vec<_> = SECURITY_EVENT_RULES
        .iter()
        .map(|rule| rule.severity)
        .collect();
    severities.sort();
    severities.dedup();
    severities
}

async fn load_response(
    state: &SecurityNotificationState,
) -> Result<SecurityNotificationsResponse, SecurityNotificationSettingsError> {
    let events = state.settings.list().await?;
    let cloud_delivery = state.notifications.cloud_notifications_enabled();
    let mut delivery = Vec::new();
    for severity in severities_in_use() {
        let coverage = state
            .routing
            .coverage(route_severity(severity))
            .await
            .map_err(|source| SecurityNotificationSettingsError::Delivery {
                severity: severity.as_str(),
                source,
            })?;
        let coverage = delivery_coverage_response(coverage, cloud_delivery);
        delivery.push(SecurityNotificationDeliveryResponse {
            severity: coverage.severity,
            configured: coverage.configured,
            provider_count: coverage.provider_ids.len(),
            cloud_delivery: coverage.cloud_delivery,
            reason: coverage.reason,
            setup_path: coverage.setup_path,
        });
    }
    let gap = delivery.iter().find(|entry| !entry.configured);
    Ok(SecurityNotificationsResponse {
        configured: gap.is_none(),
        reason: gap.and_then(|entry| entry.reason.clone()),
        setup_path: gap.and_then(|entry| entry.setup_path.clone()),
        events: events.into_iter().map(Into::into).collect(),
        delivery,
        dropped_events: state.stats.dropped(),
        undelivered_events: state.stats.undelivered(),
        failed_events: state.stats.failed(),
        queue_capacity: SECURITY_EVENT_QUEUE_CAPACITY as u64,
        remembered_networks_per_account: MAX_REMEMBERED_NETWORKS_PER_ACCOUNT,
    })
}

/// List the security notifications and whether they can be delivered
#[utoipa::path(
    get,
    path = "/security-notifications",
    responses(
        (status = 200, description = "Security notifications, their settings and delivery", body = SecurityNotificationsResponse),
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
    changes: Vec<SecurityNotificationChange>,
    context: AuditContext,
) -> Result<SecurityNotificationUpdate, SecurityNotificationSettingsError> {
    let actor = Some(context.user_id).filter(|id| *id != 0);
    let user_id = context.user_id;
    // A request that will be refused costs nothing, not even the lookup.
    SecurityNotificationSettingsService::validate(&changes)?;
    let audit_service = state.audit_service.clone();
    let origin = audit_service
        .resolve_origin(NOTIFICATION_SETTINGS_OPERATION, context.ip_address.clone())
        .await;
    let writer = audit_service.clone();
    let (update, stored) = state
        .settings
        .update(&changes, actor, move |update, txn| {
            Box::pin(async move {
                let audit = SecurityNotificationSettingsUpdatedAudit {
                    context,
                    turned_on: update.turned_on,
                    turned_off: update.turned_off,
                };
                writer.insert_audit_log(origin, &audit, txn).await
            })
        })
        .await?;
    if let Some(stored) = stored {
        audit_service.publish(stored);
        info!(
            user_id,
            turned_on = ?update.turned_on,
            turned_off = ?update.turned_off,
            "security notification settings changed"
        );
    }
    Ok(update)
}

/// Turn security notifications on or off
///
/// The change is itself a security event: the other administrators are
/// notified of it, and that notification cannot be turned off.
#[utoipa::path(
    put,
    path = "/security-notifications",
    request_body = UpdateSecurityNotificationsRequest,
    responses(
        (status = 200, description = "The settings after the change", body = SecurityNotificationsResponse),
        (status = 400, description = "Unknown or repeated notification, one that cannot be turned off, or nothing to change", body = temps_core::problemdetails::ProblemDetails),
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
    Json(request): Json<UpdateSecurityNotificationsRequest>,
) -> Result<Json<SecurityNotificationsResponse>, Problem> {
    permission_guard!(auth, SettingsWrite);
    let changes = request
        .events
        .into_iter()
        .map(|event| SecurityNotificationChange {
            key: event.key,
            enabled: event.enabled,
        })
        .collect();
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    };
    // Run to completion in its own task: a client that disconnects after the
    // audit record is written must not roll back the change it announces.
    tokio::spawn(apply_update(state.clone(), changes, context))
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
