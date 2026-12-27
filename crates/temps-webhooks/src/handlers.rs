// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for webhook management.

use crate::events::WebhookEventType;
use crate::service::{CreateWebhookRequest, UpdateWebhookRequest, WebhookError, WebhookService};
use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_authz::{
    permission_check, permission_guard, project_access_guard, AuthContext, Permission, RequireAuth,
};
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::Problem;
use temps_core::secret_string::SecretString;
use temps_core::{AuditContext, AuditLogger, AuditOperation, RequestMetadata};
use tracing::{error, info};
use utoipa::{OpenApi, ToSchema};

/// Shared state for webhook handlers
pub struct WebhookState {
    pub webhook_service: Arc<WebhookService>,
    pub audit_service: Arc<dyn AuditLogger>,
    /// Optional checker for team-based project access (human sessions only).
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

impl WebhookState {
    pub fn new(webhook_service: Arc<WebhookService>, audit_service: Arc<dyn AuditLogger>) -> Self {
        Self {
            webhook_service,
            audit_service,
            project_access_checker: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct WebhookAudit {
    context: AuditContext,
    webhook_id: i32,
    action: String,
}

impl AuditOperation for WebhookAudit {
    fn operation_type(&self) -> String {
        self.action.clone()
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

#[derive(OpenApi)]
#[openapi(
    paths(
        list_webhooks,
        get_webhook,
        create_webhook,
        update_webhook,
        delete_webhook,
        list_deliveries,
        get_delivery,
        retry_delivery,
        list_event_types,
    ),
    components(
        schemas(
            WebhookResponse,
            CreateWebhookRequestBody,
            UpdateWebhookRequestBody,
            WebhookDeliveryResponse,
            EventTypeResponse,
        )
    ),
    info(
        title = "Webhooks API",
        description = "API endpoints for managing webhooks and webhook deliveries",
        version = "1.0.0"
    ),
    tags(
        (name = "Webhooks", description = "Webhook management endpoints"),
        (name = "Webhook Deliveries", description = "Webhook delivery history and retry endpoints")
    )
)]
pub struct WebhooksApiDoc;

// ============================================================================
// Request/Response Types
// ============================================================================

#[derive(Debug, Serialize, ToSchema)]
pub struct WebhookResponse {
    pub id: i32,
    pub project_id: i32,
    pub url: String,
    pub events: Vec<String>,
    pub enabled: bool,
    pub has_secret: bool,
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

impl From<temps_entities::webhooks::Model> for WebhookResponse {
    fn from(webhook: temps_entities::webhooks::Model) -> Self {
        // Subscriptions stored before event names were aligned use the legacy
        // snake_case spelling; always report the canonical dotted name.
        let events: Vec<String> = serde_json::from_str::<Vec<String>>(&webhook.events)
            .unwrap_or_default()
            .into_iter()
            .map(|name| {
                WebhookEventType::from_str(&name)
                    .map(|event_type| event_type.as_str().to_string())
                    .unwrap_or(name)
            })
            .collect();
        Self {
            id: webhook.id,
            project_id: webhook.project_id,
            url: webhook.url,
            events,
            enabled: webhook.enabled,
            has_secret: webhook.secret.is_some(),
            created_at: webhook.created_at,
            updated_at: webhook.updated_at,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateWebhookRequestBody {
    /// Target URL for webhook delivery: http(s), at most 2048 characters, and
    /// not a loopback, private, link-local or cloud-metadata address.
    #[schema(example = "https://example.com/webhook", max_length = 2048)]
    pub url: String,
    /// Secret for HMAC signature verification (optional). Must not be empty;
    /// omit it for an unsigned webhook. Typed as a secret so the AI
    /// assistant supplies it through a secret slot.
    pub secret: Option<SecretString>,
    /// Event types to subscribe to. Duplicates are stored once.
    #[schema(example = json!(["deployment.created", "deployment.succeeded"]))]
    pub events: Vec<String>,
    /// Whether the webhook is enabled
    #[schema(default = true)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateWebhookRequestBody {
    /// Target URL for webhook delivery (same rules as on create)
    #[schema(max_length = 2048)]
    pub url: Option<String>,
    /// Secret for HMAC signature verification. Omit to keep the current one,
    /// send `null` to remove it (deliveries are then unsigned), or a
    /// non-empty string to replace it.
    #[serde(default, deserialize_with = "temps_core::nullable::deserialize")]
    #[schema(nullable)]
    pub secret: Option<Option<SecretString>>,
    /// Event types to subscribe to. Duplicates are stored once.
    pub events: Option<Vec<String>>,
    /// Whether the webhook is enabled
    pub enabled: Option<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct WebhookDeliveryResponse {
    /// Id of this history row, i.e. of this single attempt.
    pub id: i32,
    /// Stable identity of the delivery, identical for every attempt of it and
    /// sent as the `X-Webhook-Delivery` header. Dedupe on this value.
    pub delivery_id: i32,
    pub webhook_id: i32,
    pub event_type: String,
    pub event_id: String,
    /// JSON payload that was sent to the webhook endpoint
    #[schema(example = json!({"event_type": "deployment.succeeded", "data": {"deployment_id": 123}}))]
    pub payload: String,
    pub success: bool,
    pub status_code: Option<i32>,
    // SECURITY: response_body field removed to prevent data exfiltration via SSRF
    // This prevents attackers from reading responses from internal services
    pub error_message: Option<String>,
    /// 1-based attempt number within the delivery (sent as `X-Webhook-Attempt`).
    pub attempt_number: i32,
    #[schema(example = "2025-10-12T12:15:47.609192Z")]
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub delivered_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<temps_entities::webhook_deliveries::Model> for WebhookDeliveryResponse {
    fn from(delivery: temps_entities::webhook_deliveries::Model) -> Self {
        let delivery_id = delivery.stable_delivery_id();
        Self {
            id: delivery.id,
            delivery_id,
            webhook_id: delivery.webhook_id,
            event_type: delivery.event_type,
            event_id: delivery.event_id,
            payload: delivery.payload,
            success: delivery.success,
            status_code: delivery.status_code,
            // SECURITY: response_body not included in API response
            error_message: delivery.error_message,
            attempt_number: delivery.attempt_number,
            created_at: delivery.created_at,
            delivered_at: delivery.delivered_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct EventTypeResponse {
    pub event_type: String,
    pub description: String,
    pub category: String,
}

#[derive(Debug, Deserialize)]
pub struct ListDeliveriesQuery {
    pub limit: Option<u64>,
}

// ============================================================================
// Handlers
// ============================================================================

/// `type` of the 400 for a webhook URL that is malformed or not allowed.
pub const INVALID_WEBHOOK_URL_PROBLEM_TYPE: &str = "https://temps.sh/probs/invalid-webhook-url";
/// `type` of the 400 for any other invalid webhook field.
pub const WEBHOOK_VALIDATION_PROBLEM_TYPE: &str = "https://temps.sh/probs/invalid-webhook";
/// `type` of the 404 for a webhook that is not one of the project's.
pub const WEBHOOK_NOT_FOUND_PROBLEM_TYPE: &str = "https://temps.sh/probs/webhook-not-found";

/// The 404 for a webhook id that is not a webhook of `project_id`.
fn webhook_not_found(project_id: i32, webhook_id: i32) -> Problem {
    ErrorBuilder::new(StatusCode::NOT_FOUND)
        .type_(WEBHOOK_NOT_FOUND_PROBLEM_TYPE)
        .title("Webhook Not Found")
        .detail(format!(
            "Webhook {webhook_id} not found in project {project_id}"
        ))
        .value("project_id", project_id)
        .value("webhook_id", webhook_id)
        .build()
}

/// The Problem for a webhook service error. `title` names the operation, for
/// the errors that are the server's fault.
fn webhook_error_problem(error: WebhookError, title: &str) -> Problem {
    match error {
        WebhookError::ProjectNotFound { project_id } => {
            temps_core::api_problems::project_not_found(project_id)
        }
        WebhookError::InvalidUrl { .. } => ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .type_(INVALID_WEBHOOK_URL_PROBLEM_TYPE)
            .title("Invalid Webhook URL")
            .detail(error.to_string())
            .value("field", "url")
            .build(),
        WebhookError::Validation { field, .. } => ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .type_(WEBHOOK_VALIDATION_PROBLEM_TYPE)
            .title("Invalid Webhook")
            .detail(error.to_string())
            .value("field", field)
            .build(),
        WebhookError::ChangedConcurrently { .. } => ErrorBuilder::new(StatusCode::CONFLICT)
            .title("Webhook Changed")
            .detail(error.to_string())
            .build(),
        WebhookError::Database(_)
        | WebhookError::NotFound(_)
        | WebhookError::DeliveryNotInScope { .. }
        | WebhookError::RetryInProgress { .. }
        | WebhookError::HttpError(_)
        | WebhookError::Serialization(_)
        | WebhookError::InvalidConfiguration(_) => {
            error!("{title}: {error}");
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title(title)
                .detail(error.to_string())
                .build()
        }
    }
}

/// List all webhooks for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/webhooks",
    responses(
        (status = 200, description = "List of webhooks", body = Vec<WebhookResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        temps_core::PaginationParams,
    ),
    tag = "Webhooks",
    security(("bearer_auth" = []))
)]
async fn list_webhooks(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<WebhookState>>,
    Path(project_id): Path<i32>,
    Query(pagination): Query<temps_core::PaginationParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, WebhooksRead);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let (page, page_size) = pagination.normalize();

    match state
        .webhook_service
        .list_webhooks_paginated(project_id, page, page_size)
        .await
    {
        Ok(webhooks) => {
            let responses: Vec<WebhookResponse> = webhooks.into_iter().map(Into::into).collect();
            Ok(Json(responses))
        }
        Err(e) => Err(webhook_error_problem(e, "Failed to list webhooks")),
    }
}

/// Get a specific webhook
#[utoipa::path(
    get,
    path = "/projects/{project_id}/webhooks/{webhook_id}",
    responses(
        (status = 200, description = "Webhook details", body = WebhookResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Webhook not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("webhook_id" = i32, Path, description = "Webhook ID")
    ),
    tag = "Webhooks",
    security(("bearer_auth" = []))
)]
async fn get_webhook(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<WebhookState>>,
    Path((project_id, webhook_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, WebhooksRead);
    project_access_guard!(auth, project_id, state.project_access_checker);

    match state.webhook_service.get_webhook(webhook_id).await {
        Ok(Some(webhook)) => {
            if webhook.project_id != project_id {
                return Err(webhook_not_found(project_id, webhook_id));
            }
            Ok(Json(WebhookResponse::from(webhook)))
        }
        Ok(None) => Err(webhook_not_found(project_id, webhook_id)),
        Err(e) => {
            error!("Failed to get webhook: {}", e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get webhook")
                .detail(e.to_string())
                .build())
        }
    }
}

/// A webhook's requested events, refusing any name Temps doesn't know. Dropping
/// one would leave a webhook that quietly never fires for it, or, with every name
/// dropped, never fires at all.
fn parse_event_types(names: &[String]) -> Result<Vec<WebhookEventType>, Problem> {
    let invalid = |detail: String| {
        ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Invalid event types")
            .detail(detail)
            .build()
    };
    let unknown: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| WebhookEventType::from_str(name).is_none())
        .collect();
    if !unknown.is_empty() {
        return Err(invalid(format!(
            "Unknown event types: {}",
            unknown.join(", ")
        )));
    }
    if names.is_empty() {
        return Err(invalid(
            "At least one valid event type is required".to_string(),
        ));
    }
    // Each event once, in the order first given: a subscription is a set,
    // and storing the same name thousands of times only bloats the row.
    let mut events: Vec<WebhookEventType> = Vec::new();
    for event in names
        .iter()
        .filter_map(|name| WebhookEventType::from_str(name))
    {
        if !events.contains(&event) {
            events.push(event);
        }
    }
    Ok(events)
}

/// The read permission an event's payload is gated on elsewhere in the API, if
/// any. A webhook delivers that payload to a URL of the caller's choosing and
/// keeps it in its delivery log, so subscribing to the event, repointing a
/// subscribed webhook, or reading or retrying one of its deliveries needs the
/// same permission as reading the data directly. Without it, `WebhooksCreate`
/// alone -- a much broader, commonly-granted permission -- would be a way
/// around the gate.
///
/// - Backup payloads carry the same metadata (S3 locations, sizes, raw engine
///   failure text) as the `BackupsRead`-gated backup API.
/// - `email.received` carries the sender, recipients, subject and attachment
///   names of received mail, which the inbound mail API gates on `EmailsRead`.
fn event_read_permission(event: &WebhookEventType) -> Option<Permission> {
    match event {
        WebhookEventType::BackupStarted
        | WebhookEventType::BackupCompleted
        | WebhookEventType::BackupFailed => Some(Permission::BackupsRead),
        WebhookEventType::EmailReceived => Some(Permission::EmailsRead),
        WebhookEventType::DeploymentCreated
        | WebhookEventType::DeploymentSucceeded
        | WebhookEventType::DeploymentFailed
        | WebhookEventType::DeploymentCancelled
        | WebhookEventType::DeploymentReady
        | WebhookEventType::ProjectCreated
        | WebhookEventType::ProjectDeleted
        | WebhookEventType::DomainCreated
        | WebhookEventType::DomainProvisioned
        | WebhookEventType::EmailDelivered
        | WebhookEventType::EmailBounced
        | WebhookEventType::EmailComplained => None,
    }
}

/// Refuses with a 403 naming the first missing permission when `auth` lacks
/// the read permission of any of `events` ([`event_read_permission`]).
fn require_event_read_permissions(
    auth: &AuthContext,
    events: &[WebhookEventType],
) -> Result<(), Problem> {
    for permission in events.iter().filter_map(event_read_permission) {
        permission_check!(auth, permission);
    }
    Ok(())
}

/// Whether `auth` may see a stored delivery of `event_type`. A name Temps no
/// longer knows gates on nothing, like the events that need no permission.
fn may_read_delivery(auth: &AuthContext, event_type: &str) -> bool {
    WebhookEventType::from_str(event_type)
        .and_then(|event| event_read_permission(&event))
        .is_none_or(|permission| auth.has_permission(&permission))
}

/// Refuses with a 403 when `auth` may not see a delivery of `event_type`.
fn require_delivery_read_permission(auth: &AuthContext, event_type: &str) -> Result<(), Problem> {
    match WebhookEventType::from_str(event_type) {
        Some(event) => require_event_read_permissions(auth, &[event]),
        None => Ok(()),
    }
}

/// Create a new webhook
#[utoipa::path(
    post,
    path = "/projects/{project_id}/webhooks",
    request_body = CreateWebhookRequestBody,
    responses(
        (status = 201, description = "Webhook created", body = WebhookResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID")
    ),
    tag = "Webhooks",
    security(("bearer_auth" = []))
)]
async fn create_webhook(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<WebhookState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(body): Json<CreateWebhookRequestBody>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, WebhooksCreate);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // Parse event types
    let events = parse_event_types(&body.events)?;
    require_event_read_permissions(&auth, &events)?;

    let request = CreateWebhookRequest {
        project_id,
        url: body.url,
        secret: body.secret.map(SecretString::into_exposed),
        events,
        enabled: body.enabled.unwrap_or(true),
    };

    match state.webhook_service.create_webhook(request).await {
        Ok(webhook) => {
            info!("Created webhook {} for project {}", webhook.id, project_id);

            let audit = WebhookAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                webhook_id: webhook.id,
                action: "WEBHOOK_CREATED".to_string(),
            };
            if let Err(e) = state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok((StatusCode::CREATED, Json(WebhookResponse::from(webhook))))
        }
        Err(e) => Err(webhook_error_problem(e, "Failed to create webhook")),
    }
}

/// Update a webhook
#[utoipa::path(
    put,
    path = "/projects/{project_id}/webhooks/{webhook_id}",
    request_body = UpdateWebhookRequestBody,
    responses(
        (status = 200, description = "Webhook updated", body = WebhookResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Webhook not found"),
        (status = 409, description = "The webhook's subscription changed while this update was checked; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("webhook_id" = i32, Path, description = "Webhook ID")
    ),
    tag = "Webhooks",
    security(("bearer_auth" = []))
)]
async fn update_webhook(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<WebhookState>>,
    Path((project_id, webhook_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(body): Json<UpdateWebhookRequestBody>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, WebhooksWrite);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // The webhook must belong to the project, and a failed lookup refuses
    // the update: without the stored events the permission check below
    // could not see what the webhook already sends.
    let existing = state
        .webhook_service
        .get_webhook(webhook_id)
        .await
        .map_err(|e| webhook_error_problem(e, "Failed to load webhook"))?
        .filter(|existing| existing.project_id == project_id)
        .ok_or_else(|| webhook_not_found(project_id, webhook_id))?;
    let names: Vec<String> = serde_json::from_str(&existing.events).unwrap_or_default();
    let existing_events: Vec<WebhookEventType> = names
        .iter()
        .filter_map(|s| WebhookEventType::from_str(s))
        .collect();

    // Parse event types if provided
    let events = body.events.as_deref().map(parse_event_types).transpose()?;
    // Gated on the webhook's events before *and* after this update, not just
    // whether this call happens to touch `events`: a caller who omits
    // `events` (e.g. only changing `url`) would otherwise be able to
    // repoint an already backup- or mail-subscribed webhook at a URL of their
    // choosing without ever holding `BackupsRead` or `EmailsRead`.
    require_event_read_permissions(&auth, &existing_events)?;
    if let Some(events) = events.as_deref() {
        require_event_read_permissions(&auth, events)?;
    }

    let request = UpdateWebhookRequest {
        url: body.url,
        secret: body
            .secret
            .map(|secret| secret.map(SecretString::into_exposed)),
        events,
        enabled: body.enabled,
        // The service refuses the update if the subscription changed after
        // the check above.
        authorized_events: Some(existing.events),
    };

    match state
        .webhook_service
        .update_webhook(webhook_id, request)
        .await
    {
        Ok(Some(webhook)) => {
            info!("Updated webhook {}", webhook_id);

            let audit = WebhookAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                webhook_id,
                action: "WEBHOOK_UPDATED".to_string(),
            };
            if let Err(e) = state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok(Json(WebhookResponse::from(webhook)))
        }
        Ok(None) => Err(webhook_not_found(project_id, webhook_id)),
        Err(e) => Err(webhook_error_problem(e, "Failed to update webhook")),
    }
}

/// Delete a webhook
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/webhooks/{webhook_id}",
    responses(
        (status = 204, description = "Webhook deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Webhook not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("webhook_id" = i32, Path, description = "Webhook ID")
    ),
    tag = "Webhooks",
    security(("bearer_auth" = []))
)]
async fn delete_webhook(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<WebhookState>>,
    Path((project_id, webhook_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, WebhooksDelete);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // Verify webhook belongs to project
    if let Ok(Some(existing)) = state.webhook_service.get_webhook(webhook_id).await {
        if existing.project_id != project_id {
            return Err(webhook_not_found(project_id, webhook_id));
        }
    }

    match state.webhook_service.delete_webhook(webhook_id).await {
        Ok(true) => {
            info!("Deleted webhook {}", webhook_id);

            let audit = WebhookAudit {
                context: AuditContext {
                    user_id: auth.user_id(),
                    ip_address: Some(metadata.ip_address.clone()),
                    user_agent: metadata.user_agent.clone(),
                },
                webhook_id,
                action: "WEBHOOK_DELETED".to_string(),
            };
            if let Err(e) = state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(webhook_not_found(project_id, webhook_id)),
        Err(e) => {
            error!("Failed to delete webhook: {}", e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to delete webhook")
                .detail(e.to_string())
                .build())
        }
    }
}

/// List webhook deliveries
#[utoipa::path(
    get,
    path = "/projects/{project_id}/webhooks/{webhook_id}/deliveries",
    responses(
        (status = 200, description = "List of deliveries", body = Vec<WebhookDeliveryResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("webhook_id" = i32, Path, description = "Webhook ID"),
        ("limit" = Option<u64>, Query, description = "Number of deliveries to return (default: 50)")
    ),
    tag = "Webhook Deliveries",
    security(("bearer_auth" = []))
)]
async fn list_deliveries(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<WebhookState>>,
    Path((project_id, webhook_id)): Path<(i32, i32)>,
    Query(query): Query<ListDeliveriesQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, WebhooksRead);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // Verify webhook belongs to project
    if let Ok(Some(existing)) = state.webhook_service.get_webhook(webhook_id).await {
        if existing.project_id != project_id {
            return Err(webhook_not_found(project_id, webhook_id));
        }
    }

    let limit = query.limit.unwrap_or(50).min(100);

    match state
        .webhook_service
        .get_deliveries(webhook_id, limit)
        .await
    {
        Ok(deliveries) => {
            // Deliveries of an event the caller may not read are left out,
            // not refused: the rest of the log stays useful to them.
            let responses: Vec<WebhookDeliveryResponse> = deliveries
                .into_iter()
                .filter(|delivery| may_read_delivery(&auth, &delivery.event_type))
                .map(Into::into)
                .collect();
            Ok(Json(responses))
        }
        Err(e) => {
            error!("Failed to list deliveries: {}", e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to list deliveries")
                .detail(e.to_string())
                .build())
        }
    }
}

/// Get a specific webhook delivery by ID
#[utoipa::path(
    get,
    path = "/projects/{project_id}/webhooks/{webhook_id}/deliveries/{delivery_id}",
    responses(
        (status = 200, description = "Delivery details including full payload", body = WebhookDeliveryResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Delivery not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("webhook_id" = i32, Path, description = "Webhook ID"),
        ("delivery_id" = i32, Path, description = "Delivery ID")
    ),
    tag = "Webhook Deliveries",
    security(("bearer_auth" = []))
)]
async fn get_delivery(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<WebhookState>>,
    Path((project_id, webhook_id, delivery_id)): Path<(i32, i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, WebhooksRead);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // Verify webhook belongs to project
    if let Ok(Some(existing)) = state.webhook_service.get_webhook(webhook_id).await {
        if existing.project_id != project_id {
            return Err(webhook_not_found(project_id, webhook_id));
        }
    }

    // Get the delivery
    match state.webhook_service.get_delivery(delivery_id).await {
        Ok(Some(delivery)) => {
            // Verify delivery belongs to the webhook
            if delivery.webhook_id != webhook_id {
                return Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
                    .title("Delivery not found")
                    .detail("Delivery does not belong to this webhook")
                    .build());
            }
            require_delivery_read_permission(&auth, &delivery.event_type)?;
            Ok(Json(WebhookDeliveryResponse::from(delivery)))
        }
        Ok(None) => Err(ErrorBuilder::new(StatusCode::NOT_FOUND)
            .title("Delivery not found")
            .build()),
        Err(e) => {
            error!("Failed to get delivery: {}", e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get delivery")
                .detail(e.to_string())
                .build())
        }
    }
}

/// Retry a delivery
///
/// Re-sends the stored payload and records the retry as the next attempt of the
/// same delivery: `delivery_id` (and the `X-Webhook-Delivery` header) stay the
/// same, `attempt_number` (and `X-Webhook-Attempt`) increases. `delivery_id` in
/// the path may be the row id of any attempt of that delivery.
#[utoipa::path(
    post,
    path = "/projects/{project_id}/webhooks/{webhook_id}/deliveries/{delivery_id}/retry",
    responses(
        (status = 200, description = "Delivery retried", body = WebhookDeliveryResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Delivery not found"),
        (status = 409, description = "A concurrent retry already holds this attempt; nothing was sent"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("webhook_id" = i32, Path, description = "Webhook ID"),
        ("delivery_id" = i32, Path, description = "Delivery ID")
    ),
    tag = "Webhook Deliveries",
    security(("bearer_auth" = []))
)]
async fn retry_delivery(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<WebhookState>>,
    Path((project_id, webhook_id, delivery_id)): Path<(i32, i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, WebhooksWrite);
    project_access_guard!(auth, project_id, state.project_access_checker);

    // A retry re-sends the stored payload to the webhook's current URL, which
    // may have been repointed since the webhook stopped subscribing to the
    // event. Only a delivery in scope is checked, so a 403 never tells the
    // caller about another project's delivery; the service answers the rest
    // with its non-enumerating 404.
    // A failed lookup refuses the retry rather than skipping the check.
    let webhook = state
        .webhook_service
        .get_webhook(webhook_id)
        .await
        .map_err(|e| webhook_error_problem(e, "Failed to retry delivery"))?;
    let delivery = state
        .webhook_service
        .get_delivery(delivery_id)
        .await
        .map_err(|e| webhook_error_problem(e, "Failed to retry delivery"))?;
    // The permission is checked on the delivery read here, so the retry goes
    // ahead only for a delivery this read found in scope. Anything else gets
    // the service's own non-enumerating 404 and never reaches the service,
    // which would otherwise re-read the id and could find a protected
    // delivery created since, without this check.
    match (webhook, delivery) {
        (Some(webhook), Some(delivery))
            if webhook.project_id == project_id && delivery.webhook_id == webhook_id =>
        {
            require_delivery_read_permission(&auth, &delivery.event_type)?;
        }
        _ => {
            return Err(retry_delivery_problem(
                crate::service::WebhookError::DeliveryNotInScope {
                    project_id,
                    webhook_id,
                    delivery_id,
                },
            ))
        }
    }

    match state
        .webhook_service
        .retry_delivery(project_id, webhook_id, delivery_id)
        .await
    {
        Ok(result) => {
            info!(
                "Retried delivery {}, success: {}",
                delivery_id, result.success
            );

            // An attempt with a history row was made, whether or not a request
            // went out and its outcome could be saved.
            if result.attempt_id != 0 {
                let audit = WebhookAudit {
                    context: AuditContext {
                        user_id: auth.user_id(),
                        ip_address: Some(metadata.ip_address.clone()),
                        user_agent: metadata.user_agent.clone(),
                    },
                    webhook_id,
                    action: "WEBHOOK_DELIVERY_RETRIED".to_string(),
                };
                if let Err(e) = state.audit_service.create_audit_log(&audit).await {
                    error!("Failed to create audit log: {}", e);
                }
            }

            // The response is the history row of the new attempt: same
            // `delivery_id` as the delivery that was retried, next
            // `attempt_number`.
            match result.record {
                Some(record) => Ok(Json(WebhookDeliveryResponse::from(record))),
                None => {
                    let detail = unsaved_retry_detail(&result, webhook_id, delivery_id);
                    Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Failed to retry delivery")
                        .detail(detail)
                        .build())
                }
            }
        }
        Err(e @ crate::service::WebhookError::DeliveryNotInScope { .. }) => {
            Err(retry_delivery_problem(e))
        }
        Err(e) => {
            error!("Failed to retry delivery: {}", e);
            Err(retry_delivery_problem(e))
        }
    }
}

/// What happened to a retry whose result is not in the delivery history.
fn unsaved_retry_detail(
    result: &crate::service::WebhookDeliveryResult,
    webhook_id: i32,
    delivery_id: i32,
) -> String {
    let attempt = format!(
        "Attempt {} of delivery {delivery_id} for webhook {webhook_id}",
        result.attempt_number
    );
    let reason = result.error_message.as_deref().unwrap_or("unknown error");
    let saving = result.recording_error.as_deref().unwrap_or(reason);
    if result.attempt_id == 0 {
        format!("{attempt} could not be recorded and was not sent: {saving}")
    } else if result.sent {
        format!(
            "{attempt} was sent (success: {}) but its result could not be saved, so delivery history still shows it as pending: {saving}",
            result.success
        )
    } else {
        format!(
            "{attempt} was not sent ({reason}), and that could not be saved, so delivery history still shows it as pending: {saving}"
        )
    }
}

fn retry_delivery_problem(error: crate::service::WebhookError) -> Problem {
    match error {
        crate::service::WebhookError::DeliveryNotInScope { .. } => {
            ErrorBuilder::new(StatusCode::NOT_FOUND)
                .title("Delivery not found")
                .detail("Delivery does not exist in the requested project and webhook")
                .build()
        }
        e @ crate::service::WebhookError::RetryInProgress { .. } => {
            ErrorBuilder::new(StatusCode::CONFLICT)
                .title("Retry already in progress")
                .detail(e.to_string())
                .build()
        }
        other => ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
            .title("Failed to retry delivery")
            .detail(other.to_string())
            .build(),
    }
}

/// List available event types
#[utoipa::path(
    get,
    path = "/webhook-event-types",
    responses(
        (status = 200, description = "List of available event types", body = Vec<EventTypeResponse>),
    ),
    tag = "Webhooks",
)]
async fn list_event_types() -> impl IntoResponse {
    Json(event_catalog())
}

/// The events the console offers when creating or editing a webhook. An event
/// missing here can still be subscribed through the API, but nobody using the
/// console can find it.
fn event_catalog() -> Vec<EventTypeResponse> {
    vec![
        EventTypeResponse {
            event_type: "deployment.created".to_string(),
            description: "Triggered when a new deployment is initiated".to_string(),
            category: "Deployment".to_string(),
        },
        EventTypeResponse {
            event_type: "deployment.succeeded".to_string(),
            description: "Triggered when a deployment completes successfully".to_string(),
            category: "Deployment".to_string(),
        },
        EventTypeResponse {
            event_type: "deployment.failed".to_string(),
            description: "Triggered when a deployment fails".to_string(),
            category: "Deployment".to_string(),
        },
        EventTypeResponse {
            event_type: "deployment.cancelled".to_string(),
            description: "Triggered when a deployment is cancelled".to_string(),
            category: "Deployment".to_string(),
        },
        EventTypeResponse {
            event_type: "deployment.ready".to_string(),
            description: "Triggered when a deployment is ready to receive traffic".to_string(),
            category: "Deployment".to_string(),
        },
        EventTypeResponse {
            event_type: "project.created".to_string(),
            description: "Triggered when a new project is created".to_string(),
            category: "Project".to_string(),
        },
        EventTypeResponse {
            event_type: "project.deleted".to_string(),
            description: "Triggered when a project is deleted".to_string(),
            category: "Project".to_string(),
        },
        EventTypeResponse {
            event_type: "domain.created".to_string(),
            description: "Triggered when a new domain is added to a project".to_string(),
            category: "Domain".to_string(),
        },
        EventTypeResponse {
            event_type: "domain.provisioned".to_string(),
            description: "Triggered when SSL is provisioned for a domain".to_string(),
            category: "Domain".to_string(),
        },
        EventTypeResponse {
            event_type: "backup.started".to_string(),
            description: "Triggered when a backup starts (needs permission to read backups)"
                .to_string(),
            category: "Backup".to_string(),
        },
        EventTypeResponse {
            event_type: "backup.completed".to_string(),
            description: "Triggered when a backup finishes (needs permission to read backups)"
                .to_string(),
            category: "Backup".to_string(),
        },
        EventTypeResponse {
            event_type: "backup.failed".to_string(),
            description: "Triggered when a backup fails (needs permission to read backups)"
                .to_string(),
            category: "Backup".to_string(),
        },
        EventTypeResponse {
            event_type: "email.received".to_string(),
            description: "Triggered when mail arrives at one of the project's receiving addresses, with its sender, recipients, subject and attachment names (needs permission to read email)".to_string(),
            category: "Email".to_string(),
        },
    ]
}

/// Configure webhook routes
pub fn configure_routes() -> Router<Arc<WebhookState>> {
    Router::new()
        // Event types (no auth required for listing available types)
        .route("/webhook-event-types", get(list_event_types))
        // Webhook CRUD
        .route(
            "/projects/{project_id}/webhooks",
            get(list_webhooks).post(create_webhook),
        )
        .route(
            "/projects/{project_id}/webhooks/{webhook_id}",
            get(get_webhook).put(update_webhook).delete(delete_webhook),
        )
        // Deliveries
        .route(
            "/projects/{project_id}/webhooks/{webhook_id}/deliveries",
            get(list_deliveries),
        )
        .route(
            "/projects/{project_id}/webhooks/{webhook_id}/deliveries/{delivery_id}",
            get(get_delivery),
        )
        .route(
            "/projects/{project_id}/webhooks/{webhook_id}/deliveries/{delivery_id}/retry",
            post(retry_delivery),
        )
}

#[cfg(test)]
mod route_tests;

/// Tests for `event_read_permission` and the gate built on it, which
/// `create_webhook`, `update_webhook` and the delivery handlers call.
///
/// The handlers themselves are exercised through the router in
/// `handlers/route_tests.rs`.
#[cfg(test)]
mod backup_permission_tests {
    use super::{event_read_permission, may_read_delivery, require_event_read_permissions};
    use crate::events::WebhookEventType;
    use axum::http::StatusCode;
    use chrono::Utc;
    use temps_authz::{AuthContext, Permission};
    use temps_core::problemdetails::Problem;
    use temps_entities::users;

    fn test_user() -> users::Model {
        let now = Utc::now();
        users::Model {
            id: 1,
            name: "Test User".to_string(),
            email: "test@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Build an `AuthContext` with explicit custom permissions and no predefined
    /// role. `AuthContext::has_permission` checks `custom_permissions` first,
    /// so only the supplied list is effective — no role-based fallback.
    fn auth_with_permissions(permissions: Vec<Permission>) -> AuthContext {
        AuthContext::new_api_key(
            test_user(),
            None,              // no predefined role
            Some(permissions), // custom permission set
            "test-key".to_string(),
            1,
        )
    }

    fn backup_subscription_gate(
        auth: &AuthContext,
        events: &[WebhookEventType],
    ) -> Result<(), Problem> {
        require_event_read_permissions(auth, events)
    }

    fn subscribes_to_backup_events(events: &[WebhookEventType]) -> bool {
        events
            .iter()
            .any(|event| event_read_permission(event) == Some(Permission::BackupsRead))
    }

    #[test]
    fn every_event_with_a_gated_payload_names_its_read_permission() {
        for event in WebhookEventType::all() {
            let expected = match event {
                WebhookEventType::BackupStarted
                | WebhookEventType::BackupCompleted
                | WebhookEventType::BackupFailed => Some(Permission::BackupsRead),
                WebhookEventType::EmailReceived => Some(Permission::EmailsRead),
                _ => None,
            };
            assert_eq!(event_read_permission(&event), expected, "{event}");
        }
    }

    #[test]
    fn a_subscription_changed_during_an_update_is_a_409() {
        let problem = super::webhook_error_problem(
            crate::service::WebhookError::ChangedConcurrently { webhook_id: 5 },
            "Failed to update webhook",
        );
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
    }

    #[test]
    fn console_event_list_offers_received_mail_and_backups_and_only_known_names() {
        let names: Vec<String> = super::event_catalog()
            .into_iter()
            .map(|event| event.event_type)
            .collect();
        for wanted in [
            "email.received",
            "backup.started",
            "backup.completed",
            "backup.failed",
        ] {
            assert!(names.iter().any(|name| name == wanted), "{wanted} missing");
        }
        for name in &names {
            assert!(WebhookEventType::from_str(name).is_some(), "{name}");
        }
    }

    #[test]
    fn subscribing_to_received_mail_needs_emails_read() {
        let auth = auth_with_permissions(vec![Permission::WebhooksCreate]);
        let err = require_event_read_permissions(
            &auth,
            &[
                WebhookEventType::DeploymentSucceeded,
                WebhookEventType::EmailReceived,
            ],
        )
        .expect_err("WebhooksCreate alone must not subscribe to email.received");
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
        let body = serde_json::to_string(&err.body).unwrap();
        assert!(body.contains("emails:read"), "{body}");

        let auth = auth_with_permissions(vec![Permission::WebhooksCreate, Permission::EmailsRead]);
        assert!(require_event_read_permissions(&auth, &[WebhookEventType::EmailReceived]).is_ok());
    }

    #[test]
    fn a_received_mail_webhook_also_needing_backups_read_checks_both() {
        let auth = auth_with_permissions(vec![Permission::WebhooksCreate, Permission::EmailsRead]);
        let events = [
            WebhookEventType::EmailReceived,
            WebhookEventType::BackupFailed,
        ];
        assert!(require_event_read_permissions(&auth, &events).is_err());
    }

    #[test]
    fn delivery_log_hides_received_mail_from_a_caller_without_emails_read() {
        let reader = auth_with_permissions(vec![Permission::WebhooksRead]);
        assert!(!may_read_delivery(&reader, "email.received"));
        assert!(!may_read_delivery(&reader, "backup.completed"));
        assert!(may_read_delivery(&reader, "deployment.succeeded"));
        assert!(may_read_delivery(&reader, "email.bounced"));
        // A name this build doesn't know carries no gated payload.
        assert!(may_read_delivery(&reader, "something.retired"));

        let mail_reader =
            auth_with_permissions(vec![Permission::WebhooksRead, Permission::EmailsRead]);
        assert!(may_read_delivery(&mail_reader, "email.received"));
        assert!(!may_read_delivery(&mail_reader, "backup.completed"));
    }

    // -------------------------------------------------------------------------
    // subscribes_to_backup_events unit tests
    // -------------------------------------------------------------------------

    #[test]
    fn parse_event_types_refuses_unknown_names_and_an_empty_list() {
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let known = WebhookEventType::BackupStarted.as_str();

        let problem = super::parse_event_types(&names(&["bogus"])).unwrap_err();
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        let body = serde_json::to_string(&problem.body).unwrap();
        assert!(body.contains("bogus"), "{body}");

        // A known name alongside doesn't rescue the unknown one.
        assert!(super::parse_event_types(&names(&[known, "bogus"])).is_err());
        assert!(super::parse_event_types(&[]).is_err());
        assert_eq!(super::parse_event_types(&names(&[known])).unwrap().len(), 1);
    }

    #[test]
    fn test_subscribes_to_backup_events_true_when_backup_started_present() {
        assert!(subscribes_to_backup_events(&[
            WebhookEventType::BackupStarted
        ]));
    }

    #[test]
    fn test_subscribes_to_backup_events_true_when_backup_completed_present() {
        assert!(subscribes_to_backup_events(&[
            WebhookEventType::BackupCompleted
        ]));
    }

    #[test]
    fn test_subscribes_to_backup_events_true_when_backup_failed_present() {
        assert!(subscribes_to_backup_events(&[
            WebhookEventType::BackupFailed
        ]));
    }

    #[test]
    fn test_subscribes_to_backup_events_true_when_backup_event_in_mixed_list() {
        let events = vec![
            WebhookEventType::DeploymentCreated,
            WebhookEventType::BackupCompleted,
            WebhookEventType::ProjectDeleted,
        ];
        assert!(subscribes_to_backup_events(&events));
    }

    #[test]
    fn test_subscribes_to_backup_events_false_for_deployment_events_only() {
        let events = vec![
            WebhookEventType::DeploymentCreated,
            WebhookEventType::DeploymentSucceeded,
            WebhookEventType::DeploymentFailed,
            WebhookEventType::DeploymentCancelled,
            WebhookEventType::DeploymentReady,
        ];
        assert!(!subscribes_to_backup_events(&events));
    }

    #[test]
    fn test_subscribes_to_backup_events_false_for_project_events() {
        let events = vec![
            WebhookEventType::ProjectCreated,
            WebhookEventType::ProjectDeleted,
        ];
        assert!(!subscribes_to_backup_events(&events));
    }

    #[test]
    fn test_subscribes_to_backup_events_false_for_domain_events() {
        let events = vec![
            WebhookEventType::DomainCreated,
            WebhookEventType::DomainProvisioned,
        ];
        assert!(!subscribes_to_backup_events(&events));
    }

    #[test]
    fn test_subscribes_to_backup_events_false_for_email_events() {
        let events = vec![
            WebhookEventType::EmailDelivered,
            WebhookEventType::EmailBounced,
            WebhookEventType::EmailComplained,
        ];
        assert!(!subscribes_to_backup_events(&events));
    }

    #[test]
    fn test_subscribes_to_backup_events_false_for_empty_list() {
        assert!(!subscribes_to_backup_events(&[]));
    }

    // -------------------------------------------------------------------------
    // Security gate tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_backup_gate_denied_when_webhooks_create_only_and_backup_started() {
        let auth = auth_with_permissions(vec![Permission::WebhooksCreate]);
        let result = backup_subscription_gate(&auth, &[WebhookEventType::BackupStarted]);
        let err = result.expect_err("WebhooksCreate alone must not clear the BackupsRead gate");
        assert_eq!(err.status_code, StatusCode::FORBIDDEN);
    }

    #[test]
    fn test_backup_gate_denied_when_webhooks_create_only_and_backup_completed() {
        let auth = auth_with_permissions(vec![Permission::WebhooksCreate]);
        let result = backup_subscription_gate(&auth, &[WebhookEventType::BackupCompleted]);
        assert_eq!(
            result.expect_err("must be denied").status_code,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn test_backup_gate_denied_when_webhooks_create_only_and_backup_failed() {
        let auth = auth_with_permissions(vec![Permission::WebhooksCreate]);
        let result = backup_subscription_gate(&auth, &[WebhookEventType::BackupFailed]);
        assert_eq!(
            result.expect_err("must be denied").status_code,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn test_backup_gate_denied_when_single_backup_event_mixed_into_otherwise_innocent_list() {
        // One backup event hidden among deployment events must still trigger the gate.
        let auth = auth_with_permissions(vec![Permission::WebhooksCreate]);
        let events = vec![
            WebhookEventType::DeploymentSucceeded,
            WebhookEventType::BackupFailed,
        ];
        let result = backup_subscription_gate(&auth, &events);
        assert_eq!(
            result
                .expect_err("one backup event in the list must trigger the gate")
                .status_code,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn test_backup_gate_allowed_when_webhooks_create_and_backups_read_both_present() {
        let auth = auth_with_permissions(vec![Permission::WebhooksCreate, Permission::BackupsRead]);
        let result = backup_subscription_gate(&auth, &[WebhookEventType::BackupCompleted]);
        assert!(
            result.is_ok(),
            "WebhooksCreate + BackupsRead must satisfy the backup-event gate"
        );
    }

    #[test]
    fn test_backup_gate_allowed_when_webhooks_create_only_and_no_backup_events_in_list() {
        // Non-backup events pass without any BackupsRead check — this is the
        // "create/update_webhook with deployment events succeeds for a
        // WebhooksCreate-only principal" case from the task requirements.
        let auth = auth_with_permissions(vec![Permission::WebhooksCreate]);
        let events = vec![
            WebhookEventType::DeploymentCreated,
            WebhookEventType::DeploymentSucceeded,
            WebhookEventType::ProjectDeleted,
        ];
        let result = backup_subscription_gate(&auth, &events);
        assert!(
            result.is_ok(),
            "WebhooksCreate alone is sufficient when no backup events are requested"
        );
    }
}

#[cfg(test)]
mod retry_delivery_tests {
    use super::retry_delivery_problem;
    use crate::service::WebhookError;
    use axum::http::StatusCode;

    #[test]
    fn every_out_of_scope_retry_has_an_identical_non_enumerating_404() {
        let errors = [
            WebhookError::DeliveryNotInScope {
                project_id: 1,
                webhook_id: 10,
                delivery_id: 20,
            },
            WebhookError::DeliveryNotInScope {
                project_id: 1,
                webhook_id: 99,
                delivery_id: 20,
            },
            WebhookError::DeliveryNotInScope {
                project_id: 1,
                webhook_id: 10,
                delivery_id: 999,
            },
        ];

        let problems = errors.map(retry_delivery_problem);
        let mut expected_body = problems[0].body.clone();
        expected_body.remove("timestamp");
        for problem in &problems {
            assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
            let mut body = problem.body.clone();
            body.remove("timestamp");
            assert_eq!(body, expected_body);
            let title_and_detail = format!(
                "{} {}",
                body.get("title").unwrap(),
                body.get("detail").unwrap()
            );
            assert!(!title_and_detail.contains("20"));
            assert!(!title_and_detail.contains("99"));
            assert!(!title_and_detail.contains("999"));
        }
    }
}

#[cfg(test)]
mod response_shape_tests {
    use super::{unsaved_retry_detail, WebhookDeliveryResponse, WebhookResponse};
    use chrono::Utc;

    fn attempt(
        id: i32,
        delivery_id: Option<i32>,
        attempt_number: i32,
    ) -> temps_entities::webhook_deliveries::Model {
        temps_entities::webhook_deliveries::Model {
            id,
            webhook_id: 10,
            event_type: "deployment.succeeded".to_string(),
            event_id: "event-1".to_string(),
            payload: "{}".to_string(),
            success: false,
            status_code: Some(500),
            error_message: None,
            attempt_number,
            delivery_id,
            created_at: Utc::now(),
            delivered_at: None,
        }
    }

    #[test]
    fn retry_attempt_reports_the_delivery_it_belongs_to() {
        let first = WebhookDeliveryResponse::from(attempt(20, Some(20), 1));
        let retry = WebhookDeliveryResponse::from(attempt(21, Some(20), 2));

        assert_eq!(first.delivery_id, retry.delivery_id);
        assert_eq!((first.id, first.attempt_number), (20, 1));
        assert_eq!((retry.id, retry.attempt_number), (21, 2));
    }

    #[test]
    fn row_without_a_recorded_delivery_id_is_its_own_delivery() {
        let legacy = WebhookDeliveryResponse::from(attempt(7, None, 1));
        assert_eq!(legacy.delivery_id, 7);
    }

    #[test]
    fn subscriptions_are_reported_with_the_canonical_dotted_names() {
        let model = temps_entities::webhooks::Model {
            id: 1,
            project_id: 1,
            url: "https://example.com/hook".to_string(),
            secret: None,
            // One subscription stored before the names were aligned, one after,
            // and one name this build does not know.
            events: r#"["deployment_succeeded","deployment.failed","future.event"]"#.to_string(),
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        let response = WebhookResponse::from(model);

        assert_eq!(
            response.events,
            vec!["deployment.succeeded", "deployment.failed", "future.event"]
        );
    }

    #[test]
    fn an_unsaved_retry_says_whether_it_was_sent() {
        let detail = |attempt_id, sent, success, error_message: Option<&str>| {
            unsaved_retry_detail(
                &crate::service::WebhookDeliveryResult {
                    webhook_id: 10,
                    delivery_id: 5,
                    attempt_id,
                    sent,
                    success,
                    status_code: None,
                    error_message: error_message.map(str::to_string),
                    attempt_number: 2,
                    delivered_at: chrono::Utc::now(),
                    record: None,
                    recording_error: Some("database went away".to_string()),
                },
                10,
                5,
            )
        };
        let sent = detail(6, true, true, None);
        assert!(sent.contains("was sent (success: true)"), "{sent}");
        for unsent in [
            detail(6, false, false, Some("the secret does not open")),
            detail(0, false, false, None),
        ] {
            assert!(unsent.contains("was not sent"), "{unsent}");
            assert!(unsent.contains("database went away"), "{unsent}");
        }
        assert!(detail(6, false, false, Some("the secret does not open"))
            .contains("the secret does not open"));
    }
}
