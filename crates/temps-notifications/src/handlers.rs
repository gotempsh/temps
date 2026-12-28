// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::digest::DigestService;
use crate::error::NotificationError;
use crate::routing::{
    NotificationRoute, NotificationRoutePage, NotificationRouteProject,
    NotificationRouteTestResult, NotificationRoutingService, RouteTestDelivery,
    RouteTestDeliveryStatus,
};
use crate::security_events::departed::actor_name;
use crate::services::{
    ChangedProvider, CheckedProviderUpdate, DeletedProvider, NotificationPreferences,
    NotificationPreferencesError, NotificationPreferencesService, NotificationProviderConfigError,
    NotificationProviderCreateError, NotificationProviderRevealError, NotificationService,
    ProviderChangeApproval, ProviderChangeError, ProviderEditor, TlsMode,
    PROVIDER_DELETED_OPERATION, PROVIDER_UPDATED_OPERATION,
};
use crate::telegram::TELEGRAM_PROVIDER_TYPE;
use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_authz::permission_guard;
use temps_authz::{Permission, RequireAuth};
use temps_core::ai_tool_call::AiToolCall;
use temps_core::error_builder::ErrorBuilder;
use temps_core::problemdetails::{PermissionDenialKind, Problem};
use temps_core::secret_string::SecretString;
use temps_core::{AuditContext, AuditLogger, AuditOperation, RequestMetadata};
use tracing::{error, info, warn};
use utoipa::OpenApi;

mod account_email;
mod notification_routes;
mod route_access;
use account_email::*;
pub use account_email::{AccountEmailSetupResponse, MarkedAccountEmailProviderResponse};
use notification_routes::{
    create_notification_route, delete_notification_route, get_notification_delivery_coverage,
    get_notification_route, list_notification_routes, notification_route_problem,
    test_notification_route, update_notification_route,
};
pub use notification_routes::{
    CreateNotificationRouteRequest, NotificationDeliveryCoverageResponse,
    UpdateNotificationRouteRequest,
};
use route_access::{authorize_provider_change, catch_all_notice};

#[derive(Clone)]
pub struct NotificationState {
    notification_service: Arc<NotificationService>,
    notification_routing_service: Arc<NotificationRoutingService>,
    notification_preferences_service: Arc<NotificationPreferencesService>,
    digest_service: Arc<DigestService>,
    pub audit_service: Arc<dyn AuditLogger>,
    sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    /// Team-based project access, when a plugin provides it. A route
    /// filtered to a project forwards that project's notifications, so
    /// naming one in a route needs access to it.
    project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

/// Refuse to add or change a mail server while second-person approvals are
/// on (ADR-136): password reset links go out through it, so whoever runs it
/// can take over any account, an approver's included. With approvals off the
/// policy allows it and nothing changes; the service asks again where it
/// writes the provider.
async fn require_account_mail_authority(
    state: &NotificationState,
    auth: &temps_authz::context::AuthContext,
) -> Result<(), Problem> {
    let _: temps_core::Clearance = temps_authz::second_person::require_unheld(
        state.sensitive_action_authorizer.as_ref(),
        auth,
        temps_core::SensitiveAction::ChangeAccountMailServer,
        "Password reset links are sent through this mail server. Ask to turn second-person \
         approvals off with PUT /approvals/settings, which another administrator approves, \
         change the mail server, then turn approvals on again",
    )
    .await?;
    Ok(())
}

impl NotificationState {
    pub fn new(
        notification_service: Arc<NotificationService>,
        notification_routing_service: Arc<NotificationRoutingService>,
        notification_preferences_service: Arc<NotificationPreferencesService>,
        digest_service: Arc<DigestService>,
        audit_service: Arc<dyn AuditLogger>,
        sensitive_action_authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer>,
    ) -> Self {
        Self {
            sensitive_action_authorizer,
            notification_service,
            notification_routing_service,
            notification_preferences_service,
            digest_service,
            audit_service,
            project_access_checker: None,
        }
    }

    /// Checks route project filters against `checker`, which a plugin
    /// registers; without one, team membership restricts nothing.
    pub fn with_project_access_checker(
        mut self,
        checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    ) -> Self {
        self.project_access_checker = checker;
        self
    }
}

// ── Audit types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Serialize)]
struct NotificationProviderAudit {
    context: AuditContext,
    provider_id: i32,
    provider_type: String,
    action: String,
    /// The account-email setting the write asked for, when it set one.
    #[serde(skip_serializing_if = "Option::is_none")]
    use_for_account_email: Option<bool>,
    /// Whether the provider was approved to receive security notifications:
    /// the audit field that makes this change a security event
    /// (`SECURITY_DESTINATION_FIELD`).
    receives_security_events: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
struct NotificationPreferencesAudit {
    context: AuditContext,
    action: String,
}

#[derive(Debug, Clone, serde::Serialize)]
struct NotificationRouteAudit {
    context: AuditContext,
    route_id: i32,
    action: String,
}

#[derive(Debug, Clone, serde::Serialize)]
struct NotificationProviderConfigRevealedAudit {
    context: AuditContext,
    provider_id: i32,
    provider_type: String,
    field: String,
}

impl AuditOperation for NotificationProviderAudit {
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

impl AuditOperation for NotificationPreferencesAudit {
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

impl AuditOperation for NotificationRouteAudit {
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

impl AuditOperation for NotificationProviderConfigRevealedAudit {
    fn operation_type(&self) -> String {
        "NOTIFICATION_PROVIDER_CONFIG_REVEALED".to_string()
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

fn make_audit_context(auth: &temps_authz::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// Who asks for a provider change, for the service that decides whether they
/// may make it ([`NotificationService::change_provider`]).
fn provider_editor(
    auth: &temps_authz::AuthContext,
    metadata: &RequestMetadata,
    from_assistant: bool,
    approval: ProviderChangeApproval,
) -> ProviderEditor {
    ProviderEditor {
        name: actor_name(auth.user.as_ref()),
        ip_address: Some(metadata.ip_address.clone()),
        from_assistant,
        approval,
        decides_security_destinations: auth.has_permission(&Permission::SettingsWrite),
    }
}

/// The answer to a provider change that was refused or failed. `write`
/// answers a failure of the change itself.
fn provider_change_problem(
    error: ProviderChangeError,
    auth: &temps_authz::AuthContext,
    write: impl FnOnce(NotificationError) -> Problem,
) -> Problem {
    match error {
        ProviderChangeError::NotChecked {
            provider_id,
            source,
        } => {
            error!(
                provider_id,
                error = %source,
                "could not check whether a notification provider receives security notifications; it was not changed"
            );
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Notification Provider Not Changed")
                .detail(format!(
                    "Could not check whether provider {provider_id} receives security \
                     notifications, so it was not changed. Retry."
                ))
                .value("provider_id", provider_id)
                .build()
        }
        error @ ProviderChangeError::AssistantRefused { provider_id } => {
            ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_(SECURITY_DESTINATION_PROTECTED_PROBLEM_TYPE)
                .title("Security Notification Destination")
                .detail(error.to_string())
                .value("provider_id", provider_id)
                .build()
        }
        // As `permission_guard!(auth, SettingsWrite)` answers it.
        ProviderChangeError::AdministratorOnly { .. } => {
            let required = Permission::SettingsWrite.to_string();
            ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_("https://temps.sh/probs/insufficient-permissions")
                .title("Insufficient Permissions")
                .detail(format!("This operation requires the {required} permission"))
                .value("required_permission", required.clone())
                .value("user_role", auth.effective_role.to_string())
                .permission_denial(PermissionDenialKind::InsufficientPermission, Some(required))
                .build()
        }
        ProviderChangeError::Write(error) => write(error),
    }
}

/// The part of an update that waits for the network, done before
/// [`NotificationService::change_provider`] takes the lock every channel
/// change shares.
/// Nothing is written yet, so a client that disconnects here stops it.
async fn check_update(request: UpdateProviderRequest) -> CheckedProviderUpdate {
    crate::services::UpdateProviderRequest::from(request)
        .check_destination()
        .await
}

/// Run a notification provider or route change (`operation` on record
/// `id`) on a task of its own and wait for it. Axum drops a handler's future
/// when the client disconnects; on its own task the change, the notice to the
/// destinations it took away and its audit record (which raises the security
/// alert) always run to the end, rather than stopping halfway with a saved
/// change nobody was told about. Dropping the `JoinHandle` detaches the task
/// rather than cancelling it.
async fn run_to_completion<T: Send + 'static>(
    operation: &'static str,
    id: i32,
    work: impl std::future::Future<Output = Result<T, Problem>> + Send + 'static,
) -> Result<T, Problem> {
    let work = temps_core::saves::note_for_caller(work);
    tokio::spawn(work).await.map_err(|join_error| {
        error!(id, operation, error = %join_error, "Notification channel change did not complete");
        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
            .title("Notification Channel Change Did Not Complete")
            .detail(format!(
                "The {operation} for ID {id} did not complete. Check the \
                 notification providers and routes, then retry."
            ))
            .value("id", id)
            .build()
    })?
}

#[derive(OpenApi)]
#[openapi(
    paths(
        list_notification_providers,
        get_account_email_setup,
        get_notification_provider,
        reveal_notification_provider_config,
        create_notification_provider,
        update_notification_provider,
        delete_notification_provider,
        test_notification_provider,
        notification_routes::list_notification_routes,
        notification_routes::get_notification_route,
        notification_routes::create_notification_route,
        notification_routes::update_notification_route,
        notification_routes::delete_notification_route,
        notification_routes::get_notification_delivery_coverage,
        notification_routes::test_notification_route,
        create_slack_provider,
        create_notification_email_provider,
        create_webhook_provider,
        create_cloudflare_provider,
        update_slack_provider,
        update_notification_email_provider,
        update_webhook_provider,
        update_cloudflare_provider,
        create_telegram_provider,
        update_telegram_provider,
        get_preferences,
        update_preferences,
        delete_preferences,
        trigger_weekly_digest,
    ),
    components(
        schemas(
            NotificationProviderResponse,
            AccountEmailSetupResponse,
            MarkedAccountEmailProviderResponse,
            CreateProviderRequest,
            UpdateProviderRequest,
            TestProviderResponse,
            NotificationRoute,
            NotificationRouteProject,
            temps_core::notifications::NotificationSource,
            NotificationRoutePage,
            CreateNotificationRouteRequest,
            UpdateNotificationRouteRequest,
            NotificationDeliveryCoverageResponse,
            NotificationRouteTestResult,
            RouteTestDelivery,
            RouteTestDeliveryStatus,
            SensitiveConfigValueResponse,
            SlackConfig,
            EmailConfig,
            WebhookConfig,
            TlsMode,
            CreateSlackProviderRequest,
            CreateNotificationEmailProviderRequest,
            CreateWebhookProviderRequest,
            CloudflareConfig,
            CreateCloudflareProviderRequest,
            UpdateSlackProviderRequest,
            UpdateNotificationEmailProviderRequest,
            UpdateWebhookProviderRequest,
            UpdateCloudflareProviderRequest,
            TelegramConfig,
            CreateTelegramProviderRequest,
            UpdateTelegramProviderRequest,
            NotificationPreferencesResponse,
            UpdatePreferencesRequest,
            TriggerDigestResponse,
        )
    ),
    info(
        title = "Notifications API",
        description = "API endpoints for managing notification providers and user notification preferences. \
        Handles email, Slack, webhook, Telegram, and other notification delivery services, as well as user notification settings.",
        version = "1.0.0"
    ),
    tags(
        (name = "Notification Providers", description = "Notification provider management endpoints"),
        (name = "Notification Routes", description = "Severity routing from notifications to providers"),
        (name = "Notification Preferences", description = "User notification preferences and settings")
    )
)]
pub struct NotificationProvidersApiDoc;

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct NotificationProviderResponse {
    pub id: i32,
    pub name: String,
    pub provider_type: String,
    pub config: serde_json::Value,
    pub enabled: bool,
    /// Whether password reset and email verification mail goes through this
    /// provider. Only email providers can be marked, by an administrator.
    pub use_for_account_email: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// Set only when creating a provider did not give it a route for every
    /// notification: which projects its route forwards instead, or why it
    /// has no route yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_notice: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SensitiveConfigValueResponse {
    pub value: String,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CreateProviderRequest {
    pub name: String,
    pub provider_type: String,
    pub config: serde_json::Value,
    pub enabled: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UpdateProviderRequest {
    pub name: Option<String>,
    pub config: Option<serde_json::Value>,
    pub enabled: Option<bool>,
    /// Use this provider for account emails (password reset, email
    /// verification). Email providers only; instance administrators only.
    #[serde(default)]
    pub use_for_account_email: Option<bool>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct TestProviderResponse {
    pub success: bool,
    pub message: Option<String>,
}

/// Request-side Slack config. Deliberately not `Serialize`: the webhook URL is
/// a `SecretString`, which would serialize as `"***"`. Use
/// [`SlackConfig::into_stored_value`] to build the value that gets encrypted.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SlackConfig {
    pub webhook_url: SecretString,
    pub channel: Option<String>,
}

impl SlackConfig {
    /// The JSON persisted (encrypted) for this provider, with the secret exposed.
    pub fn into_stored_value(self) -> serde_json::Value {
        serde_json::json!({
            "webhook_url": self.webhook_url.into_exposed(),
            "channel": self.channel,
        })
    }
}

/// Request-side SMTP config. Not `Serialize` for the same reason as
/// [`SlackConfig`]; use [`EmailConfig::into_stored_value`].
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct EmailConfig {
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: String,
    pub password: SecretString,
    pub from_name: Option<String>,
    pub from_address: String,
    pub to_addresses: Vec<String>,
    #[serde(default = "default_tls_mode")]
    pub tls_mode: TlsMode,
    #[serde(default = "default_starttls_required")]
    pub starttls_required: bool, // Only used when tls_mode is Starttls
    #[serde(default = "default_accept_invalid_certs")]
    pub accept_invalid_certs: bool, // Accept self-signed certificates (use with caution)
}

impl EmailConfig {
    /// The JSON persisted (encrypted) for this provider, with the secret exposed.
    pub fn into_stored_value(self) -> serde_json::Value {
        serde_json::json!({
            "smtp_host": self.smtp_host,
            "smtp_port": self.smtp_port,
            "username": self.username,
            "password": self.password.into_exposed(),
            "from_name": self.from_name,
            "from_address": self.from_address,
            "to_addresses": self.to_addresses,
            "tls_mode": self.tls_mode,
            "starttls_required": self.starttls_required,
            "accept_invalid_certs": self.accept_invalid_certs,
        })
    }
}

fn default_tls_mode() -> TlsMode {
    TlsMode::Starttls
}

fn default_starttls_required() -> bool {
    true
}

fn default_accept_invalid_certs() -> bool {
    false // Default to secure behavior
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateSlackProviderRequest {
    pub name: String,
    pub config: SlackConfig,
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateNotificationEmailProviderRequest {
    pub name: String,
    pub config: EmailConfig,
    pub enabled: Option<bool>,
    /// Use this provider for account emails (password reset, email
    /// verification). Email providers only; instance administrators only.
    #[serde(default)]
    pub use_for_account_email: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UpdateSlackProviderRequest {
    /// New name; must not be empty or only whitespace.
    pub name: Option<String>,
    /// Replacement config. Omit it to keep the stored one (for example to
    /// rename or disable the provider). Send `***` for a masked secret to
    /// keep its stored value.
    pub config: Option<SlackConfig>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UpdateNotificationEmailProviderRequest {
    /// New name; must not be empty or only whitespace.
    pub name: Option<String>,
    /// Replacement config. Omit it to keep the stored one (for example to
    /// rename or disable the provider). Send `***` for a masked secret to
    /// keep its stored value.
    pub config: Option<EmailConfig>,
    pub enabled: Option<bool>,
    /// Use this provider for account emails (password reset, email
    /// verification). Email providers only; instance administrators only.
    #[serde(default)]
    pub use_for_account_email: Option<bool>,
}

/// Configuration for a generic webhook notification provider
///
/// Request-side config. Not `Serialize`: every header value is a
/// `SecretString` (reads mask them all, because they are where a webhook's
/// credential goes), so use [`WebhookConfig::into_stored_value`].
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct WebhookConfig {
    /// The URL to send webhook requests to
    #[schema(example = "https://api.example.com/notifications")]
    pub url: String,
    /// HTTP method to use (POST, PUT, PATCH). Defaults to POST.
    #[serde(default = "default_http_method")]
    #[schema(example = "POST")]
    pub method: String,
    /// Custom headers to include in the request (e.g., for authentication
    /// tokens). Every value is treated as a credential: write-only, masked on
    /// read, and taken by the AI assistant through a secret slot.
    #[serde(default)]
    #[schema(example = json!({"Authorization": "Bearer your-token", "X-Custom-Header": "custom-value"}))]
    pub headers: std::collections::BTreeMap<String, SecretString>,
    /// Request timeout in seconds, from 1 to 120. Defaults to 30.
    #[serde(default = "default_timeout_secs")]
    #[schema(example = 30, minimum = 1, maximum = 120)]
    pub timeout_secs: u64,
}

impl WebhookConfig {
    /// The JSON persisted (encrypted) for this provider, with the header
    /// values exposed.
    pub fn into_stored_value(self) -> serde_json::Value {
        let headers: serde_json::Map<String, serde_json::Value> = self
            .headers
            .into_iter()
            .map(|(name, value)| (name, serde_json::Value::String(value.into_exposed())))
            .collect();
        serde_json::json!({
            "url": self.url,
            "method": self.method,
            "headers": headers,
            "timeout_secs": self.timeout_secs,
        })
    }
}

fn default_http_method() -> String {
    "POST".to_string()
}

fn default_timeout_secs() -> u64 {
    30
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateWebhookProviderRequest {
    pub name: String,
    pub config: WebhookConfig,
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UpdateWebhookProviderRequest {
    /// New name; must not be empty or only whitespace.
    pub name: Option<String>,
    /// Replacement config. Omit it to keep the stored one (for example to
    /// rename or disable the provider). Send `***` for a masked secret to
    /// keep its stored value.
    pub config: Option<WebhookConfig>,
    pub enabled: Option<bool>,
}

/// Configuration for a Cloudflare Email Sending notification provider.
///
/// Notifications are delivered through Cloudflare's transactional Email Sending
/// API. Only the account, token, sender and recipients are configured here —
/// subject and body are derived from each notification.
/// Request-side config. Not `Serialize`: `api_token` is a `SecretString`; use
/// [`CloudflareConfig::into_stored_value`].
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CloudflareConfig {
    /// Cloudflare account id that owns the Email Sending configuration.
    #[schema(example = "023e105f4ecef8ad9ca31a8372d0c353")]
    pub account_id: String,
    /// Cloudflare API token with the Email Sending permission. Encrypted at
    /// rest and masked in normal API responses.
    pub api_token: SecretString,
    /// Verified sender address (must belong to a domain enabled for Cloudflare
    /// Email Sending).
    #[schema(example = "welcome@infracf.example.com")]
    pub from_address: String,
    /// Optional human-friendly sender name shown in the recipient's inbox.
    #[serde(default)]
    pub from_name: Option<String>,
    /// Recipients that should receive the notification.
    pub to_addresses: Vec<String>,
}

impl CloudflareConfig {
    /// The JSON persisted (encrypted) for this provider, with the secret exposed.
    pub fn into_stored_value(self) -> serde_json::Value {
        serde_json::json!({
            "account_id": self.account_id,
            "api_token": self.api_token.into_exposed(),
            "from_address": self.from_address,
            "from_name": self.from_name,
            "to_addresses": self.to_addresses,
        })
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateCloudflareProviderRequest {
    pub name: String,
    pub config: CloudflareConfig,
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UpdateCloudflareProviderRequest {
    /// New name; must not be empty or only whitespace.
    pub name: Option<String>,
    /// Replacement config. Omit it to keep the stored one (for example to
    /// rename or disable the provider). Send `***` for a masked secret to
    /// keep its stored value.
    pub config: Option<CloudflareConfig>,
    pub enabled: Option<bool>,
}

/// Configuration for a Telegram notification provider (Telegram Bot API
/// `sendMessage`). Request-side config. Not `Serialize`: `bot_token` is a
/// `SecretString`; use [`TelegramConfig::into_stored_value`].
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct TelegramConfig {
    /// Bot token from @BotFather. Encrypted at rest and masked in normal API
    /// responses. Send `***` on update to keep the stored token.
    pub bot_token: SecretString,
    /// Chat to post to: a numeric user, group or channel ID (`-100…` for
    /// supergroups and channels) or a public `@channelusername`. A JSON
    /// integer is accepted too.
    #[serde(deserialize_with = "crate::telegram::deserialize_chat_id")]
    #[schema(schema_with = telegram_chat_id_schema)]
    pub chat_id: String,
    /// Optional forum topic (`message_thread_id`) for forum-style groups.
    #[serde(default)]
    #[schema(example = 42)]
    pub message_thread_id: Option<i64>,
}

/// OpenAPI schema for [`TelegramConfig::chat_id`]: a string, or the JSON
/// integer form Telegram itself uses for chat IDs. Both are stored as a string.
fn telegram_chat_id_schema() -> utoipa::openapi::schema::Schema {
    use utoipa::openapi::schema::{ObjectBuilder, OneOfBuilder, Schema, Type};
    use utoipa::openapi::{KnownFormat, SchemaFormat};

    Schema::OneOf(
        OneOfBuilder::new()
            .item(ObjectBuilder::new().schema_type(Type::String))
            .item(
                ObjectBuilder::new()
                    .schema_type(Type::Integer)
                    .format(Some(SchemaFormat::KnownFormat(KnownFormat::Int64))),
            )
            .description(Some(
                "Chat to post to: a numeric user, group or channel ID (`-100…` for \
                 supergroups and channels) or a public `@channelusername`. A JSON \
                 integer is accepted too.",
            ))
            .examples([serde_json::json!("-1001234567890")])
            .build(),
    )
}

impl TelegramConfig {
    /// The JSON persisted (encrypted) for this provider, with the secret exposed.
    pub fn into_stored_value(self) -> serde_json::Value {
        serde_json::json!({
            "bot_token": self.bot_token.into_exposed().trim(),
            "chat_id": self.chat_id.trim(),
            "message_thread_id": self.message_thread_id,
        })
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateTelegramProviderRequest {
    pub name: String,
    pub config: TelegramConfig,
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UpdateTelegramProviderRequest {
    /// New name; must not be empty or only whitespace.
    pub name: Option<String>,
    /// Replacement config. Omit it to keep the stored one (for example to
    /// rename or disable the provider). Send `***` for a masked secret to
    /// keep its stored value.
    pub config: Option<TelegramConfig>,
    pub enabled: Option<bool>,
}

/// List all notification providers
#[utoipa::path(
    get,
    path = "/notification-providers",
    responses(
        (status = 200, description = "Successfully retrieved providers", body = Vec<NotificationProviderResponse>),
        (status = 500, description = "Internal server error")
    ),
    params(
        temps_core::PaginationParams,
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn list_notification_providers(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Query(pagination): Query<temps_core::PaginationParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersRead);
    info!("Listing notification providers");

    let (page, page_size) = pagination.normalize();

    match app_state
        .notification_service
        .list_providers_paginated(page, page_size)
        .await
    {
        Ok(providers) => {
            let mut response_vec = Vec::new();
            for p in providers {
                let config = app_state
                    .notification_service
                    .decrypt_provider_config(&p.config)
                    .map_err(|e| {
                        error!("Failed to decrypt provider config: {}", e);
                        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                            .title("Failed to decrypt provider configurations")
                            .detail(format!("Error: {}", e))
                            .build()
                    })?;
                response_vec.push(NotificationProviderResponse {
                    id: p.id,
                    name: p.name,
                    provider_type: p.provider_type,
                    config,
                    enabled: p.enabled,
                    use_for_account_email: p.use_for_account_email,
                    created_at: p.created_at,
                    updated_at: p.updated_at,
                    route_notice: None,
                });
            }
            Ok((StatusCode::OK, Json(response_vec)))
        }
        Err(e) => {
            error!("Failed to list notification providers: {}", e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to list notification providers")
                .detail(format!("Error: {}", e))
                .build())
        }
    }
}

/// Get a single notification provider
#[utoipa::path(
    get,
    path = "/notification-providers/{id}",
    responses(
        (status = 200, description = "Successfully retrieved provider", body = NotificationProviderResponse),
        (status = 404, description = "Provider not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn get_notification_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersRead);
    info!("Getting notification provider {}", id);
    match app_state.notification_service.get_provider(id).await {
        Ok(Some(provider)) => {
            let config = app_state
                .notification_service
                .decrypt_provider_config(&provider.config)
                .map_err(|e| {
                    error!("Failed to decrypt provider config: {}", e);
                    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Failed to decrypt provider configuration")
                        .detail(format!("Error: {}", e))
                        .build()
                })?;
            let response = NotificationProviderResponse {
                id: provider.id,
                name: provider.name,
                provider_type: provider.provider_type,
                config,
                enabled: provider.enabled,
                use_for_account_email: provider.use_for_account_email,
                created_at: provider.created_at,
                updated_at: provider.updated_at,
                route_notice: None,
            };
            Ok((StatusCode::OK, Json(response)).into_response())
        }
        Ok(None) => Err(provider_not_found(id)),
        Err(e) => {
            error!("Failed to get notification provider {}: {}", id, e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get notification provider")
                .detail(format!("Error: {}", e))
                .build())
        }
    }
}

#[utoipa::path(
    get,
    path = "/notification-providers/{id}/config/{field}",
    responses(
        (status = 200, description = "Sensitive provider configuration value", body = SensitiveConfigValueResponse),
        (status = 400, description = "Field is not revealable"),
        (status = 403, description = "Missing secrets:read permission"),
        (status = 404, description = "Provider or field not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID"),
        ("field" = String, Path, description = "Sensitive field, such as password or headers.Authorization")
    ),
    tag = "Notification Providers",
    security(("bearer_auth" = []))
)]
async fn reveal_notification_provider_config(
    State(app_state): State<Arc<NotificationState>>,
    Path((id, field)): Path<(i32, String)>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersRead);
    permission_guard!(auth, SecretsRead);

    let revealed = app_state
        .notification_service
        .reveal_provider_config_value(id, &field)
        .await
        .map_err(|error| {
            let status = match &error {
                NotificationProviderRevealError::ProviderNotFound { .. }
                | NotificationProviderRevealError::FieldNotFound { .. } => StatusCode::NOT_FOUND,
                NotificationProviderRevealError::FieldNotRevealable { .. } => {
                    StatusCode::BAD_REQUEST
                }
                NotificationProviderRevealError::Database { .. }
                | NotificationProviderRevealError::Decryption { .. }
                | NotificationProviderRevealError::Serialization { .. } => {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            };
            let detail = if status == StatusCode::INTERNAL_SERVER_ERROR {
                error!(provider_id = id, error = %error, "Notification config reveal failed");
                "The provider configuration could not be read".to_string()
            } else {
                error.to_string()
            };
            ErrorBuilder::new(status)
                .title("Configuration field could not be revealed")
                .detail(detail)
                .build()
        })?;
    let (provider_type, value) = revealed;

    let audit = NotificationProviderConfigRevealedAudit {
        context: make_audit_context(&auth, &metadata),
        provider_id: id,
        provider_type,
        field,
    };
    let audit_result = app_state.audit_service.create_audit_log(&audit).await;
    if let Err(error) = &audit_result {
        error!(provider_id = id, error = %error, "Failed to audit notification config reveal");
    }
    require_notification_reveal_audit(audit_result)?;

    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(SensitiveConfigValueResponse { value }),
    ))
}

fn require_notification_reveal_audit(result: temps_core::AuditResult<()>) -> Result<(), Problem> {
    result.map_err(|_| {
        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
            .title("Configuration value could not be revealed")
            .detail("The audit record for this reveal could not be written")
            .build()
    })
}

/// Create a new notification provider
#[utoipa::path(
    post,
    path = "/notification-providers",
    request_body = CreateProviderRequest,
    responses(
        (status = 201, description = "Successfully created provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid request"),
        (status = 403, description = "Insufficient permissions, or `APPROVAL_NOT_AVAILABLE`: approvals are on, and a mail server that password reset links are sent through needs a second person"),
        (status = 409, description = "Approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`), and this mail server needs a second person; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_notification_provider(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersCreate);
    // The account-email flag is set through the typed email endpoints or an
    // update, never here: this schema's name is shared with another API.
    require_email_provider_admin(&auth, &request.provider_type, false, "create")?;
    let scope = route_access::catch_all_scope(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
    )
    .await?;
    if request.provider_type == "email" {
        require_account_mail_authority(&app_state, &auth).await?;
    }
    info!("Creating notification provider {}", request.name);
    match app_state
        .notification_service
        .add_provider_scoped(
            request.name,
            request.provider_type,
            request.config,
            request.enabled.unwrap_or(true),
            &scope,
        )
        .await
    {
        Ok((provider, route_created)) => {
            let audit = NotificationProviderAudit {
                context: make_audit_context(&auth, &metadata),
                provider_id: provider.id,
                provider_type: provider.provider_type.clone(),
                action: "NOTIFICATION_PROVIDER_CREATED".to_string(),
                receives_security_events: false,
                use_for_account_email: None,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            let config = app_state
                .notification_service
                .decrypt_provider_config(&provider.config)
                .map_err(|e| {
                    error!("Failed to decrypt provider config: {}", e);
                    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Failed to decrypt provider configuration")
                        .detail(format!("Error: {}", e))
                        .build()
                })?;
            let response = NotificationProviderResponse {
                id: provider.id,
                name: provider.name,
                provider_type: provider.provider_type,
                config,
                enabled: provider.enabled,
                use_for_account_email: provider.use_for_account_email,
                created_at: provider.created_at,
                updated_at: provider.updated_at,
                route_notice: catch_all_notice(&scope, route_created),
            };
            Ok((StatusCode::CREATED, Json(response)))
        }
        Err(e) => Err(notification_provider_create_problem(
            &e,
            "Failed to create notification provider",
        )),
    }
}
impl From<UpdateProviderRequest> for crate::services::UpdateProviderRequest {
    fn from(request: UpdateProviderRequest) -> Self {
        Self {
            name: request.name,
            config: request.config,
            enabled: request.enabled,
            use_for_account_email: request.use_for_account_email,
        }
    }
}

/// Problem type of a 404 for a notification provider ID that does not exist.
pub const NOTIFICATION_PROVIDER_NOT_FOUND_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/notification-provider-not-found";
/// Problem type of a typed endpoint called with another type's provider ID.
pub const NOTIFICATION_PROVIDER_TYPE_MISMATCH_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/notification-provider-type-mismatch";
/// Problem type of a change the caller may not make because it decides who
/// receives security notifications.
pub(crate) const SECURITY_DESTINATION_PROTECTED_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/security-notification-destination-protected";

/// Problem type of a provider delete that would leave routes with no provider.
pub const NOTIFICATION_PROVIDER_IN_USE_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/notification-provider-in-use";
/// Problem type of a provider change refused because its routes forward other
/// projects than the ones the caller's access was checked for.
pub const NOTIFICATION_PROVIDER_PROJECTS_CHANGED_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/notification-provider-projects-changed";
/// Problem type of a provider config or name refused before it is stored.
pub const INVALID_NOTIFICATION_PROVIDER_PROBLEM_TYPE: &str =
    "https://temps.sh/probs/invalid-notification-provider";
/// Problem type of a notification route request or lookup that failed.
pub const NOTIFICATION_ROUTE_PROBLEM_TYPE: &str = "https://temps.sh/probs/notification-route";

fn provider_not_found(provider_id: i32) -> Problem {
    ErrorBuilder::new(StatusCode::NOT_FOUND)
        .type_(NOTIFICATION_PROVIDER_NOT_FOUND_PROBLEM_TYPE)
        .title("Notification Provider Not Found")
        .detail(NotificationError::ProviderNotFound { provider_id }.to_string())
        .value("provider_id", provider_id)
        .build()
}

fn invalid_provider_config(error: &NotificationProviderConfigError) -> Problem {
    ErrorBuilder::new(StatusCode::BAD_REQUEST)
        .type_(INVALID_NOTIFICATION_PROVIDER_PROBLEM_TYPE)
        .title("Invalid provider configuration")
        .detail(error.to_string())
        .build()
}

fn provider_projects_changed(error: &NotificationError, provider_id: i32) -> Problem {
    ErrorBuilder::new(StatusCode::CONFLICT)
        .type_(NOTIFICATION_PROVIDER_PROJECTS_CHANGED_PROBLEM_TYPE)
        .title("Notification Provider Routes Changed")
        .detail(error.to_string())
        .value("provider_id", provider_id)
        .build()
}

fn notification_provider_write_problem(error: &NotificationError, title: &'static str) -> Problem {
    if let NotificationError::Clearance(refused) = error {
        return Problem::from(refused.clone());
    }
    if let NotificationError::ConfigMerge(validation_error) = error {
        return ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .title("Invalid masked provider configuration")
            .detail(validation_error.to_string())
            .build();
    }
    if let NotificationError::ProviderTypeMismatch { actual, .. } = error {
        // The ID exists but belongs to another type: refusing with 409 and
        // the stored type says what to call instead, and nothing was written.
        return ErrorBuilder::new(StatusCode::CONFLICT)
            .type_(NOTIFICATION_PROVIDER_TYPE_MISMATCH_PROBLEM_TYPE)
            .title("Notification Provider Type Mismatch")
            .detail(error.to_string())
            .value("provider_type", actual.as_str())
            .build();
    }
    if let NotificationError::ProviderNotFound { provider_id } = error {
        return provider_not_found(*provider_id);
    }
    if let NotificationError::ProviderProjectsChanged { provider_id } = error {
        return provider_projects_changed(error, *provider_id);
    }
    if let NotificationError::InvalidProviderConfig(config_error) = error {
        return invalid_provider_config(config_error);
    }

    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
        .title(title)
        .detail("The notification provider could not be updated")
        .build()
}

fn provider_delete_problem(id: i32, error: &NotificationError) -> Problem {
    if let NotificationError::ProviderInUse { .. } = error {
        return ErrorBuilder::new(StatusCode::CONFLICT)
            .type_(NOTIFICATION_PROVIDER_IN_USE_PROBLEM_TYPE)
            .title("Notification Provider In Use")
            .detail(error.to_string())
            .value("provider_id", id)
            .build();
    }
    if let NotificationError::ProviderProjectsChanged { .. } = error {
        return provider_projects_changed(error, id);
    }
    error!("Failed to delete notification provider {}: {}", id, error);
    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
        .title("Failed to delete notification provider")
        .detail(format!("Error: {}", error))
        .build()
}

fn notification_provider_create_problem(
    error: &NotificationProviderCreateError,
    title: &'static str,
) -> Problem {
    match error {
        NotificationProviderCreateError::InvalidConfig { source, .. } => {
            invalid_provider_config(source)
        }
        NotificationProviderCreateError::Clearance(refused) => Problem::from(refused.clone()),
        NotificationProviderCreateError::Serialization { .. }
        | NotificationProviderCreateError::Encryption { .. }
        | NotificationProviderCreateError::Database { .. }
        | NotificationProviderCreateError::CatchAllRoute { .. } => {
            tracing::error!(error = %error, "Notification provider creation failed");
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title(title)
                .detail("The notification provider and its catch-all route could not be created")
                .build()
        }
    }
}

/// Update a notification provider
#[utoipa::path(
    put,
    path = "/notification-providers/{id}",
    request_body = UpdateProviderRequest,
    responses(
        (status = 200, description = "Successfully updated provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid minimum severity or masked provider configuration"),
        (status = 403, description = "Insufficient permissions; or your access is limited to some projects and a route using the provider forwards a project you cannot access, or every project; or the provider receives security notifications and you may not decide who does; or `APPROVAL_NOT_AVAILABLE`: approvals are on, and a mail server that password reset links are sent through needs a second person", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Provider not found"),
        (status = 409, description = "The provider's routes forward other projects than when the request was authorized, or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`), and this mail server needs a second person; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn update_notification_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Json(request): Json<UpdateProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersWrite);
    require_stored_email_provider_admin(
        &app_state,
        &auth,
        id,
        request.use_for_account_email.is_some(),
        "change",
    )
    .await?;
    // A provider's destination is where every route using it delivers. The
    // service refuses (409) if a route gained another project after this check.
    let approval = authorize_provider_change(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    // Only a mail server carries password reset links; its type never
    // changes after it is created, so this read decides for the write below.
    if request.config.is_some()
        || request.enabled == Some(true)
        || request.use_for_account_email == Some(true)
    {
        let provider = app_state
            .notification_service
            .get_provider(id)
            .await
            .map_err(|error| {
                error!(provider_id = id, %error, "Failed to load notification provider");
                ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .title("Failed to load notification provider")
                    .detail(format!("Notification provider {id} could not be read"))
                    .build()
            })?;
        if provider.is_some_and(|provider| provider.provider_type == "email") {
            require_account_mail_authority(&app_state, &auth).await?;
        }
    }
    info!("Updating notification provider {}", id);
    let use_for_account_email = request.use_for_account_email;
    let update = check_update(request).await;
    run_to_completion("notification provider update", id, async move {
        let editor = provider_editor(&auth, &metadata, ai_call.is_some(), approval);
        match app_state
            .notification_service
            .change_provider(id, None, update, &editor)
            .await
        {
            Ok(Some(ChangedProvider {
                provider,
                receives_security_events,
            })) => {
                let audit = NotificationProviderAudit {
                    context: make_audit_context(&auth, &metadata),
                    provider_id: provider.id,
                    provider_type: provider.provider_type.clone(),
                    action: PROVIDER_UPDATED_OPERATION.to_string(),
                    receives_security_events,
                    use_for_account_email,
                };
                if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                    error!("Failed to create audit log: {}", e);
                }

                let config = app_state
                    .notification_service
                    .decrypt_provider_config(&provider.config)
                    .map_err(|e| {
                        error!("Failed to decrypt provider config: {}", e);
                        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                            .title("Failed to decrypt provider configuration")
                            .detail(format!("Error: {}", e))
                            .build()
                    })?;
                let response = NotificationProviderResponse {
                    id: provider.id,
                    name: provider.name,
                    provider_type: provider.provider_type,
                    config,
                    enabled: provider.enabled,
                    use_for_account_email: provider.use_for_account_email,
                    created_at: provider.created_at,
                    updated_at: provider.updated_at,
                    route_notice: None,
                };
                Ok((StatusCode::OK, Json(response)))
            }
            Ok(None) => Err(provider_not_found(id)),
            Err(error) => Err(provider_change_problem(error, &auth, |e| {
                error!("Failed to update notification provider {}: {}", id, e);
                notification_provider_write_problem(&e, "Failed to update notification provider")
            })),
        }
    })
    .await
}

/// Delete a notification provider
#[utoipa::path(
    delete,
    path = "/notification-providers/{id}",
    responses(
        (status = 204, description = "Successfully deleted provider"),
        (status = 403, description = "Insufficient permissions; or your access is limited to some projects and a route using the provider forwards a project you cannot access, or every project; or the provider receives security notifications and you may not decide who does", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Provider not found"),
        (status = 409, description = "A route lists only this provider and deleting it would leave the route with none, or the provider's routes forward other projects than when the request was authorized"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn delete_notification_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersDelete);
    require_stored_email_provider_admin(&app_state, &auth, id, false, "delete").await?;
    // A provider's destination is where every route using it delivers. The
    // service refuses (409) if a route gained another project after this check.
    let approval = authorize_provider_change(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    info!("Deleting notification provider {}", id);
    run_to_completion("notification provider deletion", id, async move {
        let editor = provider_editor(&auth, &metadata, ai_call.is_some(), approval);
        match app_state
            .notification_service
            .remove_provider(id, &editor)
            .await
        {
            Ok(Some(DeletedProvider {
                receives_security_events,
            })) => {
                let audit = NotificationProviderAudit {
                    context: make_audit_context(&auth, &metadata),
                    provider_id: id,
                    provider_type: "unknown".to_string(),
                    action: PROVIDER_DELETED_OPERATION.to_string(),
                    receives_security_events,
                    use_for_account_email: None,
                };
                if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                    error!("Failed to create audit log: {}", e);
                }

                Ok(StatusCode::NO_CONTENT)
            }
            Ok(None) => Err(provider_not_found(id)),
            Err(error) => Err(provider_change_problem(error, &auth, |e| {
                provider_delete_problem(id, &e)
            })),
        }
    })
    .await
}

/// Test a notification provider
#[utoipa::path(
    post,
    path = "/notification-providers/{id}/test",
    responses(
        (status = 200, description = "Test result", body = TestProviderResponse),
        (status = 404, description = "Provider not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn test_notification_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    // Sends a real test notification through the provider (Slack message, webhook
    // POST, etc.) rather than just reading configuration, so it requires write.
    permission_guard!(auth, NotificationProvidersWrite);
    require_stored_email_provider_admin(&app_state, &auth, id, false, "test").await?;
    info!("Testing notification provider {}", id);
    match app_state.notification_service.test_provider(id).await {
        Ok(outcome) => {
            let audit = NotificationProviderAudit {
                context: make_audit_context(&auth, &metadata),
                provider_id: id,
                provider_type: "unknown".to_string(),
                action: "NOTIFICATION_PROVIDER_TESTED".to_string(),
                receives_security_events: false,
                use_for_account_email: None,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok((
                StatusCode::OK,
                Json(TestProviderResponse {
                    success: outcome.success,
                    message: Some(outcome.message),
                }),
            ))
        }
        // A destination that refuses or cannot be reached is `Ok` with
        // `success: false`; an error here is about the provider itself.
        Err(NotificationError::ProviderNotFound { provider_id }) => {
            Err(provider_not_found(provider_id))
        }
        Err(e) => {
            error!("Failed to test notification provider {}: {}", id, e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to test notification provider")
                .detail(format!(
                    "Notification provider {id} could not be loaded for the test: {e}"
                ))
                .build())
        }
    }
}

/// Create a new Slack notification provider
#[utoipa::path(
    post,
    path = "/notification-providers/slack",
    request_body = CreateSlackProviderRequest,
    responses(
        (status = 201, description = "Successfully created Slack provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid request"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_slack_provider(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateSlackProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersCreate);
    let scope = route_access::catch_all_scope(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
    )
    .await?;
    info!("Creating Slack notification provider {}", request.name);
    let enabled = request.enabled.unwrap_or(true);
    let config = request.config.into_stored_value();
    match app_state
        .notification_service
        .add_provider_scoped(request.name, "slack".to_string(), config, enabled, &scope)
        .await
    {
        Ok((provider, route_created)) => {
            let audit = NotificationProviderAudit {
                context: make_audit_context(&auth, &metadata),
                provider_id: provider.id,
                provider_type: "slack".to_string(),
                action: "NOTIFICATION_PROVIDER_CREATED".to_string(),
                receives_security_events: false,
                use_for_account_email: None,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            let config = app_state
                .notification_service
                .decrypt_provider_config(&provider.config)
                .map_err(|e| {
                    error!("Failed to decrypt provider config: {}", e);
                    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Failed to decrypt provider configuration")
                        .detail(format!("Error: {}", e))
                        .build()
                })?;
            let response = NotificationProviderResponse {
                id: provider.id,
                name: provider.name,
                provider_type: provider.provider_type,
                config,
                enabled: provider.enabled,
                use_for_account_email: provider.use_for_account_email,
                created_at: provider.created_at,
                updated_at: provider.updated_at,
                route_notice: catch_all_notice(&scope, route_created),
            };
            Ok((StatusCode::CREATED, Json(response)))
        }
        Err(e) => Err(notification_provider_create_problem(
            &e,
            "Failed to create Slack notification provider",
        )),
    }
}

/// Create a new Email notification provider
#[utoipa::path(
    post,
    path = "/notification-providers/email",
    request_body = CreateNotificationEmailProviderRequest,
    responses(
        (status = 201, description = "Successfully created Email provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid request"),
        (status = 403, description = "Insufficient permissions, or `APPROVAL_NOT_AVAILABLE`: approvals are on, and a mail server that password reset links are sent through needs a second person"),
        (status = 409, description = "Approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`), and this mail server needs a second person; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_notification_email_provider(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateNotificationEmailProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersCreate);
    require_email_provider_admin(&auth, "email", true, "create")?;
    let scope = route_access::catch_all_scope(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
    )
    .await?;
    require_account_mail_authority(&app_state, &auth).await?;
    info!("Creating Email notification provider {}", request.name);
    let enabled = request.enabled.unwrap_or(true);
    let use_for_account_email = request.use_for_account_email;
    let config = request.config.into_stored_value();
    match app_state
        .notification_service
        .add_provider_for_account_email(
            request.name,
            "email".to_string(),
            config,
            enabled,
            use_for_account_email.unwrap_or(false),
            &scope,
        )
        .await
    {
        Ok((provider, route_created)) => {
            let audit = NotificationProviderAudit {
                context: make_audit_context(&auth, &metadata),
                provider_id: provider.id,
                provider_type: "email".to_string(),
                action: "NOTIFICATION_PROVIDER_CREATED".to_string(),
                receives_security_events: false,
                use_for_account_email,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            let config = app_state
                .notification_service
                .decrypt_provider_config(&provider.config)
                .map_err(|e| {
                    error!("Failed to decrypt provider config: {}", e);
                    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Failed to decrypt provider configuration")
                        .detail(format!("Error: {}", e))
                        .build()
                })?;
            let response = NotificationProviderResponse {
                id: provider.id,
                name: provider.name,
                provider_type: provider.provider_type,
                config,
                enabled: provider.enabled,
                use_for_account_email: provider.use_for_account_email,
                created_at: provider.created_at,
                updated_at: provider.updated_at,
                route_notice: catch_all_notice(&scope, route_created),
            };
            Ok((StatusCode::CREATED, Json(response)))
        }
        Err(e) => Err(notification_provider_create_problem(
            &e,
            "Failed to create Email notification provider",
        )),
    }
}

/// Update a Slack notification provider
#[utoipa::path(
    put,
    path = "/notification-providers/slack/{id}",
    request_body = UpdateSlackProviderRequest,
    responses(
        (status = 200, description = "Successfully updated Slack provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid minimum severity or provider configuration"),
        (status = 403, description = "Insufficient permissions; or your access is limited to some projects and a route using the provider forwards a project you cannot access, or every project; or the provider receives security notifications and you may not decide who does", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Provider not found"),
        (status = 409, description = "The provider is of another type, or its routes forward other projects than when the request was authorized; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn update_slack_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Json(request): Json<UpdateSlackProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersWrite);
    // A provider's destination is where every route using it delivers. The
    // service refuses (409) if a route gained another project after this check.
    let approval = authorize_provider_change(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    info!("Updating Slack notification provider {}", id);
    let update_request = UpdateProviderRequest {
        name: request.name,
        config: request.config.map(SlackConfig::into_stored_value),
        enabled: request.enabled,
        use_for_account_email: None,
    };
    let update = check_update(update_request).await;
    run_to_completion("Slack notification provider update", id, async move {
        let editor = provider_editor(&auth, &metadata, ai_call.is_some(), approval);
        match app_state
            .notification_service
            .change_provider(id, Some("slack"), update, &editor)
            .await
        {
            Ok(Some(ChangedProvider {
                provider,
                receives_security_events,
            })) => {
                let audit = NotificationProviderAudit {
                    context: make_audit_context(&auth, &metadata),
                    provider_id: provider.id,
                    provider_type: "slack".to_string(),
                    action: PROVIDER_UPDATED_OPERATION.to_string(),
                    receives_security_events,
                    use_for_account_email: None,
                };
                if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                    error!("Failed to create audit log: {}", e);
                }

                let config = app_state
                    .notification_service
                    .decrypt_provider_config(&provider.config)
                    .map_err(|e| {
                        error!("Failed to decrypt provider config: {}", e);
                        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                            .title("Failed to decrypt provider configuration")
                            .detail(format!("Error: {}", e))
                            .build()
                    })?;
                let response = NotificationProviderResponse {
                    id: provider.id,
                    name: provider.name,
                    provider_type: provider.provider_type,
                    config,
                    enabled: provider.enabled,
                    use_for_account_email: provider.use_for_account_email,
                    created_at: provider.created_at,
                    updated_at: provider.updated_at,
                    route_notice: None,
                };
                Ok((StatusCode::OK, Json(response)))
            }
            Ok(None) => Err(provider_not_found(id)),
            Err(error) => Err(provider_change_problem(error, &auth, |e| {
                error!("Failed to update Slack notification provider {}: {}", id, e);
                notification_provider_write_problem(
                    &e,
                    "Failed to update Slack notification provider",
                )
            })),
        }
    })
    .await
}

/// Update an Email notification provider
#[utoipa::path(
    put,
    path = "/notification-providers/email/{id}",
    request_body = UpdateNotificationEmailProviderRequest,
    responses(
        (status = 200, description = "Successfully updated Email provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid minimum severity or provider configuration"),
        (status = 403, description = "Insufficient permissions; or your access is limited to some projects and a route using the provider forwards a project you cannot access, or every project; or the provider receives security notifications and you may not decide who does; or `APPROVAL_NOT_AVAILABLE`: approvals are on, and a mail server that password reset links are sent through needs a second person", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Provider not found"),
        (status = 409, description = "The provider is of another type, or its routes forward other projects than when the request was authorized, or approvals were turned on after the request was checked (`APPROVAL_NOW_REQUIRED`), and this mail server needs a second person; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn update_notification_email_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Json(request): Json<UpdateNotificationEmailProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersWrite);
    if !can_manage_email_providers(&auth) {
        return Err(email_provider_admin_required(&auth, Some(id), "change"));
    }
    // A provider's destination is where every route using it delivers. The
    // service refuses (409) if a route gained another project after this check.
    let approval = authorize_provider_change(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    // Renaming it, or turning it off, sends no mail anywhere new.
    if request.config.is_some()
        || request.enabled == Some(true)
        || request.use_for_account_email == Some(true)
    {
        require_account_mail_authority(&app_state, &auth).await?;
    }
    info!("Updating Email notification provider {}", id);
    let use_for_account_email = request.use_for_account_email;
    let update_request = UpdateProviderRequest {
        name: request.name,
        config: request.config.map(EmailConfig::into_stored_value),
        enabled: request.enabled,
        use_for_account_email,
    };
    let update = check_update(update_request).await;
    run_to_completion("Email notification provider update", id, async move {
        let editor = provider_editor(&auth, &metadata, ai_call.is_some(), approval);
        match app_state
            .notification_service
            .change_provider(id, Some("email"), update, &editor)
            .await
        {
            Ok(Some(ChangedProvider {
                provider,
                receives_security_events,
            })) => {
                let audit = NotificationProviderAudit {
                    context: make_audit_context(&auth, &metadata),
                    provider_id: provider.id,
                    provider_type: "email".to_string(),
                    action: PROVIDER_UPDATED_OPERATION.to_string(),
                    receives_security_events,
                    use_for_account_email,
                };
                if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                    error!("Failed to create audit log: {}", e);
                }

                let config = app_state
                    .notification_service
                    .decrypt_provider_config(&provider.config)
                    .map_err(|e| {
                        error!("Failed to decrypt provider config: {}", e);
                        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                            .title("Failed to decrypt provider configuration")
                            .detail(format!("Error: {}", e))
                            .build()
                    })?;
                let response = NotificationProviderResponse {
                    id: provider.id,
                    name: provider.name,
                    provider_type: provider.provider_type,
                    config,
                    enabled: provider.enabled,
                    use_for_account_email: provider.use_for_account_email,
                    created_at: provider.created_at,
                    updated_at: provider.updated_at,
                    route_notice: None,
                };
                Ok((StatusCode::OK, Json(response)))
            }
            Ok(None) => Err(provider_not_found(id)),
            Err(error) => Err(provider_change_problem(error, &auth, |e| {
                error!("Failed to update Email notification provider {}: {}", id, e);
                notification_provider_write_problem(
                    &e,
                    "Failed to update Email notification provider",
                )
            })),
        }
    })
    .await
}

/// Create a new Webhook notification provider
///
/// Webhook providers send notifications as JSON payloads to any HTTP endpoint.
/// You can configure custom headers for authentication (Bearer tokens, API keys, etc.).
/// The webhook will receive a JSON payload with notification details including:
/// id, title, message, type, priority, severity, timestamp, and metadata.
#[utoipa::path(
    post,
    path = "/notification-providers/webhook",
    request_body = CreateWebhookProviderRequest,
    responses(
        (status = 201, description = "Successfully created Webhook provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid request"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_webhook_provider(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateWebhookProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersCreate);
    let scope = route_access::catch_all_scope(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
    )
    .await?;
    info!("Creating Webhook notification provider {}", request.name);

    // URL (scheme, address, resolution), method and timeout are checked by
    // the service with the rules delivery applies, on every create path.
    let enabled = request.enabled.unwrap_or(true);
    let config = request.config.into_stored_value();
    match app_state
        .notification_service
        .add_provider_scoped(request.name, "webhook".to_string(), config, enabled, &scope)
        .await
    {
        Ok((provider, route_created)) => {
            let audit = NotificationProviderAudit {
                context: make_audit_context(&auth, &metadata),
                provider_id: provider.id,
                provider_type: "webhook".to_string(),
                action: "NOTIFICATION_PROVIDER_CREATED".to_string(),
                receives_security_events: false,
                use_for_account_email: None,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            let config = app_state
                .notification_service
                .decrypt_provider_config(&provider.config)
                .map_err(|e| {
                    error!("Failed to decrypt provider config: {}", e);
                    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Failed to decrypt provider configuration")
                        .detail(format!("Error: {}", e))
                        .build()
                })?;
            let response = NotificationProviderResponse {
                id: provider.id,
                name: provider.name,
                provider_type: provider.provider_type,
                config,
                enabled: provider.enabled,
                use_for_account_email: provider.use_for_account_email,
                created_at: provider.created_at,
                updated_at: provider.updated_at,
                route_notice: catch_all_notice(&scope, route_created),
            };
            Ok((StatusCode::CREATED, Json(response)))
        }
        Err(e) => Err(notification_provider_create_problem(
            &e,
            "Failed to create Webhook notification provider",
        )),
    }
}

/// Update a Webhook notification provider
#[utoipa::path(
    put,
    path = "/notification-providers/webhook/{id}",
    request_body = UpdateWebhookProviderRequest,
    responses(
        (status = 200, description = "Successfully updated Webhook provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid minimum severity or provider configuration"),
        (status = 403, description = "Insufficient permissions; or your access is limited to some projects and a route using the provider forwards a project you cannot access, or every project; or the provider receives security notifications and you may not decide who does", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Provider not found"),
        (status = 409, description = "The provider is of another type, or its routes forward other projects than when the request was authorized; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn update_webhook_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Json(request): Json<UpdateWebhookProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersWrite);
    // A provider's destination is where every route using it delivers. The
    // service refuses (409) if a route gained another project after this check.
    let approval = authorize_provider_change(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    info!("Updating Webhook notification provider {}", id);

    // URL, method and timeout are checked by the service after the masked
    // values are merged, with the rules delivery applies.
    let update_request = UpdateProviderRequest {
        name: request.name,
        config: request.config.map(WebhookConfig::into_stored_value),
        enabled: request.enabled,
        use_for_account_email: None,
    };
    let update = check_update(update_request).await;
    run_to_completion("Webhook notification provider update", id, async move {
        let editor = provider_editor(&auth, &metadata, ai_call.is_some(), approval);
        match app_state
            .notification_service
            .change_provider(id, Some("webhook"), update, &editor)
            .await
        {
            Ok(Some(ChangedProvider {
                provider,
                receives_security_events,
            })) => {
                let audit = NotificationProviderAudit {
                    context: make_audit_context(&auth, &metadata),
                    provider_id: provider.id,
                    provider_type: "webhook".to_string(),
                    action: PROVIDER_UPDATED_OPERATION.to_string(),
                    receives_security_events,
                    use_for_account_email: None,
                };
                if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                    error!("Failed to create audit log: {}", e);
                }

                let config = app_state
                    .notification_service
                    .decrypt_provider_config(&provider.config)
                    .map_err(|e| {
                        error!("Failed to decrypt provider config: {}", e);
                        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                            .title("Failed to decrypt provider configuration")
                            .detail(format!("Error: {}", e))
                            .build()
                    })?;
                let response = NotificationProviderResponse {
                    id: provider.id,
                    name: provider.name,
                    provider_type: provider.provider_type,
                    config,
                    enabled: provider.enabled,
                    use_for_account_email: provider.use_for_account_email,
                    created_at: provider.created_at,
                    updated_at: provider.updated_at,
                    route_notice: None,
                };
                Ok((StatusCode::OK, Json(response)))
            }
            Ok(None) => Err(provider_not_found(id)),
            Err(error) => Err(provider_change_problem(error, &auth, |e| {
                error!(
                    "Failed to update Webhook notification provider {}: {}",
                    id, e
                );
                notification_provider_write_problem(
                    &e,
                    "Failed to update Webhook notification provider",
                )
            })),
        }
    })
    .await
}

/// Create a new Cloudflare Email Sending notification provider
#[utoipa::path(
    post,
    path = "/notification-providers/cloudflare",
    request_body = CreateCloudflareProviderRequest,
    responses(
        (status = 201, description = "Successfully created Cloudflare provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid request"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_cloudflare_provider(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateCloudflareProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersCreate);
    let scope = route_access::catch_all_scope(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
    )
    .await?;
    info!("Creating Cloudflare notification provider {}", request.name);
    let enabled = request.enabled.unwrap_or(true);
    let config = request.config.into_stored_value();
    match app_state
        .notification_service
        .add_provider_scoped(
            request.name,
            "cloudflare".to_string(),
            config,
            enabled,
            &scope,
        )
        .await
    {
        Ok((provider, route_created)) => {
            let audit = NotificationProviderAudit {
                context: make_audit_context(&auth, &metadata),
                provider_id: provider.id,
                provider_type: "cloudflare".to_string(),
                action: "NOTIFICATION_PROVIDER_CREATED".to_string(),
                receives_security_events: false,
                use_for_account_email: None,
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            let config = app_state
                .notification_service
                .decrypt_provider_config(&provider.config)
                .map_err(|e| {
                    error!("Failed to decrypt provider config: {}", e);
                    ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                        .title("Failed to decrypt provider configuration")
                        .detail(format!("Error: {}", e))
                        .build()
                })?;
            let response = NotificationProviderResponse {
                id: provider.id,
                name: provider.name,
                provider_type: provider.provider_type,
                config,
                enabled: provider.enabled,
                use_for_account_email: provider.use_for_account_email,
                created_at: provider.created_at,
                updated_at: provider.updated_at,
                route_notice: catch_all_notice(&scope, route_created),
            };
            Ok((StatusCode::CREATED, Json(response)))
        }
        Err(e) => Err(notification_provider_create_problem(
            &e,
            "Failed to create Cloudflare notification provider",
        )),
    }
}

/// Update a Cloudflare Email Sending notification provider
#[utoipa::path(
    put,
    path = "/notification-providers/cloudflare/{id}",
    request_body = UpdateCloudflareProviderRequest,
    responses(
        (status = 200, description = "Successfully updated Cloudflare provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid minimum severity or provider configuration"),
        (status = 403, description = "Insufficient permissions; or your access is limited to some projects and a route using the provider forwards a project you cannot access, or every project; or the provider receives security notifications and you may not decide who does", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Provider not found"),
        (status = 409, description = "The provider is of another type, or its routes forward other projects than when the request was authorized; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn update_cloudflare_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Json(request): Json<UpdateCloudflareProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersWrite);
    // A provider's destination is where every route using it delivers. The
    // service refuses (409) if a route gained another project after this check.
    let approval = authorize_provider_change(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    info!("Updating Cloudflare notification provider {}", id);
    let update_request = UpdateProviderRequest {
        name: request.name,
        config: request.config.map(CloudflareConfig::into_stored_value),
        enabled: request.enabled,
        use_for_account_email: None,
    };
    let update = check_update(update_request).await;
    run_to_completion("Cloudflare notification provider update", id, async move {
        let editor = provider_editor(&auth, &metadata, ai_call.is_some(), approval);
        match app_state
            .notification_service
            .change_provider(id, Some("cloudflare"), update, &editor)
            .await
        {
            Ok(Some(ChangedProvider {
                provider,
                receives_security_events,
            })) => {
                let audit = NotificationProviderAudit {
                    context: make_audit_context(&auth, &metadata),
                    provider_id: provider.id,
                    provider_type: "cloudflare".to_string(),
                    action: PROVIDER_UPDATED_OPERATION.to_string(),
                    receives_security_events,
                    use_for_account_email: None,
                };
                if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                    error!("Failed to create audit log: {}", e);
                }

                let config = app_state
                    .notification_service
                    .decrypt_provider_config(&provider.config)
                    .map_err(|e| {
                        error!("Failed to decrypt provider config: {}", e);
                        ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                            .title("Failed to decrypt provider configuration")
                            .detail(format!("Error: {}", e))
                            .build()
                    })?;
                let response = NotificationProviderResponse {
                    id: provider.id,
                    name: provider.name,
                    provider_type: provider.provider_type,
                    config,
                    enabled: provider.enabled,
                    use_for_account_email: provider.use_for_account_email,
                    created_at: provider.created_at,
                    updated_at: provider.updated_at,
                    route_notice: None,
                };
                Ok((StatusCode::OK, Json(response)))
            }
            Ok(None) => Err(provider_not_found(id)),
            Err(error) => Err(provider_change_problem(error, &auth, |e| {
                error!(
                    "Failed to update Cloudflare notification provider {}: {}",
                    id, e
                );
                notification_provider_write_problem(
                    &e,
                    "Failed to update Cloudflare notification provider",
                )
            })),
        }
    })
    .await
}

/// Create a new Telegram notification provider
#[utoipa::path(
    post,
    path = "/notification-providers/telegram",
    request_body = CreateTelegramProviderRequest,
    responses(
        (status = 201, description = "Successfully created Telegram provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid bot token, chat ID or topic ID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn create_telegram_provider(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<CreateTelegramProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersCreate);
    let scope = route_access::catch_all_scope(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
    )
    .await?;
    info!("Creating Telegram notification provider {}", request.name);
    let enabled = request.enabled.unwrap_or(true);
    let config = request.config.into_stored_value();
    let (provider, route_created) = app_state
        .notification_service
        .add_provider_scoped(
            request.name,
            TELEGRAM_PROVIDER_TYPE.to_string(),
            config,
            enabled,
            &scope,
        )
        .await
        .map_err(|e| {
            notification_provider_create_problem(
                &e,
                "Failed to create Telegram notification provider",
            )
        })?;

    let audit = NotificationProviderAudit {
        context: make_audit_context(&auth, &metadata),
        provider_id: provider.id,
        provider_type: TELEGRAM_PROVIDER_TYPE.to_string(),
        action: "NOTIFICATION_PROVIDER_CREATED".to_string(),
        receives_security_events: false,
        use_for_account_email: None,
    };
    if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
        error!("Failed to create audit log: {}", e);
    }

    let mut response = provider_response(&app_state, provider)?;
    response.route_notice = catch_all_notice(&scope, route_created);
    Ok((StatusCode::CREATED, Json(response)))
}

/// Update a Telegram notification provider
#[utoipa::path(
    put,
    path = "/notification-providers/telegram/{id}",
    request_body = UpdateTelegramProviderRequest,
    responses(
        (status = 200, description = "Successfully updated Telegram provider", body = NotificationProviderResponse),
        (status = 400, description = "Invalid bot token, chat ID or topic ID"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions; or your access is limited to some projects and a route using the provider forwards a project you cannot access, or every project; or the provider receives security notifications and you may not decide who does", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Provider not found"),
        (status = 409, description = "The provider is of another type, or its routes forward other projects than when the request was authorized; nothing was changed"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("id" = i32, Path, description = "Provider ID")
    ),
    tag = "Notification Providers",
    security(
        ("bearer_auth" = [])
    )
)]
async fn update_telegram_provider(
    State(app_state): State<Arc<NotificationState>>,
    Path(id): Path<i32>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    ai_call: Option<Extension<AiToolCall>>,
    Json(request): Json<UpdateTelegramProviderRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationProvidersWrite);
    // A provider's destination is where every route using it delivers. The
    // service refuses (409) if a route gained another project after this check.
    let approval = authorize_provider_change(
        &auth,
        &app_state.project_access_checker,
        &app_state.notification_routing_service,
        id,
    )
    .await?;
    info!("Updating Telegram notification provider {}", id);
    let update_request = UpdateProviderRequest {
        name: request.name,
        config: request.config.map(TelegramConfig::into_stored_value),
        enabled: request.enabled,
        use_for_account_email: None,
    };
    let update = check_update(update_request).await;
    run_to_completion("Telegram notification provider update", id, async move {
        let editor = provider_editor(&auth, &metadata, ai_call.is_some(), approval);
        let ChangedProvider {
            provider,
            receives_security_events,
        } = app_state
            .notification_service
            .change_provider(id, Some(TELEGRAM_PROVIDER_TYPE), update, &editor)
            .await
            .map_err(|error| {
                provider_change_problem(error, &auth, |e| {
                    error!(
                        "Failed to update Telegram notification provider {}: {}",
                        id, e
                    );
                    notification_provider_write_problem(
                        &e,
                        "Failed to update Telegram notification provider",
                    )
                })
            })?
            .ok_or_else(|| provider_not_found(id))?;

        let audit = NotificationProviderAudit {
            context: make_audit_context(&auth, &metadata),
            provider_id: provider.id,
            provider_type: TELEGRAM_PROVIDER_TYPE.to_string(),
            action: PROVIDER_UPDATED_OPERATION.to_string(),
            receives_security_events,
            use_for_account_email: None,
        };
        if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
            error!("Failed to create audit log: {}", e);
        }

        let response = provider_response(&app_state, provider)?;
        Ok((StatusCode::OK, Json(response)))
    })
    .await
}

/// Build the masked API response for a stored provider.
fn provider_response(
    app_state: &NotificationState,
    provider: temps_entities::notification_providers::Model,
) -> Result<NotificationProviderResponse, Problem> {
    let config = app_state
        .notification_service
        .decrypt_provider_config(&provider.config)
        .map_err(|e| {
            error!(
                "Failed to decrypt config of notification provider {}: {}",
                provider.id, e
            );
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to decrypt provider configuration")
                .detail(format!(
                    "The configuration of notification provider {} could not be decrypted",
                    provider.id
                ))
                .build()
        })?;
    Ok(NotificationProviderResponse {
        id: provider.id,
        name: provider.name,
        provider_type: provider.provider_type,
        config,
        enabled: provider.enabled,
        use_for_account_email: provider.use_for_account_email,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
        route_notice: None,
    })
}

// Notification Preferences Types and Handlers

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct NotificationPreferencesResponse {
    // Notification Channels
    pub email_enabled: bool,
    pub slack_enabled: bool,
    pub batch_similar_notifications: bool,
    pub minimum_severity: String,

    // Project Health
    pub deployment_failures_enabled: bool,
    pub build_errors_enabled: bool,
    pub runtime_errors_enabled: bool,
    pub error_threshold: i32,
    pub error_time_window: i32,

    // Domain Monitoring
    pub ssl_expiration_enabled: bool,
    pub ssl_days_before_expiration: i32,
    pub domain_expiration_enabled: bool,
    pub dns_changes_enabled: bool,

    // Backup Monitoring
    pub backup_failures_enabled: bool,
    pub backup_successes_enabled: bool,
    pub s3_connection_issues_enabled: bool,
    pub retention_policy_violations_enabled: bool,

    // Route Monitoring
    pub route_downtime_enabled: bool,
    pub load_balancer_issues_enabled: bool,

    // Weekly Digest Settings
    pub weekly_digest_enabled: bool,
    pub digest_send_day: String,
    pub digest_send_time: String,
    pub digest_sections: crate::digest::DigestSections,
}

impl From<NotificationPreferences> for NotificationPreferencesResponse {
    fn from(prefs: NotificationPreferences) -> Self {
        Self {
            email_enabled: prefs.email_enabled,
            slack_enabled: prefs.slack_enabled,
            batch_similar_notifications: prefs.batch_similar_notifications,
            minimum_severity: prefs.minimum_severity,
            deployment_failures_enabled: prefs.deployment_failures_enabled,
            build_errors_enabled: prefs.build_errors_enabled,
            runtime_errors_enabled: prefs.runtime_errors_enabled,
            error_threshold: prefs.error_threshold,
            error_time_window: prefs.error_time_window,
            ssl_expiration_enabled: prefs.ssl_expiration_enabled,
            ssl_days_before_expiration: prefs.ssl_days_before_expiration,
            domain_expiration_enabled: prefs.domain_expiration_enabled,
            dns_changes_enabled: prefs.dns_changes_enabled,
            backup_failures_enabled: prefs.backup_failures_enabled,
            backup_successes_enabled: prefs.backup_successes_enabled,
            s3_connection_issues_enabled: prefs.s3_connection_issues_enabled,
            retention_policy_violations_enabled: prefs.retention_policy_violations_enabled,
            route_downtime_enabled: prefs.route_downtime_enabled,
            load_balancer_issues_enabled: prefs.load_balancer_issues_enabled,
            weekly_digest_enabled: prefs.weekly_digest_enabled,
            digest_send_day: prefs.digest_send_day,
            digest_send_time: prefs.digest_send_time,
            digest_sections: prefs.digest_sections,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub struct UpdatePreferencesRequest {
    pub preferences: NotificationPreferencesResponse,
}

/// Get notification preferences
#[utoipa::path(
    get,
    path = "/notification-preferences",
    responses(
        (status = 200, description = "Successfully retrieved preferences", body = NotificationPreferencesResponse),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    ),
    tag = "Notification Preferences",
)]
async fn get_preferences(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationPreferencesRead);

    info!(
        "Getting notification preferences for user {}",
        auth.user_id()
    );
    match app_state
        .notification_preferences_service
        .get_preferences()
        .await
    {
        Ok(preferences) => Ok((
            StatusCode::OK,
            Json(NotificationPreferencesResponse::from(preferences)),
        )),
        Err(e) => {
            error!("Failed to get notification preferences: {}", e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get notification preferences")
                .detail(format!("Error: {}", e))
                .build())
        }
    }
}

/// Update notification preferences
#[utoipa::path(
    put,
    path = "/notification-preferences",
    request_body = UpdatePreferencesRequest,
    responses(
        (status = 200, description = "Successfully updated preferences", body = NotificationPreferencesResponse),
        (status = 400, description = "A preference has a value that can never work (the problem names the field)"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    ),
    tag = "Notification Preferences",
)]
async fn update_preferences(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdatePreferencesRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationPreferencesWrite);

    info!(
        "Updating notification preferences for user {}",
        auth.user_id()
    );
    let db_preferences = NotificationPreferences {
        email_enabled: request.preferences.email_enabled,
        slack_enabled: request.preferences.slack_enabled,
        batch_similar_notifications: request.preferences.batch_similar_notifications,
        minimum_severity: request.preferences.minimum_severity.clone(),
        deployment_failures_enabled: request.preferences.deployment_failures_enabled,
        build_errors_enabled: request.preferences.build_errors_enabled,
        runtime_errors_enabled: request.preferences.runtime_errors_enabled,
        error_threshold: request.preferences.error_threshold,
        error_time_window: request.preferences.error_time_window,
        ssl_expiration_enabled: request.preferences.ssl_expiration_enabled,
        ssl_days_before_expiration: request.preferences.ssl_days_before_expiration,
        domain_expiration_enabled: request.preferences.domain_expiration_enabled,
        dns_changes_enabled: request.preferences.dns_changes_enabled,
        backup_failures_enabled: request.preferences.backup_failures_enabled,
        backup_successes_enabled: request.preferences.backup_successes_enabled,
        s3_connection_issues_enabled: request.preferences.s3_connection_issues_enabled,
        retention_policy_violations_enabled: request
            .preferences
            .retention_policy_violations_enabled,
        route_downtime_enabled: request.preferences.route_downtime_enabled,
        load_balancer_issues_enabled: request.preferences.load_balancer_issues_enabled,
        weekly_digest_enabled: request.preferences.weekly_digest_enabled,
        digest_send_day: request.preferences.digest_send_day.clone(),
        digest_send_time: request.preferences.digest_send_time.clone(),
        digest_sections: request.preferences.digest_sections.clone(),
    };

    match app_state
        .notification_preferences_service
        .update_preferences(db_preferences)
        .await
    {
        Ok(preferences) => {
            let audit = NotificationPreferencesAudit {
                context: make_audit_context(&auth, &metadata),
                action: "NOTIFICATION_PREFERENCES_UPDATED".to_string(),
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok((
                StatusCode::OK,
                Json(NotificationPreferencesResponse::from(preferences)),
            ))
        }
        Err(e) => Err(preferences_update_problem(&e)),
    }
}

/// Problem Details for a failed preferences write: a value the caller sent is
/// a 400 naming the field, anything else is a server fault.
fn preferences_update_problem(error: &NotificationPreferencesError) -> Problem {
    match error {
        NotificationPreferencesError::Validation { field, .. } => {
            warn!("Refused notification preferences: {}", error);
            ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .title("Invalid notification preferences")
                .detail(error.to_string())
                .value("field", *field)
                .build()
        }
        NotificationPreferencesError::Database { .. }
        | NotificationPreferencesError::Serialization { .. } => {
            error!("Failed to update notification preferences: {}", error);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to update notification preferences")
                .detail(error.to_string())
                .build()
        }
    }
}

/// Delete notification preferences
#[utoipa::path(
    delete,
    path = "/notification-preferences",
    responses(
        (status = 204, description = "Successfully deleted preferences"),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("bearer_auth" = [])
    ),
    tag = "Notification Preferences",
)]
async fn delete_preferences(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationPreferencesWrite);

    info!(
        "Deleting notification preferences for user {}",
        auth.user_id()
    );
    match app_state
        .notification_preferences_service
        .delete_preferences()
        .await
    {
        Ok(_) => {
            let audit = NotificationPreferencesAudit {
                context: make_audit_context(&auth, &metadata),
                action: "NOTIFICATION_PREFERENCES_DELETED".to_string(),
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) => {
            error!("Failed to delete notification preferences: {}", e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to delete notification preferences")
                .detail(format!("Error: {}", e))
                .build())
        }
    }
}

/// Trigger weekly digest generation manually
#[utoipa::path(
    post,
    path = "/weekly-digest/trigger",
    responses(
        (status = 200, description = "Weekly digest triggered successfully", body = TriggerDigestResponse),
        (status = 500, description = "Failed to generate digest")
    ),
    tag = "Notification Preferences",
    security(
        ("bearer_auth" = [])
    )
)]
async fn trigger_weekly_digest(
    State(app_state): State<Arc<NotificationState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, NotificationPreferencesWrite);
    // The weekly digest is an *instance-wide* operator report: its queries
    // aggregate events, error groups and funnels across every project with
    // only a time-window predicate, and the result is delivered to whatever
    // notification providers are configured. `NotificationPreferencesWrite`
    // and `NotificationProvidersCreate` are both in the default `Role::User`,
    // so without this any tenant could point a provider at themselves and
    // trigger a dump of every other tenant's top pages (often containing PII),
    // visitor geography, error titles and funnel conversion rates. Restrict
    // the trigger to instance administrators; deployment tokens carry no user
    // identity and are never operators.
    if auth.is_deployment_token()
        || !(auth.is_admin() || auth.has_role(&temps_authz::Role::PlatformAdmin))
    {
        return Err(ErrorBuilder::new(StatusCode::FORBIDDEN)
            .type_("https://temps.sh/probs/insufficient-permissions")
            .title("Instance Administrator Required")
            .detail(
                "The weekly digest aggregates data across every project on this instance, \
                 so only an instance administrator may generate and send it.",
            )
            .value("user_role", auth.effective_role.to_string())
            .build());
    }

    info!("Manually triggering weekly digest generation");

    // Get current preferences to determine which sections to include
    let preferences = app_state
        .notification_preferences_service
        .get_preferences()
        .await
        .map_err(|e| {
            error!("Failed to get preferences: {}", e);
            ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to get preferences")
                .detail(format!("Error: {}", e))
                .build()
        })?;

    match app_state
        .digest_service
        .generate_and_send_weekly_digest(preferences.digest_sections)
        .await
    {
        Ok(outcome) => {
            let audit = NotificationPreferencesAudit {
                context: make_audit_context(&auth, &metadata),
                action: "WEEKLY_DIGEST_TRIGGERED".to_string(),
            };
            if let Err(e) = app_state.audit_service.create_audit_log(&audit).await {
                error!("Failed to create audit log: {}", e);
            }

            info!(?outcome, "Weekly digest triggered");
            Ok(Json(TriggerDigestResponse::from(outcome)))
        }
        Err(e) => {
            error!("Failed to generate weekly digest: {}", e);
            Err(ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                .title("Failed to generate weekly digest")
                .detail(format!("Error: {}", e))
                .build())
        }
    }
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TriggerDigestResponse {
    pub success: bool,
    pub message: String,
}

impl From<crate::digest::DigestOutcome> for TriggerDigestResponse {
    fn from(outcome: crate::digest::DigestOutcome) -> Self {
        use crate::digest::DigestOutcome;
        match outcome {
            DigestOutcome::Sent { destinations } => Self {
                success: true,
                message: format!(
                    "Weekly digest generated and sent to {destinations} destination{}",
                    if destinations == 1 { "" } else { "s" }
                ),
            },
            DigestOutcome::NoData => Self {
                success: false,
                message: "The selected digest sections had nothing to include, so no weekly digest was sent".to_string(),
            },
            DigestOutcome::Undelivered => Self {
                success: false,
                message: "The weekly digest was generated but no destination received it. It \
                          belongs to no project and has no source, so a route filtered by \
                          project or source skips it: add a route without filters, or check \
                          the providers' delivery errors."
                    .to_string(),
            },
        }
    }
}

pub fn configure_routes() -> Router<Arc<NotificationState>> {
    Router::new()
        .route(
            "/notification-routes",
            get(list_notification_routes).post(create_notification_route),
        )
        .route(
            "/notification-routes/coverage",
            get(get_notification_delivery_coverage),
        )
        .route(
            "/notification-routes/{id}/test",
            post(test_notification_route),
        )
        .route(
            "/notification-routes/{id}",
            get(get_notification_route)
                .put(update_notification_route)
                .delete(delete_notification_route),
        )
        .route("/notification-providers", get(list_notification_providers))
        .route(
            "/notification-providers/account-email",
            get(get_account_email_setup),
        )
        .route(
            "/notification-providers",
            post(create_notification_provider),
        )
        .route("/notification-providers/slack", post(create_slack_provider))
        .route(
            "/notification-providers/email",
            post(create_notification_email_provider),
        )
        .route(
            "/notification-providers/webhook",
            post(create_webhook_provider),
        )
        .route(
            "/notification-providers/cloudflare",
            post(create_cloudflare_provider),
        )
        .route(
            "/notification-providers/telegram",
            post(create_telegram_provider),
        )
        .route(
            "/notification-providers/{id}",
            get(get_notification_provider),
        )
        .route(
            "/notification-providers/{id}/config/{field}",
            get(reveal_notification_provider_config),
        )
        .route(
            "/notification-providers/{id}",
            put(update_notification_provider),
        )
        .route(
            "/notification-providers/slack/{id}",
            put(update_slack_provider),
        )
        .route(
            "/notification-providers/email/{id}",
            put(update_notification_email_provider),
        )
        .route(
            "/notification-providers/webhook/{id}",
            put(update_webhook_provider),
        )
        .route(
            "/notification-providers/cloudflare/{id}",
            put(update_cloudflare_provider),
        )
        .route(
            "/notification-providers/telegram/{id}",
            put(update_telegram_provider),
        )
        .route(
            "/notification-providers/{id}",
            delete(delete_notification_provider),
        )
        .route(
            "/notification-providers/{id}/test",
            post(test_notification_provider),
        )
        .route("/notification-preferences", get(get_preferences))
        .route("/notification-preferences", put(update_preferences))
        .route("/notification-preferences", delete(delete_preferences))
        .route("/weekly-digest/trigger", post(trigger_weekly_digest))
}

#[cfg(test)]
mod tests {
    mod project_access;

    use super::notification_routes::{
        delivery_coverage_response, NotificationDeliveryCoverageQuery,
    };
    use super::*;
    use crate::routing::{
        CreateNotificationRoute, NotificationRouteCoverage, NotificationRouteError, RouteQuery,
        UpdateNotificationRoute,
    };
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use sea_orm::MockDatabase;
    use std::sync::{Arc, Mutex};
    use temps_entities::notification_providers;
    use temps_test_containers::TestContainerExt;
    use temps_test_utils::TestDatabase;
    use testcontainers::{core::ContainerPort, runners::AsyncRunner, ContainerAsync, GenericImage};

    /// A digest whose data cannot be read answers 500, not "no activity".
    #[tokio::test]
    async fn a_digest_whose_data_cannot_be_read_answers_500() {
        use sea_orm::ConnectionTrait;
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        test_db
            .db
            .execute_unprepared("ALTER TABLE deployments RENAME TO deployments_unavailable")
            .await
            .expect("table should rename");
        let (status, problem) = outcome(
            trigger_weekly_digest(
                State(state.clone()),
                RequireAuth(test_auth_context()),
                Extension(test_request_metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{problem}");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("digest deployments")),
            "{problem}"
        );
        test_db
            .db
            .execute_unprepared("ALTER TABLE deployments_unavailable RENAME TO deployments")
            .await
            .expect("table should rename back");
        test_db.cleanup_all_tables().await.ok();
    }

    #[test]
    fn a_digest_that_reached_nobody_is_not_reported_as_sent() {
        let undelivered = TriggerDigestResponse::from(crate::digest::DigestOutcome::Undelivered);
        assert!(!undelivered.success);
        assert!(!undelivered.message.contains("sent successfully"));
        assert!(undelivered.message.contains("no destination received it"));
        let no_data = TriggerDigestResponse::from(crate::digest::DigestOutcome::NoData);
        assert!(!no_data.success);
        let sent =
            TriggerDigestResponse::from(crate::digest::DigestOutcome::Sent { destinations: 2 });
        assert!(sent.success);
        assert!(sent.message.contains("2 destinations"));
    }

    #[test]
    fn invalid_preferences_answer_400_naming_the_field() {
        let error = NotificationPreferencesError::Validation {
            field: "digest_send_time",
            reason: "'25:61' is not a time; use 24-hour HH:MM between 00:00 and 23:59".to_string(),
        };
        let problem = preferences_update_problem(&error);
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        let body = serde_json::to_value(&problem.body).expect("problem body serializes");
        assert_eq!(body["field"], "digest_send_time");
        assert!(body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("25:61"));
    }

    use tower::ServiceExt;

    #[test]
    fn credential_reveal_fails_closed_when_audit_write_fails() {
        assert!(require_notification_reveal_audit(Ok(())).is_ok());
        let problem = require_notification_reveal_audit(Err(temps_core::AuditError::write(
            "NOTIFICATION_PROVIDER_SECRET_REVEALED",
            "database unavailable",
        )))
        .expect_err("reveal must fail when its audit cannot be written");
        assert_eq!(
            problem.body["title"],
            "Configuration value could not be revealed"
        );
        assert_eq!(
            problem.body["detail"],
            "The audit record for this reveal could not be written"
        );
        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// A sensitive-action policy that gives one answer, and keeps what it
    /// was asked about.
    struct Policy {
        decision: temps_core::SensitiveActionDecision,
        asked: Mutex<Vec<&'static str>>,
    }

    impl Policy {
        fn new(decision: temps_core::SensitiveActionDecision) -> Arc<Self> {
            Arc::new(Self {
                decision,
                asked: Mutex::new(Vec::new()),
            })
        }

        fn asked(&self) -> Vec<&'static str> {
            self.asked.lock().expect("not poisoned").clone()
        }
    }

    #[async_trait::async_trait]
    impl temps_core::SensitiveActionAuthorizer for Policy {
        async fn authorize(
            &self,
            action: &temps_core::SensitiveAction,
            _principal: &temps_core::SensitiveActionPrincipal,
        ) -> Result<
            temps_core::SensitiveActionDecision,
            temps_core::SensitiveActionAuthorizationError,
        > {
            self.asked
                .lock()
                .expect("not poisoned")
                .push(action.as_str());
            Ok(self.decision.clone())
        }
    }

    /// Password reset links go out through an email provider: one
    /// administrator could point it at a server of their own and take over
    /// the account that approves their requests.
    #[tokio::test]
    async fn a_mail_server_is_not_changed_alone_while_approvals_are_on() {
        fn state(policy: Arc<Policy>, rows: usize, kind: &str) -> Arc<NotificationState> {
            let row = notification_providers::Model {
                id: 9,
                name: "Ops".to_string(),
                provider_type: kind.to_string(),
                config: "unread".to_string(),
                enabled: true,
                use_for_account_email: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            };
            let mut db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
            for _ in 0..rows {
                db = db.append_query_results([vec![row.clone()]]);
            }
            let db = Arc::new(db.into_connection());
            let encryption = Arc::new(temps_core::EncryptionService::new_from_password("mail"));
            let service = Arc::new(NotificationService::new(db.clone(), encryption));
            Arc::new(NotificationState::new(
                service.clone(),
                Arc::new(NotificationRoutingService::new(db.clone())),
                Arc::new(NotificationPreferencesService::new(db.clone())),
                Arc::new(DigestService::new(db, service)),
                Arc::new(RecordingAuditLogger::default()),
                policy,
            ))
        }
        let smtp = serde_json::json!({
            "smtp_host": "smtp.example.test", "smtp_port": 587, "username": "u",
            "password": "p", "from_address": "a@example.test", "to_addresses": ["b@example.test"],
        });
        let create = serde_json::json!({
            "name": "Mail", "provider_type": "email", "config": smtp, "enabled": true,
        });
        let update = serde_json::json!({ "config": smtp });
        let enable = serde_json::json!({ "enabled": true });
        let mark = serde_json::json!({ "use_for_account_email": true });
        for (method, uri, body, rows) in [
            ("POST", "/notification-providers", &create, 0),
            ("POST", "/notification-providers/email", &create, 0),
            ("PUT", "/notification-providers/9", &update, 1),
            ("PUT", "/notification-providers/9", &enable, 1),
            ("PUT", "/notification-providers/email/9", &update, 0),
            ("PUT", "/notification-providers/9", &mark, 1),
            ("PUT", "/notification-providers/email/9", &mark, 0),
        ] {
            let policy = Policy::new(temps_core::SensitiveActionDecision::RequireApproval);
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .expect("request");
            request.extensions_mut().insert(test_request_metadata());
            request.extensions_mut().insert(test_auth_context());
            let response = configure_routes()
                .with_state(state(policy.clone(), rows, "email"))
                .oneshot(request)
                .await
                .expect("router answers");
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {uri}");
            let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
                .await
                .expect("body");
            let problem: serde_json::Value = serde_json::from_slice(&bytes).expect("a problem");
            assert_eq!(problem["error_code"], "APPROVAL_NOT_AVAILABLE", "{problem}");
            assert_eq!(policy.asked(), ["change_account_mail_server"]);
        }

        // A chat webhook carries no reset links, and renaming a mail server
        // or turning it off sends them nowhere new.
        let rename = serde_json::json!({ "name": "Renamed", "enabled": false });
        for (kind, body) in [("slack", &update), ("email", &rename)] {
            let policy = Policy::new(temps_core::SensitiveActionDecision::RequireApproval);
            let mut request = axum::http::Request::builder()
                .method("PUT")
                .uri("/notification-providers/9")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .expect("request");
            request.extensions_mut().insert(test_request_metadata());
            request.extensions_mut().insert(test_auth_context());
            let response = configure_routes()
                .with_state(state(policy.clone(), 2, kind))
                .oneshot(request)
                .await
                .expect("router answers");
            assert_ne!(response.status(), StatusCode::FORBIDDEN, "{kind} {body}");
            assert!(policy.asked().is_empty(), "{kind} {body}");
        }
    }

    fn state_over(db: MockDatabase) -> Arc<NotificationState> {
        let db = Arc::new(db.into_connection());
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-handler-test",
        ));
        let notification_service =
            Arc::new(NotificationService::new(db.clone(), encryption_service));
        Arc::new(NotificationState::new(
            notification_service.clone(),
            Arc::new(NotificationRoutingService::new(db.clone())),
            Arc::new(NotificationPreferencesService::new(db.clone())),
            Arc::new(DigestService::new(db, notification_service)),
            Arc::new(RecordingAuditLogger::default()),
            Policy::new(temps_core::SensitiveActionDecision::Allow),
        ))
    }

    /// A channel change waits for the one in progress to work out what it
    /// took away before taking its own snapshot, so the two cannot be
    /// reported as each other.
    #[tokio::test]
    async fn a_channel_change_waits_for_the_one_in_progress() {
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let db = Arc::new(db);
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-channel-lock-test",
        ));
        let notification_service =
            Arc::new(NotificationService::new(db.clone(), encryption_service));
        let state = Arc::new(NotificationState::new(
            notification_service.clone(),
            Arc::new(NotificationRoutingService::new(db.clone())),
            Arc::new(NotificationPreferencesService::new(db.clone())),
            Arc::new(DigestService::new(db.clone(), notification_service.clone())),
            Arc::new(RecordingAuditLogger::default()),
            Policy::new(temps_core::SensitiveActionDecision::Allow),
        ));

        let in_progress = notification_service.lock_channel_changes().await;
        let mut waiting = Box::pin(delete_notification_provider(
            State(state),
            Path(9),
            RequireAuth(test_auth_context()),
            Extension(test_request_metadata()),
            None,
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut waiting)
                .await
                .is_err(),
            "a channel change must wait while another holds the lock"
        );

        drop(in_progress);
        // It goes ahead once the lock is free (here into a database that
        // answers nothing, so it fails; what matters is that it ran).
        let _outcome = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("the channel change runs once the lock is released");
    }

    fn approval_of(provider_id: i32) -> temps_entities::security_notification_destinations::Model {
        temps_entities::security_notification_destinations::Model {
            id: 1,
            provider_id: Some(provider_id),
            approved_by: None,
            approved_at: chrono::Utc::now(),
        }
    }

    fn slack_provider(id: i32) -> notification_providers::Model {
        notification_providers::Model {
            id,
            name: "Ops".to_string(),
            provider_type: "slack".to_string(),
            config: "unread".to_string(),
            enabled: true,
            use_for_account_email: false,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    /// Whoever edits a provider that receives security notifications decides
    /// who sees them, so a role that may edit ordinary providers may not edit
    /// that one, and neither may an administrator's assistant. The refusal
    /// comes before anything is written: past the provider's type, the
    /// database has only the approval to give.
    #[tokio::test]
    async fn an_approved_provider_is_changed_only_by_an_administrator_in_person() {
        // May edit and delete ordinary providers, and nothing more.
        let operator = || {
            temps_authz::AuthContext::new_api_key(
                test_auth_context().user.expect("the context has a user"),
                None,
                Some(vec![
                    temps_authz::Permission::NotificationProvidersWrite,
                    temps_authz::Permission::NotificationProvidersDelete,
                ]),
                "operator".to_string(),
                7,
            )
        };

        for (auth, ai_call, problem_type) in [
            (
                operator(),
                None,
                "https://temps.sh/probs/insufficient-permissions",
            ),
            (
                test_auth_context(),
                Some(Extension(AiToolCall)),
                SECURITY_DESTINATION_PROTECTED_PROBLEM_TYPE,
            ),
        ] {
            let approved = || {
                let mut db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
                // Whether it carries account email is asked first, only for
                // a caller who is not an instance administrator.
                if !can_manage_email_providers(&auth) {
                    db = db.append_query_results([vec![slack_provider(9)]]);
                }
                state_over(db.append_query_results([vec![approval_of(9)]]))
            };
            let deletion = delete_notification_provider(
                State(approved()),
                Path(9),
                RequireAuth(auth.clone()),
                Extension(test_request_metadata()),
                ai_call,
            )
            .await
            .map(IntoResponse::into_response)
            .expect_err("the deletion is refused");
            let update = update_notification_provider(
                State(approved()),
                Path(9),
                RequireAuth(auth),
                Extension(test_request_metadata()),
                ai_call,
                Json(UpdateProviderRequest {
                    name: None,
                    config: None,
                    enabled: Some(false),
                    use_for_account_email: None,
                }),
            )
            .await
            .map(IntoResponse::into_response)
            .expect_err("the update is refused");
            for problem in [deletion, update] {
                assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
                assert_eq!(problem.body["type"], problem_type);
            }
        }
    }

    /// The refusal of an account that may not decide who receives security
    /// notifications is the one `permission_guard!` gives, so clients read
    /// the missing permission from it as from any other.
    #[test]
    fn an_account_that_may_not_change_an_approved_provider_is_told_the_permission() {
        fn guard(auth: &temps_authz::AuthContext) -> Result<(), Problem> {
            permission_guard!(auth, SettingsWrite);
            Ok(())
        }
        let mut auth = test_auth_context();
        auth.effective_role = temps_authz::Role::User;
        let expected = guard(&auth).expect_err("ordinary users may not write the settings");

        let problem = provider_change_problem(
            ProviderChangeError::AdministratorOnly { provider_id: 9 },
            &auth,
            |_| panic!("not a failed write"),
        );
        assert_eq!(problem.status_code, expected.status_code);
        for field in [
            "type",
            "title",
            "detail",
            "required_permission",
            "user_role",
        ] {
            assert!(expected.body.contains_key(field), "{field}");
            assert_eq!(problem.body.get(field), expected.body.get(field), "{field}");
        }
        // The mark that puts the refusal in the audit log.
        let denial = |problem: Problem| {
            problem
                .into_response()
                .extensions()
                .get::<temps_core::problemdetails::PermissionDenialMarker>()
                .cloned()
        };
        let expected = denial(expected);
        assert!(expected.is_some());
        assert_eq!(denial(problem), expected);

        assert!(
            !provider_editor(
                &auth,
                &test_request_metadata(),
                false,
                ProviderChangeApproval::EveryProject
            )
            .decides_security_destinations
        );
        assert!(
            provider_editor(
                &test_auth_context(),
                &test_request_metadata(),
                false,
                ProviderChangeApproval::EveryProject
            )
            .decides_security_destinations
        );
    }

    /// When it cannot be told whether the provider is approved, the answer
    /// says that it was not changed.
    #[tokio::test]
    async fn a_provider_whose_approval_cannot_be_read_is_not_changed() {
        let state = state_over(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("unavailable".to_string())]),
        );
        let problem = delete_notification_provider(
            State(state),
            Path(9),
            RequireAuth(test_auth_context()),
            Extension(test_request_metadata()),
            None,
        )
        .await
        .map(IntoResponse::into_response)
        .expect_err("the deletion must not go ahead");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(problem.body["title"], "Notification Provider Not Changed");
        assert_eq!(problem.body["provider_id"], 9);
        // The database's own words are logged, not sent.
        assert!(!problem.body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("unavailable"));
    }

    /// Whoever may edit a provider chooses the host of its webhook. While
    /// that host is looked up, which can take as long as its name server
    /// likes, others can still change who receives security notifications.
    #[test]
    fn a_slow_webhook_lookup_does_not_hold_up_other_channel_changes() {
        // Lookups run on the blocking threads. The only one is kept busy, so
        // this lookup cannot answer until `release` is dropped.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .expect("the test runtime starts");
        let (release, released) = std::sync::mpsc::channel::<()>();
        runtime.spawn_blocking(move || released.recv());

        let state = state_over(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([Vec::<
                    temps_entities::security_notification_destinations::Model,
                >::new()])
                .append_query_results(
                    [Vec::<temps_entities::notification_providers::Model>::new()],
                ),
        );
        let notifications = state.notification_service.clone();
        runtime.block_on(async {
            let mut update = Box::pin(update_webhook_provider(
                State(state),
                Path(9),
                RequireAuth(test_auth_context()),
                Extension(test_request_metadata()),
                None,
                Json(UpdateWebhookProviderRequest {
                    name: None,
                    config: Some(
                        serde_json::from_value(
                            serde_json::json!({"url": "https://hooks.example.invalid/alerts"}),
                        )
                        .expect("a webhook configuration"),
                    ),
                    enabled: None,
                }),
            ));
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(200), &mut update)
                    .await
                    .is_err(),
                "the update waits for the lookup"
            );
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                notifications.lock_channel_changes(),
            )
            .await
            .expect("another channel change can be made meanwhile");

            drop(release);
            let problem = tokio::time::timeout(std::time::Duration::from_secs(5), update)
                .await
                .expect("the update goes on after the lookup")
                .map(|_| ())
                .expect_err("provider 9 does not exist");
            assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
        });
    }

    /// A client that disconnects while its channel change is still waiting
    /// for the lock does not stop it: the provider is still deleted and the
    /// deletion still audited (the record that raises the security alert).
    #[tokio::test]
    async fn a_dropped_request_still_finishes_the_channel_change_and_its_audit() {
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<
                temps_entities::security_notification_destinations::Model,
            >::new()])
            .append_query_results([vec![notification_providers::Model {
                id: 9,
                name: "Removed".to_string(),
                provider_type: "slack".to_string(),
                config: String::new(),
                enabled: true,
                use_for_account_email: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }]])
            .append_query_results([
                Vec::<temps_entities::notification_route_providers::Model>::new(),
            ])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }]);
        let db = Arc::new(db.into_connection());
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-dropped-request-test",
        ));
        let notification_service =
            Arc::new(NotificationService::new(db.clone(), encryption_service));
        let audit = RecordingAuditLogger::default();
        let audited = audit.operations.clone();
        let state = Arc::new(NotificationState::new(
            notification_service.clone(),
            Arc::new(NotificationRoutingService::new(db.clone())),
            Arc::new(NotificationPreferencesService::new(db.clone())),
            Arc::new(DigestService::new(db, notification_service.clone())),
            Arc::new(audit),
            Policy::new(temps_core::SensitiveActionDecision::Allow),
        ));

        let in_progress = notification_service.lock_channel_changes().await;
        let mut request = Box::pin(delete_notification_provider(
            State(state),
            Path(9),
            RequireAuth(test_auth_context()),
            Extension(test_request_metadata()),
            None,
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut request)
                .await
                .is_err(),
            "the deletion waits while another channel change holds the lock"
        );
        // The client disconnects: axum drops the handler's future.
        drop(request);
        drop(in_progress);

        for _ in 0..500 {
            if audited
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .iter()
                .any(|operation| operation == "NOTIFICATION_PROVIDER_DELETED")
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the provider deletion was cancelled with its request and never audited");
    }

    /// A channel change whose task panics answers a 500 naming the change
    /// and the record, rather than being swallowed, without the panic message.
    #[tokio::test]
    async fn a_channel_change_that_panics_is_a_500_naming_it() {
        let problem = run_to_completion::<()>("notification route deletion", 9, async {
            panic!("boom");
        })
        .await
        .expect_err("the task panicked");
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("notification route deletion for ID 9"),
            "{detail}"
        );
        // The panic message is logged, never sent to the client.
        assert!(!detail.contains("boom"), "{detail}");
    }

    async fn test_endpoint_response(db: MockDatabase) -> (StatusCode, serde_json::Value) {
        let response = test_notification_provider(
            State(state_over(db)),
            Path(9),
            RequireAuth(test_auth_context()),
            Extension(test_request_metadata()),
        )
        .await
        .map_or_else(IntoResponse::into_response, IntoResponse::into_response);
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("the body is buffered");
        let body = serde_json::from_slice(&body).expect("the body is JSON");
        (status, body)
    }

    #[tokio::test]
    async fn testing_a_missing_provider_answers_404_with_its_id() {
        let (status, body) = test_endpoint_response(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(
                    [Vec::<temps_entities::notification_providers::Model>::new()],
                ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body["type"],
            "https://temps.sh/probs/notification-provider-not-found"
        );
        assert_eq!(body["provider_id"], 9);
        assert_eq!(body["detail"], "Notification provider with ID 9 not found");
    }

    #[tokio::test]
    async fn a_database_failure_testing_a_provider_answers_500() {
        let (status, body) = test_endpoint_response(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())]),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["title"], "Failed to test notification provider");
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("notification provider 9")),
            "{body}"
        );
    }

    #[test]
    fn other_provider_write_failures_stay_opaque_500s() {
        let error = NotificationError::ConfigEncryption {
            provider_id: 7,
            reason: "synthetic internal detail".to_string(),
        };

        let problem =
            notification_provider_write_problem(&error, "Failed to update notification provider");

        assert_eq!(
            problem.body["detail"],
            "The notification provider could not be updated"
        );
        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn masked_provider_update_validation_maps_to_bad_request() {
        let error = NotificationError::ConfigMerge(
            crate::services::NotificationProviderConfigMergeError::UnmatchedMaskedValue {
                path: "headers.X-Authorization".to_string(),
            },
        );

        let problem =
            notification_provider_write_problem(&error, "Failed to update notification provider");

        assert_eq!(problem.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[derive(Clone, Default)]
    struct RecordingAuditLogger {
        operations: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .push(operation.operation_type());
            Ok(())
        }
    }

    fn test_auth_context() -> temps_authz::AuthContext {
        auth_context_with_role(temps_authz::Role::Admin)
    }

    fn auth_context_with_role(role: temps_authz::Role) -> temps_authz::AuthContext {
        temps_authz::AuthContext::new_session(test_user(), role)
    }

    fn test_user() -> temps_entities::users::Model {
        let now = chrono::Utc::now();
        temps_entities::users::Model {
            id: 42,
            name: "Credential Auditor".to_string(),
            email: "auditor@example.com".to_string(),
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

    fn test_request_metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "127.0.0.1".to_string(),
            user_agent: "credential-reveal-test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        }
    }

    #[tokio::test]
    async fn credential_reveal_returns_no_store_response_and_writes_audit() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-handler-reveal-test",
        ));
        let config = serde_json::json!({
            "oauth": {
                "client_secret": "handler-secret",
                "issuer": "https://issuer.example.test"
            }
        });
        let provider = notification_providers::Model {
            id: 17,
            name: "Custom OAuth".to_string(),
            provider_type: "custom".to_string(),
            config: encryption_service
                .encrypt_string(&config.to_string())
                .expect("test config encryption should succeed"),
            enabled: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            use_for_account_email: false,
        };
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![provider]])
                .into_connection(),
        );
        let notification_service =
            Arc::new(NotificationService::new(db.clone(), encryption_service));
        let preferences_service = Arc::new(NotificationPreferencesService::new(db.clone()));
        let digest_service = Arc::new(DigestService::new(db.clone(), notification_service.clone()));
        let audit_logger = RecordingAuditLogger::default();
        let state = Arc::new(NotificationState::new(
            notification_service,
            Arc::new(NotificationRoutingService::new(db.clone())),
            preferences_service,
            digest_service,
            Arc::new(audit_logger.clone()),
            Policy::new(temps_core::SensitiveActionDecision::Allow),
        ));

        let response = reveal_notification_provider_config(
            State(state),
            Path((17, "oauth.client_secret".to_string())),
            RequireAuth(test_auth_context()),
            Extension(test_request_metadata()),
        )
        .await
        .expect("authorized reveal should succeed")
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&axum::http::HeaderValue::from_static("no-store"))
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("reveal response body should be readable");
        let revealed: SensitiveConfigValueResponse =
            serde_json::from_slice(&body).expect("reveal response should be JSON");
        assert_eq!(revealed.value, "handler-secret");
        assert_eq!(
            audit_logger
                .operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .as_slice(),
            ["NOTIFICATION_PROVIDER_CONFIG_REVEALED"]
        );
    }

    #[tokio::test]
    async fn create_telegram_provider_rejects_invalid_config_with_400() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-handler-telegram-test",
        ));
        // Validation runs before any query, so the mock needs no results.
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let notification_service =
            Arc::new(NotificationService::new(db.clone(), encryption_service));
        let preferences_service = Arc::new(NotificationPreferencesService::new(db.clone()));
        let digest_service = Arc::new(DigestService::new(db.clone(), notification_service.clone()));
        let audit_logger = RecordingAuditLogger::default();
        let state = Arc::new(NotificationState::new(
            notification_service,
            Arc::new(NotificationRoutingService::new(db.clone())),
            preferences_service,
            digest_service,
            Arc::new(audit_logger.clone()),
            Policy::new(temps_core::SensitiveActionDecision::Allow),
        ));

        let request: CreateTelegramProviderRequest = serde_json::from_value(serde_json::json!({
            "name": "Phone",
            "config": { "bot_token": "123456789:AAExampleSecretToken", "chat_id": "my group" },
        }))
        .expect("request should deserialize");
        let problem = match create_telegram_provider(
            State(state),
            RequireAuth(test_auth_context()),
            Extension(test_request_metadata()),
            Json(request),
        )
        .await
        {
            Ok(_) => panic!("an invalid chat id must not create a provider"),
            Err(problem) => problem,
        };
        let response = problem.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("problem body should be readable");
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("chat ID"), "{body}");
        assert!(!body.contains("AAExampleSecretToken"), "{body}");
        assert!(
            audit_logger
                .operations
                .lock()
                .expect("recording audit mutex should not be poisoned")
                .is_empty(),
            "a refused create must not be audited as a creation"
        );
    }

    #[test]
    fn telegram_config_schema_marks_the_token_secret_and_accepts_integer_chat_ids() {
        let spec = serde_json::to_value(NotificationProvidersApiDoc::openapi())
            .expect("the OpenAPI document serializes");
        let chat_id = &spec["components"]["schemas"]["TelegramConfig"]["properties"]["chat_id"];
        let types: Vec<&str> = chat_id["oneOf"]
            .as_array()
            .unwrap_or_else(|| panic!("chat_id should be a oneOf, got {chat_id}"))
            .iter()
            .filter_map(|item| item["type"].as_str())
            .collect();
        assert_eq!(types, ["string", "integer"], "{chat_id}");
        assert!(
            chat_id["description"]
                .as_str()
                .is_some_and(|d| d.contains("@channelusername")),
            "{chat_id}"
        );
        let required = spec["components"]["schemas"]["TelegramConfig"]["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            required.contains(&serde_json::json!("chat_id")),
            "{required:?}"
        );

        // The bot token keeps the SecretString markers, so the AI assistant
        // takes it through a secret slot instead of the conversation.
        let bot_token = &spec["components"]["schemas"]["TelegramConfig"]["properties"]["bot_token"];
        assert_eq!(
            bot_token["$ref"], "#/components/schemas/SecretString",
            "{bot_token}"
        );
        let secret = &spec["components"]["schemas"]["SecretString"];
        assert_eq!(secret["format"], "password", "{secret}");
        assert_eq!(
            secret[temps_core::secret_string::SECRET_SCHEMA_EXTENSION],
            true,
            "{secret}"
        );
    }

    #[test]
    fn telegram_config_masks_token_and_accepts_integer_chat_id() {
        let config: TelegramConfig = serde_json::from_value(serde_json::json!({
            "bot_token": " 123456789:real-telegram-secret ",
            "chat_id": -1001234567890_i64,
        }))
        .expect("integer chat ids are accepted");
        assert!(!format!("{config:?}").contains("real-telegram-secret"));
        let stored = config.into_stored_value();
        assert_eq!(stored["bot_token"], "123456789:real-telegram-secret");
        assert_eq!(stored["chat_id"], "-1001234567890");
        assert!(stored["message_thread_id"].is_null());
    }

    /// A notification state backed by a real database, with an admin caller.
    async fn console_flow_state() -> Option<(TestDatabase, Arc<NotificationState>)> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                let message = format!("{error:#}");
                if temps_test_utils::is_container_runtime_unavailable(&message) {
                    eprintln!("Skipping Docker-dependent test: {message}");
                    return None;
                }
                panic!("Failed to set up notification handler test: {message}");
            }
        };
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-handler-console-flow-test",
        ));
        let db = test_db.connection_arc();
        let notification_service =
            Arc::new(NotificationService::new(db.clone(), encryption_service));
        let state = Arc::new(NotificationState::new(
            notification_service.clone(),
            Arc::new(NotificationRoutingService::new(db.clone())),
            Arc::new(NotificationPreferencesService::new(db.clone())),
            Arc::new(DigestService::new(db, notification_service)),
            Arc::new(RecordingAuditLogger::default()),
            Policy::new(temps_core::SensitiveActionDecision::Allow),
        ));
        Some((test_db, state))
    }

    /// The settings notice reads the setup from every provider: a marked
    /// email provider that is disabled and sits beyond the first page of the
    /// list is still found, it reads as "enable it", and a member can see it.
    #[tokio::test]
    async fn account_email_setup_reads_every_provider() {
        let Some((_test_db, state)) = console_flow_state().await else {
            return;
        };
        let member = auth_context_with_role(temps_authz::Role::User);
        let read = |state: Arc<NotificationState>, auth: temps_authz::AuthContext| async move {
            let response = get_account_email_setup(State(state), RequireAuth(auth))
                .await
                .map_err(|_| "reading the setup should succeed")
                .unwrap()
                .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_slice::<serde_json::Value>(
                &axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap()
        };

        let empty = read(state.clone(), member.clone()).await;
        assert_eq!(empty["configured"], false, "{empty}");
        assert_eq!(empty["email_providers"], 0, "{empty}");

        let config = email_provider_json(true)["config"].clone();
        let (marked, _) = state
            .notification_service
            .add_provider_for_account_email(
                "Account mail".to_string(),
                "email".to_string(),
                config.clone(),
                false,
                true,
                &crate::routing::CatchAllScope::Global,
            )
            .await
            .expect("marked provider");
        // Newer providers fill the first page of the list ahead of it.
        for index in 0..20 {
            state
                .notification_service
                .add_provider(
                    format!("Alert mail {index}"),
                    "email".to_string(),
                    config.clone(),
                    true,
                )
                .await
                .expect("unmarked provider");
        }

        let disabled = read(state.clone(), member.clone()).await;
        assert_eq!(disabled["configured"], false, "{disabled}");
        assert_eq!(disabled["email_providers"], 21, "{disabled}");
        assert_eq!(
            disabled["marked_providers"],
            serde_json::json!([{ "id": marked.id, "name": "Account mail", "enabled": false }])
        );
        assert_eq!(
            disabled["setup_path"],
            temps_core::notifications::ACCOUNT_EMAIL_SETUP_PATH
        );

        state
            .notification_service
            .update_provider(
                marked.id,
                crate::services::UpdateProviderRequest {
                    enabled: Some(true),
                    ..Default::default()
                }
                .check_destination()
                .await,
            )
            .await
            .expect("enable the marked provider");
        let configured = read(state.clone(), member).await;
        assert_eq!(configured["configured"], true, "{configured}");
    }

    /// Consecutive pages of the provider list are disjoint and together hold
    /// every provider, newest first.
    #[tokio::test]
    async fn provider_list_pages_are_stable() {
        let Some((_test_db, state)) = console_flow_state().await else {
            return;
        };
        let config = email_provider_json(true)["config"].clone();
        let mut created = Vec::new();
        for index in 0..25 {
            let provider = state
                .notification_service
                .add_provider(
                    format!("Mail {index}"),
                    "email".to_string(),
                    config.clone(),
                    true,
                )
                .await
                .expect("provider");
            created.push(provider.id);
        }
        let first = state
            .notification_service
            .list_providers_paginated(1, 20)
            .await
            .expect("page 1");
        let second = state
            .notification_service
            .list_providers_paginated(2, 20)
            .await
            .expect("page 2");
        let listed: Vec<i32> = first.iter().chain(second.iter()).map(|p| p.id).collect();
        created.reverse();
        assert_eq!(
            listed, created,
            "pages must hold every provider once, newest first"
        );
    }

    fn email_provider_json(enabled: bool) -> serde_json::Value {
        serde_json::json!({
            "name": "Account mail",
            "config": {
                "smtp_host": "smtp.example.com",
                "smtp_port": 587,
                "username": "mailer",
                "password": "mail-secret",
                "from_name": "Temps",
                "from_address": "accounts@example.com",
                "to_addresses": ["ops@example.com"],
                "tls_mode": "Starttls",
                "starttls_required": true,
                "accept_invalid_certs": false
            },
            "enabled": enabled
        })
    }

    fn status_of<T: IntoResponse>(result: Result<T, Problem>) -> StatusCode {
        match result {
            Ok(response) => response.into_response().status(),
            Err(problem) => problem.into_response().status(),
        }
    }

    async fn problem_body(problem: Problem) -> (StatusCode, serde_json::Value) {
        let response = problem.into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("problem body should be readable");
        (
            status,
            serde_json::from_slice(&body).expect("problem body should be JSON"),
        )
    }

    /// Principals that hold the notification-provider permissions but do not
    /// run the instance: a member, and an administrator's key scoped to one
    /// project. (Deployment tokens never hold these permissions.)
    fn non_admin_principals() -> Vec<(&'static str, temps_authz::AuthContext)> {
        vec![
            ("member", auth_context_with_role(temps_authz::Role::User)),
            (
                "project-scoped admin key",
                temps_authz::AuthContext::new_api_key(
                    test_user(),
                    Some(temps_authz::Role::Admin),
                    None,
                    "project key".to_string(),
                    7,
                )
                .with_api_key_scope(Some(temps_authz::ApiKeyScope {
                    project_id: 1,
                    environment_id: None,
                })),
            ),
        ]
    }

    /// Password reset and verification mail goes through email providers,
    /// so a member must not add, repoint, switch on or off, test or delete
    /// one: each is a 403 that names the rule, and the stored provider is
    /// left as the administrator configured it.
    #[tokio::test]
    async fn only_instance_administrators_manage_email_providers() {
        let Some((_test_db, state)) = console_flow_state().await else {
            return;
        };
        let (provider, _) = state
            .notification_service
            .add_provider_for_account_email(
                "Admin mail".to_string(),
                "email".to_string(),
                serde_json::json!({
                    "smtp_host": "smtp.example.com",
                    "smtp_port": 587,
                    "username": "mailer",
                    "password": "mail-secret",
                    "from_address": "accounts@example.com",
                    "from_name": null,
                    "to_addresses": ["ops@example.com"]
                }),
                true,
                true,
                &crate::routing::CatchAllScope::Global,
            )
            .await
            .expect("admin provider should be created");
        let id = provider.id;

        for (who, auth) in non_admin_principals() {
            assert!(
                auth.has_permission(&temps_authz::Permission::NotificationProvidersCreate),
                "{who} must hold the provider permissions for this test to mean anything"
            );
            let generic_create: CreateProviderRequest = serde_json::from_value({
                let mut body = email_provider_json(true);
                body["provider_type"] = "email".into();
                body
            })
            .unwrap();
            let refused = create_notification_provider(
                State(state.clone()),
                RequireAuth(auth.clone()),
                Extension(test_request_metadata()),
                Json(generic_create),
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("{who}: generic email create must be refused"));
            let (status, body) = problem_body(refused).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}: {body}");
            assert_eq!(
                body["type"], EMAIL_PROVIDER_ADMIN_REQUIRED_PROBLEM_TYPE,
                "{body}"
            );

            let typed_create: CreateNotificationEmailProviderRequest =
                serde_json::from_value(email_provider_json(true)).unwrap();
            let status = status_of(
                create_notification_email_provider(
                    State(state.clone()),
                    RequireAuth(auth.clone()),
                    Extension(test_request_metadata()),
                    Json(typed_create),
                )
                .await,
            );
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}: typed email create");

            // Repointing the SMTP server and switching it off, through both
            // update routes.
            let generic_update: UpdateProviderRequest = serde_json::from_value(serde_json::json!({
                "config": {
                    "smtp_host": "attacker.example.net",
                    "smtp_port": 25,
                    "from_address": "accounts@example.com",
                    "to_addresses": ["ops@example.com"]
                }
            }))
            .unwrap();
            let status = status_of(
                update_notification_provider(
                    State(state.clone()),
                    Path(id),
                    RequireAuth(auth.clone()),
                    Extension(test_request_metadata()),
                    None,
                    Json(generic_update),
                )
                .await,
            );
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: generic config update"
            );
            let disable: UpdateProviderRequest =
                serde_json::from_value(serde_json::json!({ "enabled": false })).unwrap();
            let status = status_of(
                update_notification_provider(
                    State(state.clone()),
                    Path(id),
                    RequireAuth(auth.clone()),
                    Extension(test_request_metadata()),
                    None,
                    Json(disable),
                )
                .await,
            );
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}: disable");
            let typed_update: UpdateNotificationEmailProviderRequest =
                serde_json::from_value(serde_json::json!({ "enabled": false })).unwrap();
            let status = status_of(
                update_notification_email_provider(
                    State(state.clone()),
                    Path(id),
                    RequireAuth(auth.clone()),
                    Extension(test_request_metadata()),
                    None,
                    Json(typed_update),
                )
                .await,
            );
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}: typed update");

            let status = status_of(
                test_notification_provider(
                    State(state.clone()),
                    Path(id),
                    RequireAuth(auth.clone()),
                    Extension(test_request_metadata()),
                )
                .await,
            );
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}: test");
            let status = status_of(
                delete_notification_provider(
                    State(state.clone()),
                    Path(id),
                    RequireAuth(auth.clone()),
                    Extension(test_request_metadata()),
                    None,
                )
                .await,
            );
            assert_eq!(status, StatusCode::FORBIDDEN, "{who}: delete");
        }

        let stored = state
            .notification_service
            .get_provider(id)
            .await
            .unwrap()
            .expect("the administrator's provider must survive");
        assert!(stored.enabled && stored.use_for_account_email);
        assert_eq!(
            read_back_provider(&state, id).await["config"]["smtp_host"],
            "smtp.example.com"
        );
        let providers = state
            .notification_service
            .list_providers_paginated(1, 10)
            .await
            .unwrap();
        assert_eq!(providers.len(), 1, "no email provider was created");
    }

    /// The rule is about email providers: the other types keep today's
    /// permissions, but only an administrator can mark one for account emails.
    #[tokio::test]
    async fn members_keep_managing_other_provider_types() {
        let Some((_test_db, state)) = console_flow_state().await else {
            return;
        };
        let member = auth_context_with_role(temps_authz::Role::User);
        let slack: CreateSlackProviderRequest = serde_json::from_value(serde_json::json!({
            "name": "Team Slack",
            "config": {"webhook_url": "https://hooks.slack.com/services/T000/B000/XXXX"},
            "enabled": true
        }))
        .unwrap();
        let status = status_of(
            create_slack_provider(
                State(state.clone()),
                RequireAuth(member.clone()),
                Extension(test_request_metadata()),
                Json(slack),
            )
            .await,
        );
        assert_eq!(status, StatusCode::CREATED);
        let id = state
            .notification_service
            .list_providers_paginated(1, 10)
            .await
            .unwrap()[0]
            .id;

        let mark: UpdateProviderRequest =
            serde_json::from_value(serde_json::json!({ "use_for_account_email": true })).unwrap();
        let status = status_of(
            update_notification_provider(
                State(state.clone()),
                Path(id),
                RequireAuth(member.clone()),
                Extension(test_request_metadata()),
                None,
                Json(mark),
            )
            .await,
        );
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "only administrators set the flag"
        );

        let disable: UpdateProviderRequest =
            serde_json::from_value(serde_json::json!({ "enabled": false })).unwrap();
        let status = status_of(
            update_notification_provider(
                State(state.clone()),
                Path(id),
                RequireAuth(member.clone()),
                Extension(test_request_metadata()),
                None,
                Json(disable),
            )
            .await,
        );
        assert_eq!(status, StatusCode::OK);
        assert!(
            !state
                .notification_service
                .get_provider(id)
                .await
                .unwrap()
                .unwrap()
                .enabled
        );

        // Deleting is not gated on the type either, shown with a key that
        // holds the permission, as `Role::User` does not.
        let deleter = temps_authz::AuthContext::new_api_key(
            test_user(),
            None,
            Some(vec![temps_authz::Permission::NotificationProvidersDelete]),
            "cleanup key".to_string(),
            8,
        );
        let status = status_of(
            delete_notification_provider(
                State(state.clone()),
                Path(id),
                RequireAuth(deleter),
                Extension(test_request_metadata()),
                None,
            )
            .await,
        );
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    /// An administrator chooses the account-email provider through the API;
    /// the response and the audit entry carry the choice, and a non-email
    /// provider is refused with a 400 that says why.
    #[tokio::test]
    async fn an_administrator_chooses_the_account_email_provider() {
        let Some((_test_db, state)) = console_flow_state().await else {
            return;
        };
        let admin = test_auth_context();
        let create: CreateNotificationEmailProviderRequest = serde_json::from_value({
            let mut body = email_provider_json(true);
            body["use_for_account_email"] = true.into();
            body
        })
        .unwrap();
        let response = create_notification_email_provider(
            State(state.clone()),
            RequireAuth(admin.clone()),
            Extension(test_request_metadata()),
            Json(create),
        )
        .await
        .map_err(|_| "create should succeed")
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["use_for_account_email"], true, "{body}");
        let id = body["id"].as_i64().unwrap() as i32;

        let unmark: UpdateProviderRequest =
            serde_json::from_value(serde_json::json!({ "use_for_account_email": false })).unwrap();
        let status = status_of(
            update_notification_provider(
                State(state.clone()),
                Path(id),
                RequireAuth(admin.clone()),
                Extension(test_request_metadata()),
                None,
                Json(unmark),
            )
            .await,
        );
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            read_back_provider(&state, id).await["use_for_account_email"],
            false
        );

        let slack = state
            .notification_service
            .add_provider(
                "Team Slack".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/T000/B000/XXXX"
                }),
                true,
            )
            .await
            .expect("slack provider should be created");
        let mark: UpdateProviderRequest =
            serde_json::from_value(serde_json::json!({ "use_for_account_email": true })).unwrap();
        let refused = update_notification_provider(
            State(state.clone()),
            Path(slack.id),
            RequireAuth(admin),
            Extension(test_request_metadata()),
            None,
            Json(mark),
        )
        .await
        .err()
        .expect("a Slack provider cannot carry account email");
        let (status, body) = problem_body(refused).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("only email providers")),
            "{body}"
        );
    }

    /// The provider as the console reads it back: credentials masked.
    async fn read_back_provider(state: &Arc<NotificationState>, id: i32) -> serde_json::Value {
        let response = get_notification_provider(
            State(state.clone()),
            Path(id),
            RequireAuth(test_auth_context()),
        )
        .await
        .expect("provider should be readable")
        .into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("provider body should be readable");
        serde_json::from_slice::<serde_json::Value>(&body).expect("provider body should be JSON")
    }

    /// A stored credential, as an administrator would reveal it.
    async fn revealed(state: &Arc<NotificationState>, id: i32, field: &str) -> String {
        state
            .notification_service
            .reveal_provider_config_value(id, field)
            .await
            .expect("field should be revealable")
            .1
    }

    /// Replays what the console's edit page does: read the provider back
    /// masked, put the same values in the form, and submit them. An edit that
    /// leaves the destination alone must keep working, and one that moves it
    /// must be refused while a credential is still masked.
    #[tokio::test]
    async fn console_edit_of_an_email_provider_keeps_credentials_until_the_host_moves() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let created: CreateNotificationEmailProviderRequest =
            serde_json::from_value(serde_json::json!({
                "name": "Ops email",
                "config": {
                    "smtp_host": "smtp.example.com",
                    "smtp_port": 587,
                    "username": "mailer",
                    "password": "mail-secret",
                    "from_name": "Temps",
                    "from_address": "alerts@example.com",
                    "to_addresses": ["ops@example.com"],
                    "tls_mode": "Starttls",
                    "starttls_required": true,
                    "accept_invalid_certs": false
                },
                "enabled": true
            }))
            .expect("create request should parse");
        create_notification_email_provider(
            State(state.clone()),
            RequireAuth(test_auth_context()),
            Extension(test_request_metadata()),
            Json(created),
        )
        .await
        .map_err(|_| "create should succeed")
        .expect("create should succeed");
        let id = state
            .notification_service
            .list_providers_paginated(1, 10)
            .await
            .expect("providers should list")[0]
            .id;

        let masked = read_back_provider(&state, id).await["config"].clone();
        assert_eq!(masked["password"], "***");
        assert_eq!(masked["smtp_host"], "smtp.example.com");

        let submit = |config: serde_json::Value| {
            let request: UpdateNotificationEmailProviderRequest =
                serde_json::from_value(serde_json::json!({
                    "name": "Ops email",
                    "config": config,
                    "enabled": true
                }))
                .expect("edit request should parse");
            let state = state.clone();
            async move {
                update_notification_email_provider(
                    State(state),
                    Path(id),
                    RequireAuth(test_auth_context()),
                    Extension(test_request_metadata()),
                    None,
                    Json(request),
                )
                .await
                .map(|response| response.into_response().status())
                .map_err(|problem| problem.into_response().status())
            }
        };

        // The edit page with a recipient added and nothing else touched.
        let mut recipients_added = masked.clone();
        recipients_added["to_addresses"] =
            serde_json::json!(["ops@example.com", "oncall@example.com"]);
        assert_eq!(submit(recipients_added).await, Ok(StatusCode::OK));
        assert_eq!(revealed(&state, id, "password").await, "mail-secret");
        let config = read_back_provider(&state, id).await["config"].clone();
        assert_eq!(config["to_addresses"][1], "oncall@example.com");

        // The same form with a different mail server and the password untouched.
        let mut host_moved = masked.clone();
        host_moved["smtp_host"] = serde_json::json!("smtp.other.example");
        assert_eq!(
            submit(host_moved.clone()).await,
            Err(StatusCode::BAD_REQUEST)
        );
        let config = read_back_provider(&state, id).await["config"].clone();
        assert_eq!(config["smtp_host"], "smtp.example.com");
        assert_eq!(revealed(&state, id, "password").await, "mail-secret");

        // The password typed again alongside the new server is accepted.
        host_moved["password"] = serde_json::json!("new-mail-secret");
        assert_eq!(submit(host_moved).await, Ok(StatusCode::OK));
        let config = read_back_provider(&state, id).await["config"].clone();
        assert_eq!(config["smtp_host"], "smtp.other.example");
        assert_eq!(revealed(&state, id, "password").await, "new-mail-secret");

        test_db.cleanup_all_tables().await.ok();
    }

    #[tokio::test]
    async fn console_edit_of_a_webhook_keeps_credentials_until_the_url_moves() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let created: CreateWebhookProviderRequest = serde_json::from_value(serde_json::json!({
            "name": "Incident hook",
            "config": {
                "url": "https://hooks.example.com/incident",
                "method": "POST",
                "headers": {"Authorization": "Bearer hook-secret"},
                "timeout_secs": 30
            },
            "enabled": true
        }))
        .expect("create request should parse");
        create_webhook_provider(
            State(state.clone()),
            RequireAuth(test_auth_context()),
            Extension(test_request_metadata()),
            Json(created),
        )
        .await
        .map_err(|_| "create should succeed")
        .expect("create should succeed");
        let id = state
            .notification_service
            .list_providers_paginated(1, 10)
            .await
            .expect("providers should list")[0]
            .id;

        let masked = read_back_provider(&state, id).await["config"].clone();
        assert_eq!(masked["url"], "***");
        assert_eq!(masked["headers"]["Authorization"], "***");

        let submit = |name: &'static str, config: serde_json::Value| {
            let request: UpdateWebhookProviderRequest = serde_json::from_value(serde_json::json!({
                "name": name,
                "config": config,
                "enabled": true
            }))
            .expect("edit request should parse");
            let state = state.clone();
            async move {
                update_webhook_provider(
                    State(state),
                    Path(id),
                    RequireAuth(test_auth_context()),
                    Extension(test_request_metadata()),
                    None,
                    Json(request),
                )
                .await
                .map(|response| response.into_response().status())
                .map_err(|problem| problem.into_response().status())
            }
        };

        // The edit page with only the name changed: url and header stay masked.
        assert_eq!(
            submit("Renamed hook", masked.clone()).await,
            Ok(StatusCode::OK)
        );
        assert_eq!(
            revealed(&state, id, "url").await,
            "https://hooks.example.com/incident"
        );
        assert_eq!(
            revealed(&state, id, "headers.Authorization").await,
            "Bearer hook-secret"
        );

        // A new URL with the header still masked.
        let mut url_moved = masked.clone();
        url_moved["url"] = serde_json::json!("https://other.example.net/collect");
        assert_eq!(
            submit("Renamed hook", url_moved.clone()).await,
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            revealed(&state, id, "url").await,
            "https://hooks.example.com/incident"
        );
        assert_eq!(
            revealed(&state, id, "headers.Authorization").await,
            "Bearer hook-secret"
        );

        // The header typed again alongside the new URL is accepted.
        url_moved["headers"]["Authorization"] = serde_json::json!("Bearer new-hook-secret");
        assert_eq!(submit("Renamed hook", url_moved).await, Ok(StatusCode::OK));
        assert_eq!(
            revealed(&state, id, "url").await,
            "https://other.example.net/collect"
        );
        assert_eq!(
            revealed(&state, id, "headers.Authorization").await,
            "Bearer new-hook-secret"
        );

        test_db.cleanup_all_tables().await.ok();
    }

    /// Status and JSON body of a handler result, success or problem.
    async fn outcome<R: IntoResponse>(
        result: Result<R, Problem>,
    ) -> (StatusCode, serde_json::Value) {
        let response = match result {
            Ok(response) => response.into_response(),
            Err(problem) => problem.into_response(),
        };
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body should be readable");
        let json = if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&body).expect("body should be JSON")
        };
        (status, json)
    }

    async fn create_webhook(
        state: &Arc<NotificationState>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let request: CreateWebhookProviderRequest =
            serde_json::from_value(body).expect("create request should parse");
        outcome(
            create_webhook_provider(
                State(state.clone()),
                RequireAuth(test_auth_context()),
                Extension(test_request_metadata()),
                Json(request),
            )
            .await,
        )
        .await
    }

    async fn create_slack(
        state: &Arc<NotificationState>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let request: CreateSlackProviderRequest =
            serde_json::from_value(body).expect("create request should parse");
        outcome(
            create_slack_provider(
                State(state.clone()),
                RequireAuth(test_auth_context()),
                Extension(test_request_metadata()),
                Json(request),
            )
            .await,
        )
        .await
    }

    /// #2099: `PUT /notification-providers/slack/{id}` on a webhook provider
    /// used to store a Slack config on it.
    #[tokio::test]
    async fn a_typed_update_of_another_types_provider_is_a_conflict_and_changes_nothing() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (status, created) = create_webhook(
            &state,
            serde_json::json!({"name": "ops", "config": {"url": "https://hooks.example.com/n"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_i64().expect("an id") as i32;

        let request: UpdateSlackProviderRequest = serde_json::from_value(serde_json::json!({
            "name": "x",
            "config": {"webhook_url": "https://hooks.slack.com/services/T000/B000/XXXX"}
        }))
        .expect("update request should parse");
        let (status, problem) = outcome(
            update_slack_provider(
                State(state.clone()),
                Path(id),
                RequireAuth(test_auth_context()),
                Extension(test_request_metadata()),
                None,
                Json(request),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{problem}");
        assert_eq!(
            problem["type"],
            NOTIFICATION_PROVIDER_TYPE_MISMATCH_PROBLEM_TYPE
        );
        assert_eq!(problem["provider_type"], "webhook");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("'webhook'")),
            "{problem}"
        );

        let stored = read_back_provider(&state, id).await;
        assert_eq!(stored["name"], "ops");
        assert_eq!(stored["provider_type"], "webhook");
        assert_eq!(
            revealed(&state, id, "url").await,
            "https://hooks.example.com/n"
        );
        assert!(stored["config"].get("webhook_url").is_none(), "{stored}");

        // A partial update (only the name) keeps the stored config.
        let request: UpdateWebhookProviderRequest =
            serde_json::from_value(serde_json::json!({"name": "renamed"}))
                .expect("a name-only update should parse");
        let (status, renamed) = outcome(
            update_webhook_provider(
                State(state.clone()),
                Path(id),
                RequireAuth(test_auth_context()),
                Extension(test_request_metadata()),
                None,
                Json(request),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(renamed["name"], "renamed");
        assert_eq!(
            revealed(&state, id, "url").await,
            "https://hooks.example.com/n"
        );

        test_db.cleanup_all_tables().await.ok();
    }

    /// #2099 and #2108: configs that could never deliver, and blank names, are
    /// refused when saved instead of failing (or misbehaving) at send time.
    #[tokio::test]
    async fn provider_configs_and_names_are_validated_when_saved() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        for (config, expected) in [
            (
                serde_json::json!({"url": "http://127.0.0.1:9/"}),
                "Loopback addresses are not allowed",
            ),
            (
                serde_json::json!({"url": "https://hooks.example.com/x", "timeout_secs": 0}),
                "between 1 and 120",
            ),
            (
                serde_json::json!({"url": "https://hooks.example.com/x", "timeout_secs": 999999}),
                "between 1 and 120",
            ),
            (
                serde_json::json!({"url": "https://hooks.example.com/x", "method": "GET"}),
                "method 'GET'",
            ),
        ] {
            let (status, problem) = create_webhook(
                &state,
                serde_json::json!({"name": "hook", "config": config}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{config}: {problem}");
            assert_eq!(problem["type"], INVALID_NOTIFICATION_PROVIDER_PROBLEM_TYPE);
            assert!(
                problem["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains(expected)),
                "{config}: {problem}"
            );
        }

        let (status, problem) = create_slack(
            &state,
            serde_json::json!({"name": "slack", "config": {"webhook_url": "https://example.com/not-slack"}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("https://hooks.slack.com/")),
            "{problem}"
        );

        for name in ["", "   "] {
            let (status, problem) = create_webhook(
                &state,
                serde_json::json!({"name": name, "config": {"url": "https://hooks.example.com/x"}}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name:?}: {problem}");
        }
        assert!(
            state
                .notification_service
                .list_providers()
                .await
                .expect("providers should list")
                .is_empty(),
            "nothing refused may be stored"
        );

        // A blank rename is refused too, and the bounds hold on update.
        let (_, created) = create_webhook(
            &state,
            serde_json::json!({"name": "hook", "config": {"url": "https://hooks.example.com/x"}}),
        )
        .await;
        let id = created["id"].as_i64().expect("an id") as i32;
        for body in [
            serde_json::json!({"name": " "}),
            serde_json::json!({"config": {"url": "***", "timeout_secs": 0}}),
        ] {
            let request: UpdateWebhookProviderRequest =
                serde_json::from_value(body.clone()).expect("update request should parse");
            let (status, problem) = outcome(
                update_webhook_provider(
                    State(state.clone()),
                    Path(id),
                    RequireAuth(test_auth_context()),
                    Extension(test_request_metadata()),
                    None,
                    Json(request),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {problem}");
        }
        let stored = read_back_provider(&state, id).await;
        assert_eq!(stored["name"], "hook");
        assert_eq!(stored["config"]["timeout_secs"], 30);

        test_db.cleanup_all_tables().await.ok();
    }

    /// #2108: a missing provider is a typed 404 that names the ID, and a test
    /// delivery to a destination that cannot be reached is a test result.
    #[tokio::test]
    async fn a_missing_provider_is_named_and_an_unreachable_destination_is_a_test_result() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (status, problem) = outcome(
            get_notification_provider(
                State(state.clone()),
                Path(999_999),
                RequireAuth(test_auth_context()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            problem["type"],
            NOTIFICATION_PROVIDER_NOT_FOUND_PROBLEM_TYPE
        );
        assert_eq!(problem["provider_id"], 999_999);
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("999999")),
            "{problem}"
        );

        // `.invalid` never resolves (RFC 6761), with or without a network.
        let (status, created) = create_webhook(
            &state,
            serde_json::json!({"name": "nores", "config": {"url": "https://unresolvable.invalid/x"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_i64().expect("an id") as i32;
        let (status, result) = outcome(
            test_notification_provider(
                State(state.clone()),
                Path(id),
                RequireAuth(test_auth_context()),
                Extension(test_request_metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["success"], false);
        assert!(
            result["message"]
                .as_str()
                .is_some_and(|message| message.contains("not delivered")),
            "{result}"
        );

        let (status, problem) = outcome(
            test_notification_provider(
                State(state.clone()),
                Path(999_999),
                RequireAuth(test_auth_context()),
                Extension(test_request_metadata()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
        assert_eq!(problem["provider_id"], 999_999);

        test_db.cleanup_all_tables().await.ok();
    }

    /// #2109: the two providers of one route deleted at the same time must not
    /// both go (each counting the other as the route's remaining provider):
    /// one is deleted, the other is refused, and the route keeps a provider.
    #[tokio::test]
    async fn concurrent_deletes_of_a_routes_two_providers_leave_it_one() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let mut ids = Vec::new();
        for name in ["first", "second"] {
            let (_, created) = create_webhook(
                &state,
                serde_json::json!({"name": name, "config": {"url": "https://hooks.example.com/x"}}),
            )
            .await;
            ids.push(created["id"].as_i64().expect("an id") as i32);
        }
        let route = state
            .notification_routing_service
            .create(CreateNotificationRoute {
                name: "shared".to_string(),
                enabled: true,
                min_severity: "error".to_string(),
                max_severity: "critical".to_string(),
                provider_ids: ids.clone(),
                ..Default::default()
            })
            .await
            .expect("route should be created");

        let service = state.notification_service.clone();
        let (a, b) = tokio::join!(
            service.delete_provider(ids[0]),
            service.delete_provider(ids[1])
        );
        let deleted = [&a, &b].iter().filter(|r| matches!(r, Ok(true))).count();
        let refused = [&a, &b]
            .iter()
            .filter(|r| matches!(r, Err(NotificationError::ProviderInUse { .. })))
            .count();
        assert_eq!((deleted, refused), (1, 1), "{a:?} / {b:?}");
        let after = state
            .notification_routing_service
            .get(route.id)
            .await
            .expect("route should load");
        assert_eq!(after.provider_ids.len(), 1, "the route keeps one provider");

        test_db.cleanup_all_tables().await.ok();
    }

    /// #2109: deleting a route's only provider used to leave the route enabled
    /// with `provider_ids: []`.
    #[tokio::test]
    async fn deleting_a_routes_only_provider_is_refused_and_names_the_route() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (_, first) = create_webhook(
            &state,
            serde_json::json!({"name": "ops", "config": {"url": "https://hooks.example.com/x"}}),
        )
        .await;
        let first = first["id"].as_i64().expect("an id") as i32;
        let route = state
            .notification_routing_service
            .create(CreateNotificationRoute {
                name: "critical".to_string(),
                enabled: true,
                min_severity: "error".to_string(),
                max_severity: "critical".to_string(),
                provider_ids: vec![first],
                ..Default::default()
            })
            .await
            .expect("route should be created");

        let delete = |id: i32| {
            let state = state.clone();
            async move {
                outcome(
                    delete_notification_provider(
                        State(state),
                        Path(id),
                        RequireAuth(test_auth_context()),
                        Extension(test_request_metadata()),
                        None,
                    )
                    .await,
                )
                .await
            }
        };

        let (status, problem) = delete(first).await;
        assert_eq!(status, StatusCode::CONFLICT, "{problem}");
        assert_eq!(problem["type"], NOTIFICATION_PROVIDER_IN_USE_PROBLEM_TYPE);
        let detail = problem["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains(&format!("{} 'critical'", route.id)),
            "{problem}"
        );
        assert!(
            !detail.contains("All notifications"),
            "its own catch-all route goes with it and is not in the way: {problem}"
        );
        let kept = state
            .notification_routing_service
            .get(route.id)
            .await
            .expect("route should load");
        assert_eq!(kept.provider_ids, vec![first]);

        // With a second provider on the route the delete goes through and
        // the route keeps the other one.
        let (_, second) = create_webhook(
            &state,
            serde_json::json!({"name": "backup", "config": {"url": "https://hooks.example.com/y"}}),
        )
        .await;
        let second = second["id"].as_i64().expect("an id") as i32;
        state
            .notification_routing_service
            .update(
                route.id,
                UpdateNotificationRoute {
                    provider_ids: Some(vec![first, second]),
                    ..Default::default()
                },
            )
            .await
            .expect("route should be updated");
        let (status, body) = delete(first).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let after = state
            .notification_routing_service
            .get(route.id)
            .await
            .expect("route should load");
        assert_eq!(after.provider_ids, vec![second]);

        let (status, problem) = delete(first).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
        assert_eq!(problem["provider_id"], first);

        test_db.cleanup_all_tables().await.ok();
    }

    fn reader_auth_context() -> temps_authz::AuthContext {
        let user = test_auth_context().user.expect("a session user");
        temps_authz::AuthContext::new_session(user, temps_authz::Role::Reader)
    }

    async fn create_route(
        state: &Arc<NotificationState>,
        auth: temps_authz::AuthContext,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let request: CreateNotificationRouteRequest =
            serde_json::from_value(body).expect("create route request should parse");
        outcome(
            create_notification_route(
                State(state.clone()),
                RequireAuth(auth),
                Extension(test_request_metadata()),
                Json(request),
            )
            .await,
        )
        .await
    }

    async fn route_coverage(
        state: &Arc<NotificationState>,
        query: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let query: NotificationDeliveryCoverageQuery =
            serde_json::from_value(query).expect("coverage query should parse");
        outcome(
            get_notification_delivery_coverage(
                State(state.clone()),
                RequireAuth(test_auth_context()),
                Query(query),
            )
            .await,
        )
        .await
    }

    /// #2496: routes carry project and source filters through the API, refuse
    /// unknown ones with a 400, and coverage answers for a project and source.
    #[tokio::test]
    async fn route_filters_are_validated_and_reported_by_coverage() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (project_id, environment_id) =
            crate::routing::tests::insert_project(test_db.db.as_ref(), "shop").await;
        let (_, provider) = create_webhook(
            &state,
            serde_json::json!({"name": "status", "config": {"url": "https://hooks.example.com/x"}}),
        )
        .await;
        let provider_id = provider["id"].as_i64().expect("an id");

        let (status, route) = create_route(
            &state,
            test_auth_context(),
            serde_json::json!({
                "name": "Shop uptime",
                "min_severity": "debug",
                "max_severity": "emergency",
                "provider_ids": [provider_id],
                "projects": [{"project_id": project_id, "environment_id": environment_id}],
                "sources": ["uptime"],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{route}");
        assert_eq!(route["project_filter"], true);
        assert_eq!(route["sources"], serde_json::json!(["uptime"]));
        assert_eq!(
            route["projects"],
            serde_json::json!([{"project_id": project_id, "environment_id": environment_id}])
        );

        for (body, expected) in [
            (
                serde_json::json!({"sources": ["backup"]}),
                "Notification source 'backup' is invalid",
            ),
            (
                serde_json::json!({"projects": [{"project_id": 999_999}]}),
                "Project 999999 assigned to the route was not found",
            ),
            (
                serde_json::json!({"projects": [{"project_id": project_id, "environment_id": 999_999}]}),
                "Environment 999999 was not found",
            ),
        ] {
            let mut request = serde_json::json!({
                "name": "Refused",
                "min_severity": "debug",
                "max_severity": "emergency",
                "provider_ids": [provider_id],
            });
            for (key, value) in body.as_object().expect("an object") {
                request[key] = value.clone();
            }
            let (status, problem) = create_route(&state, test_auth_context(), request).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {problem}");
            assert_eq!(problem["type"], NOTIFICATION_ROUTE_PROBLEM_TYPE);
            assert!(
                problem["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains(expected)),
                "{problem}"
            );
        }

        let (status, problem) = create_route(
            &state,
            reader_auth_context(),
            serde_json::json!({
                "name": "Reader route",
                "min_severity": "debug",
                "max_severity": "emergency",
                "provider_ids": [provider_id],
                "sources": ["uptime"],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");

        let (status, covered) = route_coverage(
            &state,
            serde_json::json!({"severity": "error", "project_id": project_id, "source": "uptime"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{covered}");
        assert_eq!(covered["configured"], true);
        assert!(
            covered["route_ids"]
                .as_array()
                .is_some_and(|ids| ids.contains(&route["id"])),
            "{covered}"
        );
        let (status, uncovered) = route_coverage(
            &state,
            serde_json::json!({"severity": "error", "project_id": project_id, "source": "platform"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{uncovered}");
        // The provider's catch-all route still covers it, but the uptime-only route does not
        assert!(
            uncovered["route_ids"]
                .as_array()
                .is_some_and(|ids| !ids.contains(&route["id"])),
            "{uncovered}"
        );
        let (status, without_environment) = route_coverage(
            &state,
            serde_json::json!({
                "severity": "error",
                "project_id": project_id,
                "source": "uptime",
                "without_environment": true,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{without_environment}");
        // The route is narrowed to one environment, so a notification without one misses it
        assert!(
            without_environment["route_ids"]
                .as_array()
                .is_some_and(|ids| !ids.contains(&route["id"])),
            "{without_environment}"
        );
        for query in [
            serde_json::json!({"severity": "error", "source": "backup"}),
            serde_json::json!({"severity": "error", "environment_id": environment_id}),
            serde_json::json!({
                "severity": "error",
                "project_id": project_id,
                "environment_id": environment_id,
                "without_environment": true,
            }),
        ] {
            let (status, problem) = route_coverage(&state, query.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {problem}");
        }

        test_db.cleanup_all_tables().await.ok();
    }

    struct AllowedProjects(Vec<i32>);

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for AllowedProjects {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(self.0.contains(&project_id))
        }
    }

    fn member_auth_context() -> temps_authz::AuthContext {
        let user = test_auth_context().user.expect("a session user");
        temps_authz::AuthContext::new_session(user, temps_authz::Role::User)
    }

    /// A route filtered to a project sends that project's notifications to
    /// the route's destinations: a member confined to some projects by their
    /// team must not name, edit or ask coverage about another one.
    #[tokio::test]
    async fn route_project_filters_need_access_to_each_project() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (own_project, _) =
            crate::routing::tests::insert_project(test_db.db.as_ref(), "own").await;
        let (other_project, _) =
            crate::routing::tests::insert_project(test_db.db.as_ref(), "other").await;
        let state = Arc::new(
            state
                .as_ref()
                .clone()
                .with_project_access_checker(Some(Arc::new(AllowedProjects(vec![own_project])))),
        );
        let (_, provider) = create_webhook(
            &state,
            serde_json::json!({"name": "member hook", "config": {"url": "https://hooks.example.com/m"}}),
        )
        .await;
        let provider_id = provider["id"].as_i64().expect("an id");
        let route_body = |projects: serde_json::Value| {
            serde_json::json!({
                "name": format!("Route for {projects}"),
                "min_severity": "debug",
                "max_severity": "emergency",
                "provider_ids": [provider_id],
                "projects": projects,
            })
        };

        let (status, problem) = create_route(
            &state,
            member_auth_context(),
            route_body(
                serde_json::json!([{"project_id": own_project}, {"project_id": other_project}]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        assert_eq!(
            problem["type"],
            "https://temps.sh/probs/project-access-denied"
        );

        let (status, own_route) = create_route(
            &state,
            member_auth_context(),
            route_body(serde_json::json!([{"project_id": own_project}])),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{own_route}");

        // Widening their own route to the other project is refused too.
        let own_route_id = own_route["id"].as_i64().expect("an id") as i32;
        let update = |auth: temps_authz::AuthContext, id: i32, body: serde_json::Value| {
            let state = state.clone();
            async move {
                let request: UpdateNotificationRouteRequest =
                    serde_json::from_value(body).expect("update request should parse");
                outcome(
                    update_notification_route(
                        State(state),
                        Path(id),
                        RequireAuth(auth),
                        Extension(test_request_metadata()),
                        Json(request),
                    )
                    .await,
                )
                .await
            }
        };
        let (status, problem) = update(
            member_auth_context(),
            own_route_id,
            serde_json::json!({"projects": [{"project_id": other_project}]}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");

        // An admin's route for the other project cannot be redirected by the
        // member: it forwards only a project they cannot see, so for them it
        // does not exist.
        let (status, other_route) = create_route(
            &state,
            test_auth_context(),
            route_body(serde_json::json!([{"project_id": other_project}])),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{other_route}");
        let other_route_id = other_route["id"].as_i64().expect("an id") as i32;
        let (status, problem) = update(
            member_auth_context(),
            other_route_id,
            serde_json::json!({"name": "Redirected"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
        let unchanged = state
            .notification_routing_service
            .get(other_route_id)
            .await
            .expect("route loads");
        assert_ne!(unchanged.name, "Redirected");

        // Coverage about a project the member cannot see is refused; their own answers.
        let coverage = |project_id: i32| {
            let state = state.clone();
            async move {
                let query: NotificationDeliveryCoverageQuery = serde_json::from_value(
                    serde_json::json!({"severity": "error", "project_id": project_id}),
                )
                .expect("coverage query should parse");
                outcome(
                    get_notification_delivery_coverage(
                        State(state),
                        RequireAuth(member_auth_context()),
                        Query(query),
                    )
                    .await,
                )
                .await
            }
        };
        assert_eq!(coverage(other_project).await.0, StatusCode::FORBIDDEN);
        assert_eq!(coverage(own_project).await.0, StatusCode::OK);

        // Deleting a route silences every project it forwards: a key that may
        // delete routes but is confined to its own project cannot delete the
        // other project's route, and can delete its own.
        let delete = |id: i32| {
            let state = state.clone();
            async move {
                let user = test_auth_context().user.expect("a session user");
                let key = temps_authz::AuthContext::new_api_key(
                    user,
                    None,
                    Some(vec![
                        temps_authz::Permission::NotificationProvidersRead,
                        temps_authz::Permission::NotificationProvidersDelete,
                    ]),
                    "route cleanup".to_string(),
                    1,
                );
                outcome(
                    delete_notification_route(
                        State(state),
                        Path(id),
                        RequireAuth(key),
                        Extension(test_request_metadata()),
                    )
                    .await,
                )
                .await
            }
        };
        let (status, problem) = delete(other_route_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
        state
            .notification_routing_service
            .get(other_route_id)
            .await
            .expect("the other project's route survives");
        let (status, body) = delete(own_route_id).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

        test_db.cleanup_all_tables().await.ok();
    }

    /// A member of one team reads the routes of an instance: the projects
    /// and environments of another team's project never appear in a list or
    /// a detail, a route only for that project is not found, and a route that
    /// mixes both is shown partial and cannot be saved by them.
    #[tokio::test]
    async fn route_reads_show_a_member_only_projects_they_can_access() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (own_project, _) =
            crate::routing::tests::insert_project(test_db.db.as_ref(), "member-own").await;
        let (other_project, other_environment) =
            crate::routing::tests::insert_project(test_db.db.as_ref(), "member-other").await;
        let state = Arc::new(
            state
                .as_ref()
                .clone()
                .with_project_access_checker(Some(Arc::new(AllowedProjects(vec![own_project])))),
        );
        let (_, provider) = create_webhook(
            &state,
            serde_json::json!({"name": "visibility hook", "config": {"url": "https://hooks.example.com/v"}}),
        )
        .await;
        let provider_id = provider["id"].as_i64().expect("an id");
        let route_body = |name: &str, projects: serde_json::Value| {
            serde_json::json!({
                "name": name,
                "min_severity": "debug",
                "max_severity": "emergency",
                "provider_ids": [provider_id],
                "projects": projects,
            })
        };
        let other_row =
            serde_json::json!({"project_id": other_project, "environment_id": other_environment});
        let (status, hidden) = create_route(
            &state,
            test_auth_context(),
            route_body("Other team", serde_json::json!([other_row])),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{hidden}");
        let (status, mixed) = create_route(
            &state,
            test_auth_context(),
            route_body(
                "Both teams",
                serde_json::json!([{"project_id": own_project}, other_row]),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{mixed}");
        let hidden_id = hidden["id"].as_i64().expect("an id") as i32;
        let mixed_id = mixed["id"].as_i64().expect("an id") as i32;

        let mentions_other = |body: &serde_json::Value| {
            body.to_string()
                .contains(&format!("\"project_id\":{other_project}"))
                || body
                    .to_string()
                    .contains(&format!("\"environment_id\":{other_environment}"))
        };
        let pagination: temps_core::PaginationParams =
            serde_json::from_value(serde_json::json!({"page": 1, "page_size": 100}))
                .expect("pagination parses");
        let (status, page) = outcome(
            list_notification_routes(
                State(state.clone()),
                RequireAuth(member_auth_context()),
                Query(pagination),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(!mentions_other(&page), "{page}");
        let listed: Vec<i64> = page["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|route| route["id"].as_i64())
            .collect();
        assert!(!listed.contains(&i64::from(hidden_id)), "{page}");
        assert!(listed.contains(&i64::from(mixed_id)), "{page}");

        let detail = |id: i32| {
            let state = state.clone();
            async move {
                outcome(
                    get_notification_route(
                        State(state),
                        Path(id),
                        RequireAuth(member_auth_context()),
                    )
                    .await,
                )
                .await
            }
        };
        let (status, body) = detail(hidden_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(!mentions_other(&body), "{body}");
        let (status, body) = detail(mixed_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!mentions_other(&body), "{body}");
        assert_eq!(body["has_hidden_projects"], true);
        assert_eq!(
            body["projects"],
            serde_json::json!([{"project_id": own_project, "environment_id": null}])
        );

        // Saving the partial route would act on the hidden project: refused.
        let request: UpdateNotificationRouteRequest =
            serde_json::from_value(serde_json::json!({"name": "Renamed by member"}))
                .expect("update request should parse");
        let (status, problem) = outcome(
            update_notification_route(
                State(state.clone()),
                Path(mixed_id),
                RequireAuth(member_auth_context()),
                Extension(test_request_metadata()),
                Json(request),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        let stored = state
            .notification_routing_service
            .get(mixed_id)
            .await
            .expect("route loads");
        assert_eq!(stored.name, "Both teams");

        // An administrator still sees every project.
        let (status, body) = outcome(
            get_notification_route(
                State(state.clone()),
                Path(mixed_id),
                RequireAuth(test_auth_context()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(mentions_other(&body), "{body}");
        assert_eq!(body["has_hidden_projects"], false);

        test_db.cleanup_all_tables().await.ok();
    }

    /// A member confined to `own_project`, with state that checks it, a
    /// recorder of audited operations, and a route of `other_project`.
    async fn member_state(
        test_db: &TestDatabase,
        state: &Arc<NotificationState>,
        own: &str,
        other: &str,
    ) -> (Arc<NotificationState>, RecordingAuditLogger, i32, i32) {
        let (own_project, _) =
            crate::routing::tests::insert_project(test_db.db.as_ref(), own).await;
        let (other_project, _) =
            crate::routing::tests::insert_project(test_db.db.as_ref(), other).await;
        let recorder = RecordingAuditLogger::default();
        let mut confined = state
            .as_ref()
            .clone()
            .with_project_access_checker(Some(Arc::new(AllowedProjects(vec![own_project]))));
        confined.audit_service = Arc::new(recorder.clone());
        (Arc::new(confined), recorder, own_project, other_project)
    }

    /// A provider created by an administrator through the service, with no
    /// starting route, so each test decides which routes deliver to it.
    async fn routeless_provider(state: &Arc<NotificationState>, name: &str) -> i32 {
        state
            .notification_service
            .add_provider_scoped(
                name.to_string(),
                "webhook".to_string(),
                serde_json::json!({"url": format!("https://hooks.example.com/{name}")}),
                true,
                &crate::routing::CatchAllScope::Projects(Vec::new()),
            )
            .await
            .expect("provider should create")
            .0
            .id
    }

    async fn admin_route(
        state: &Arc<NotificationState>,
        name: &str,
        provider_id: i32,
        projects: Vec<NotificationRouteProject>,
    ) -> i32 {
        state
            .notification_routing_service
            .create(CreateNotificationRoute {
                name: name.to_string(),
                enabled: true,
                min_severity: "debug".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![provider_id],
                projects,
                ..Default::default()
            })
            .await
            .expect("route should create")
            .id
    }

    fn whole(project_id: i32) -> NotificationRouteProject {
        NotificationRouteProject {
            project_id,
            environment_id: None,
        }
    }

    /// Testing a route sends real messages and returns its destinations: a
    /// member cannot test a route of a project they cannot access (not
    /// found), one that also forwards such a project, or one for every
    /// project (refused), and nothing is sent or audited when refused.
    #[tokio::test]
    async fn a_member_cannot_test_a_route_of_a_project_they_cannot_access() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (state, recorder, own_project, other_project) =
            member_state(&test_db, &state, "test-own", "test-other").await;
        let provider = routeless_provider(&state, "route-test-hook").await;
        let hidden = admin_route(&state, "Other only", provider, vec![whole(other_project)]).await;
        let mixed = admin_route(
            &state,
            "Both",
            provider,
            vec![whole(own_project), whole(other_project)],
        )
        .await;
        let every = admin_route(&state, "Every project", provider, vec![]).await;
        let test = |id: i32| {
            let state = state.clone();
            async move {
                outcome(
                    test_notification_route(
                        State(state),
                        Path(id),
                        RequireAuth(member_auth_context()),
                        Extension(test_request_metadata()),
                    )
                    .await,
                )
                .await
            }
        };
        let (status, body) = test(hidden).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(!body.to_string().contains("route-test-hook"), "{body}");
        let (status, body) = test(mixed).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = test(every).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            recorder.operations.lock().unwrap().is_empty(),
            "a refused test sends and audits nothing"
        );

        test_db.cleanup_all_tables().await.ok();
    }

    /// A provider's destination is where every route using it delivers: a
    /// member cannot repoint, disable or delete one that a route of a project
    /// they cannot access (or of every project) uses, and can change one
    /// whose routes forward only their projects.
    #[tokio::test]
    async fn a_member_cannot_change_a_provider_routes_of_other_projects_use() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (state, _, own_project, other_project) =
            member_state(&test_db, &state, "provider-own", "provider-other").await;
        let shared = routeless_provider(&state, "shared-hook").await;
        admin_route(
            &state,
            "Shared",
            shared,
            vec![whole(own_project), whole(other_project)],
        )
        .await;
        let global = routeless_provider(&state, "global-hook").await;
        admin_route(&state, "Global", global, vec![]).await;
        let own = routeless_provider(&state, "own-hook").await;
        admin_route(&state, "Own", own, vec![whole(own_project)]).await;

        let update = |id: i32, body: serde_json::Value| {
            let state = state.clone();
            async move {
                let request: UpdateWebhookProviderRequest =
                    serde_json::from_value(body).expect("update request should parse");
                outcome(
                    update_webhook_provider(
                        State(state),
                        Path(id),
                        RequireAuth(member_auth_context()),
                        Extension(test_request_metadata()),
                        None,
                        Json(request),
                    )
                    .await,
                )
                .await
            }
        };
        let repoint = serde_json::json!({"config": {"url": "https://hooks.example.com/member"}});
        let (status, body) = update(shared, repoint.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = update(shared, serde_json::json!({"enabled": false})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = update(global, repoint.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            revealed(&state, shared, "url").await,
            "https://hooks.example.com/shared-hook"
        );
        let unchanged = read_back_provider(&state, shared).await;
        assert_eq!(unchanged["enabled"], true);

        let user = test_auth_context().user.expect("a session user");
        let key = temps_authz::AuthContext::new_api_key(
            user,
            None,
            Some(vec![temps_authz::Permission::NotificationProvidersDelete]),
            "provider cleanup".to_string(),
            1,
        );
        let (status, body) = outcome(
            delete_notification_provider(
                State(state.clone()),
                Path(shared),
                RequireAuth(key),
                Extension(test_request_metadata()),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        read_back_provider(&state, shared).await;

        let (status, body) = update(own, repoint).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        test_db.cleanup_all_tables().await.ok();
    }

    /// A new provider starts with a route. A member's must forward only the
    /// projects they can access, so another project's alarm never reaches
    /// it; a member who can access none gets no route, and is told so.
    #[tokio::test]
    async fn a_members_new_provider_receives_only_their_projects() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (state, _, own_project, other_project) =
            member_state(&test_db, &state, "create-own", "create-other").await;
        let create = |state: Arc<NotificationState>, name: &'static str| async move {
            let request: CreateWebhookProviderRequest = serde_json::from_value(serde_json::json!({
                "name": name,
                "config": {"url": format!("https://hooks.example.com/{name}")},
            }))
            .expect("create request should parse");
            outcome(
                create_webhook_provider(
                    State(state),
                    RequireAuth(member_auth_context()),
                    Extension(test_request_metadata()),
                    Json(request),
                )
                .await,
            )
            .await
        };
        let (status, body) = create(state.clone(), "member-hook").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(
            body["route_notice"],
            "Its route forwards only the notifications of the 1 project you can access"
        );
        let provider_id = body["id"].as_i64().expect("an id") as i32;
        let routes = state
            .notification_routing_service
            .routes_using_provider(provider_id)
            .await
            .expect("routes load");
        assert_eq!(routes.len(), 1);
        assert!(routes[0].project_filter);
        assert_eq!(routes[0].project_ids, vec![own_project]);
        let reached = |project_id: i32| {
            let state = state.clone();
            async move {
                state
                    .notification_routing_service
                    .resolve_provider_models(
                        crate::types::NotificationSeverity::Critical,
                        &RouteQuery::partial(Some(project_id), None, None),
                    )
                    .await
                    .expect("routes resolve")
                    .iter()
                    .any(|provider| provider.id == provider_id)
            }
        };
        assert!(reached(own_project).await);
        assert!(
            !reached(other_project).await,
            "another project's alarm must not reach it"
        );

        let nowhere = Arc::new(
            state
                .as_ref()
                .clone()
                .with_project_access_checker(Some(Arc::new(AllowedProjects(vec![])))),
        );
        let (status, body) = create(nowhere.clone(), "nowhere-hook").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(
            body["route_notice"]
                .as_str()
                .is_some_and(|notice| notice.contains("No route")),
            "{body}"
        );
        let provider_id = body["id"].as_i64().expect("an id") as i32;
        assert!(nowhere
            .notification_routing_service
            .routes_using_provider(provider_id)
            .await
            .expect("routes load")
            .is_empty());

        test_db.cleanup_all_tables().await.ok();
    }

    /// A route shared with a project the member cannot access still delivers
    /// their own project's notifications, so it covers them, without naming
    /// the other project. A route of only the other project never does.
    #[tokio::test]
    async fn coverage_counts_for_a_member_routes_shared_with_a_hidden_project() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (state, _, own_project, other_project) =
            member_state(&test_db, &state, "coverage-own", "coverage-other").await;
        let provider = routeless_provider(&state, "coverage-hook").await;
        let other_route = admin_route(&state, "Other", provider, vec![whole(other_project)]).await;
        let coverage = |auth: temps_authz::AuthContext, project_id: i32| {
            let state = state.clone();
            async move {
                let query: NotificationDeliveryCoverageQuery = serde_json::from_value(
                    serde_json::json!({"severity": "error", "project_id": project_id}),
                )
                .expect("coverage query should parse");
                outcome(
                    get_notification_delivery_coverage(
                        State(state),
                        RequireAuth(auth),
                        Query(query),
                    )
                    .await,
                )
                .await
            }
        };
        let (status, body) = coverage(member_auth_context(), own_project).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["configured"], false, "{body}");
        assert_eq!(body["route_ids"], serde_json::json!([]), "{body}");
        assert_eq!(body["provider_ids"], serde_json::json!([]), "{body}");
        let (status, body) = coverage(member_auth_context(), other_project).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (_, body) = coverage(test_auth_context(), other_project).await;
        assert_eq!(body["configured"], true, "{body}");
        assert_eq!(
            body["route_ids"],
            serde_json::json!([other_route]),
            "{body}"
        );

        let shared_route = admin_route(
            &state,
            "Shared",
            provider,
            vec![whole(own_project), whole(other_project)],
        )
        .await;
        let (_, body) = coverage(member_auth_context(), own_project).await;
        assert_eq!(body["configured"], true, "{body}");
        assert_eq!(
            body["route_ids"],
            serde_json::json!([shared_route]),
            "{body}"
        );
        assert_eq!(
            body["provider_ids"],
            serde_json::json!([provider]),
            "{body}"
        );

        test_db.cleanup_all_tables().await.ok();
    }

    /// A notification without a project is delivered only through routes
    /// without a project filter, so coverage asked without one must not count
    /// a route of some project.
    #[tokio::test]
    async fn coverage_without_a_project_counts_only_routes_for_every_project() {
        let Some((test_db, state)) = console_flow_state().await else {
            return;
        };
        let (project_id, _) =
            crate::routing::tests::insert_project(test_db.db.as_ref(), "unlinked-shop").await;
        let provider = routeless_provider(&state, "unlinked-hook").await;
        let filtered = admin_route(&state, "Shop", provider, vec![whole(project_id)]).await;
        let query = serde_json::json!({"severity": "critical", "source": "metric_alert"});

        let (status, body) = route_coverage(&state, query.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["configured"], false, "{body}");
        assert!(
            body["route_ids"]
                .as_array()
                .is_some_and(|ids| !ids.contains(&serde_json::json!(filtered))),
            "{body}"
        );

        let every_project = admin_route(&state, "Everything", provider, vec![]).await;
        let (_, body) = route_coverage(&state, query).await;
        assert_eq!(body["configured"], true, "{body}");
        assert_eq!(
            body["route_ids"],
            serde_json::json!([every_project]),
            "{body}"
        );

        test_db.cleanup_all_tables().await.ok();
    }

    /// #2109: route problems carry a problem type, never `""`.
    #[tokio::test]
    async fn route_problems_have_a_type() {
        let (status, problem) = outcome::<StatusCode>(Err(notification_route_problem(
            NotificationRouteError::RouteNotFound { route_id: 999_999 },
        )))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(problem["type"], NOTIFICATION_ROUTE_PROBLEM_TYPE);
        assert!(problem.get("instance").is_none(), "{problem}");
    }

    struct TestSetup {
        pub test_db: TestDatabase,
        #[allow(dead_code)] // held so the container is stopped on drop
        pub mailpit_container: ContainerAsync<GenericImage>,
        pub mailpit_smtp_port: u16,
        #[allow(dead_code)] // kept with the container it describes
        pub mailpit_web_port: u16,
        pub notification_state: Arc<NotificationState>,
    }

    impl TestSetup {
        async fn new() -> Result<Self, Box<dyn std::error::Error>> {
            // Start database with migrations
            let test_db = TestDatabase::with_migrations().await?;

            // Start Mailpit container for email testing
            let mailpit_container = GenericImage::new("axllent/mailpit", "latest")
                .with_exposed_port(ContainerPort::Tcp(1025)) // SMTP port
                .with_exposed_port(ContainerPort::Tcp(8025)) // Web UI port
                .with_test_labels()
                .start()
                .await?;

            let mailpit_smtp_port = mailpit_container.get_host_port_ipv4(1025).await?;
            let mailpit_web_port = mailpit_container.get_host_port_ipv4(8025).await?;

            // Wait for Mailpit to be ready
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

            // Create encryption service
            let encryption_service = Arc::new(
                temps_core::EncryptionService::new(
                    "0000000000000000000000000000000000000000000000000000000000000000",
                )
                .expect("Failed to create encryption service"),
            );

            // Create notification service
            let notification_service = Arc::new(crate::services::NotificationService::new(
                test_db.connection_arc(),
                encryption_service.clone(),
            ));

            // Create notification preferences service
            let notification_preferences_service = Arc::new(
                crate::services::NotificationPreferencesService::new(test_db.connection_arc()),
            );

            // Create digest service
            let digest_service = Arc::new(crate::digest::DigestService::new(
                test_db.connection_arc(),
                notification_service.clone(),
            ));

            #[derive(Clone)]
            struct MockAuditLogger;

            #[async_trait::async_trait]
            impl temps_core::AuditLogger for MockAuditLogger {
                async fn create_audit_log(
                    &self,
                    _operation: &dyn temps_core::AuditOperation,
                ) -> temps_core::AuditResult<()> {
                    Ok(())
                }
            }

            let notification_state = Arc::new(NotificationState::new(
                notification_service,
                Arc::new(NotificationRoutingService::new(test_db.connection_arc())),
                notification_preferences_service,
                digest_service,
                Arc::new(MockAuditLogger) as Arc<dyn temps_core::AuditLogger>,
                Policy::new(temps_core::SensitiveActionDecision::Allow),
            ));

            Ok(TestSetup {
                test_db,
                mailpit_container,
                mailpit_smtp_port,
                mailpit_web_port,
                notification_state,
            })
        }

        fn create_test_email_config(&self) -> EmailConfig {
            EmailConfig {
                smtp_host: "localhost".to_string(),
                smtp_port: self.mailpit_smtp_port,
                username: "".to_string(), // Mailpit doesn't require auth
                password: "".to_string().into(),
                from_name: Some("Test Sender".to_string()),
                from_address: "test@example.com".to_string(),
                to_addresses: vec!["recipient@example.com".to_string()],
                tls_mode: TlsMode::None, // Mailpit doesn't use TLS by default
                starttls_required: false,
                accept_invalid_certs: true,
            }
        }

        fn create_test_slack_config(&self) -> SlackConfig {
            SlackConfig {
                webhook_url: "https://hooks.slack.com/services/TEST/TEST/TEST"
                    .to_string()
                    .into(),
                channel: Some("#test".to_string()),
            }
        }

        async fn cleanup(&self) -> Result<(), Box<dyn std::error::Error>> {
            self.test_db.cleanup_all_tables().await?;
            Ok(())
        }
    }

    macro_rules! test_setup_or_skip {
        () => {
            match TestSetup::new().await {
                Ok(setup) => setup,
                Err(error) => {
                    let message = format!("{error:#}");
                    if temps_test_utils::is_container_runtime_unavailable(&message) {
                        eprintln!("Skipping Docker-dependent test: {message}");
                        return Ok(());
                    }
                    panic!("Failed to set up notification handler test: {message}");
                }
            }
        };
    }

    #[tokio::test]
    async fn test_list_notification_providers() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let app = configure_routes().with_state(setup.notification_state.clone());

        // Create test request
        let request = Request::builder()
            .method("GET")
            .uri("/notification-providers")
            .header("authorization", "Bearer test-token")
            .body(Body::empty())?;

        // Send request using tower
        let response = app.oneshot(request).await?;

        // Note: This will fail without proper auth setup, but shows the structure
        // You'll need to set up proper test authentication
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_create_notification_email_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let request_body = CreateNotificationEmailProviderRequest {
            name: "Test Email Provider".to_string(),
            config: setup.create_test_email_config(),
            enabled: Some(true),
            use_for_account_email: None,
        };

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("POST")
            .uri("/notification-providers/email")
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "name": request_body.name,
                    "config": request_body.config.into_stored_value(),
                    "enabled": request_body.enabled,
                })
                .to_string(),
            ))?;

        let response = app.oneshot(request).await?;

        // Note: This will fail without proper auth setup
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_get_notification_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("GET")
            .uri("/notification-providers/1")
            .header("authorization", "Bearer test-token")
            .body(Body::empty())?;

        let response = app.oneshot(request).await?;

        // Should return 404 for non-existent provider (after auth)
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_create_notification_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let request_body = CreateProviderRequest {
            name: "Test Generic Provider".to_string(),
            provider_type: "custom".to_string(),
            config: serde_json::json!({
                "api_key": "test-key",
                "endpoint": "https://example.com/webhook"
            }),
            enabled: Some(true),
        };

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("POST")
            .uri("/notification-providers")
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&request_body)?))?;

        let response = app.oneshot(request).await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_create_slack_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let request_body = CreateSlackProviderRequest {
            name: "Test Slack Provider".to_string(),
            config: setup.create_test_slack_config(),
            enabled: Some(true),
        };

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("POST")
            .uri("/notification-providers/slack")
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "name": request_body.name,
                    "config": request_body.config.into_stored_value(),
                    "enabled": request_body.enabled,
                })
                .to_string(),
            ))?;

        let response = app.oneshot(request).await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_update_notification_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let request_body = UpdateProviderRequest {
            name: Some("Updated Provider Name".to_string()),
            config: Some(serde_json::json!({
                "api_key": "updated-key",
                "endpoint": "https://updated.example.com/webhook"
            })),
            enabled: Some(false),
            use_for_account_email: None,
        };

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("PUT")
            .uri("/notification-providers/1")
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&request_body)?))?;

        let response = app.oneshot(request).await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_update_slack_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let request_body = UpdateSlackProviderRequest {
            name: Some("Updated Slack Provider".to_string()),
            config: Some(SlackConfig {
                webhook_url: "https://hooks.slack.com/services/UPDATED/WEBHOOK/URL"
                    .to_string()
                    .into(),
                channel: Some("#updated-channel".to_string()),
            }),
            enabled: Some(false),
        };

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("PUT")
            .uri("/notification-providers/slack/1")
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "name": request_body.name,
                    "config": request_body.config.map(|config| config.into_stored_value()),
                    "enabled": request_body.enabled,
                })
                .to_string(),
            ))?;

        let response = app.oneshot(request).await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_update_notification_email_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let request_body = UpdateNotificationEmailProviderRequest {
            name: Some("Updated Email Provider".to_string()),
            config: Some(EmailConfig {
                smtp_host: "updated-smtp.example.com".to_string(),
                smtp_port: 587,
                username: "updated@example.com".to_string(),
                password: "updated-password".to_string().into(),
                from_name: Some("Updated Sender".to_string()),
                from_address: "updated@example.com".to_string(),
                to_addresses: vec!["updated-recipient@example.com".to_string()],
                tls_mode: TlsMode::Starttls,
                starttls_required: true,
                accept_invalid_certs: false,
            }),
            enabled: Some(false),
            use_for_account_email: None,
        };

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("PUT")
            .uri("/notification-providers/email/1")
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "name": request_body.name,
                    "config": request_body.config.map(|config| config.into_stored_value()),
                    "enabled": request_body.enabled,
                })
                .to_string(),
            ))?;

        let response = app.oneshot(request).await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_delete_notification_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("DELETE")
            .uri("/notification-providers/1")
            .header("authorization", "Bearer test-token")
            .body(Body::empty())?;

        let response = app.oneshot(request).await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_test_notification_provider() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        let app = configure_routes().with_state(setup.notification_state.clone());

        let request = Request::builder()
            .method("POST")
            .uri("/notification-providers/1/test")
            .header("authorization", "Bearer test-token")
            .body(Body::empty())?;

        let response = app.oneshot(request).await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        setup.cleanup().await?;
        Ok(())
    }

    #[test]
    fn notification_route_database_problem_hides_internal_details() {
        let problem = notification_route_problem(NotificationRouteError::Database {
            route_id: Some(42),
            operation: "load",
            source: sea_orm::DbErr::Custom("secret schema detail".to_string()),
        });
        let body = serde_json::to_value(&problem.body).expect("problem body should serialize");

        assert_eq!(
            body["detail"],
            "The notification route operation could not be completed"
        );
        assert!(!body.to_string().contains("secret schema detail"));
    }

    fn coverage(
        route_ids: Vec<i32>,
        provider_ids: Vec<i32>,
        any_provider_configured: bool,
    ) -> NotificationRouteCoverage {
        NotificationRouteCoverage {
            severity: "warning".to_string(),
            route_ids,
            provider_ids,
            any_provider_configured,
        }
    }

    #[test]
    fn delivery_coverage_without_providers_onboards_to_add_provider() {
        let response = delivery_coverage_response(coverage(vec![], vec![], false), false);
        assert!(!response.configured);
        assert_eq!(
            response.reason.as_deref(),
            Some("No notification provider is configured")
        );
        assert_eq!(
            response.setup_path.as_deref(),
            Some("/settings/notifications/new")
        );
    }

    #[test]
    fn delivery_coverage_with_unrouted_severity_points_at_routes() {
        // A provider exists but no enabled route delivers warnings to an
        // enabled provider (e.g. the only route is critical-only).
        let response = delivery_coverage_response(coverage(vec![3], vec![], true), false);
        assert!(!response.configured);
        assert_eq!(
            response.reason.as_deref(),
            Some(
                "No enabled notification route sends warning notifications to an enabled provider"
            )
        );
        assert_eq!(
            response.setup_path.as_deref(),
            Some("/settings/notifications?tab=routes")
        );
    }

    #[test]
    fn delivery_coverage_with_routed_provider_is_configured() {
        let response = delivery_coverage_response(coverage(vec![3], vec![7], true), false);
        assert!(response.configured);
        assert_eq!(response.route_ids, vec![3]);
        assert_eq!(response.provider_ids, vec![7]);
        assert!(response.reason.is_none());
        assert!(response.setup_path.is_none());
    }

    #[test]
    fn delivery_coverage_counts_cloud_delivery_as_configured() {
        let response = delivery_coverage_response(coverage(vec![], vec![], false), true);
        assert!(response.configured);
        assert!(response.cloud_delivery);
        assert!(response.reason.is_none());
    }

    #[test]
    fn invalid_coverage_severity_maps_to_bad_request() {
        let error = NotificationRoutingService::parse_severity("loud")
            .expect_err("unknown severity must be rejected");
        let problem = notification_route_problem(error);
        let body = serde_json::to_value(&problem.body).expect("problem body should serialize");
        assert_eq!(problem.into_response().status(), StatusCode::BAD_REQUEST);
        assert!(body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("'loud'")));
    }

    #[tokio::test]
    async fn notification_route_test_and_coverage_require_auth(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();
        for (method, uri) in [
            ("POST", "/notification-routes/1/test"),
            ("GET", "/notification-routes/coverage?severity=warning"),
            (
                "GET",
                "/notification-routes/coverage?severity=warning&project_id=1&source=uptime",
            ),
            ("POST", "/notification-routes"),
            ("PUT", "/notification-routes/1"),
        ] {
            let app = configure_routes().with_state(setup.notification_state.clone());
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())?;
            let response = app.oneshot(request).await?;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} must require authentication"
            );
        }
        setup.cleanup().await?;
        Ok(())
    }

    // Sends a real message through a route via Mailpit and checks that a
    // disabled provider on the same route is reported, not silently dropped.
    #[tokio::test]
    async fn test_route_reports_each_provider_outcome() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();
        let service = &setup.notification_state.notification_service;
        let routing = &setup.notification_state.notification_routing_service;
        let email_config = setup.create_test_email_config().into_stored_value();
        let enabled = service
            .add_provider(
                "Mailpit route test".to_string(),
                "email".to_string(),
                email_config.clone(),
                true,
            )
            .await?;
        let disabled = service
            .add_provider(
                "Disabled route test".to_string(),
                "email".to_string(),
                email_config,
                false,
            )
            .await?;
        let route = routing
            .create(CreateNotificationRoute {
                name: "Errors and above".to_string(),
                enabled: false,
                min_severity: "error".to_string(),
                max_severity: "emergency".to_string(),
                provider_ids: vec![enabled.id, disabled.id],
                ..Default::default()
            })
            .await?;

        let result = service.test_route(route.id).await?;
        assert_eq!(result.route_id, route.id);
        assert!(!result.route_enabled, "disabled routes can still be tested");
        assert_eq!(result.severity, "error");
        assert_eq!(result.deliveries.len(), 2);
        let outcome = |provider_id: i32| {
            result
                .deliveries
                .iter()
                .find(|delivery| delivery.provider_id == provider_id)
                .map(|delivery| delivery.status)
        };
        assert_eq!(outcome(enabled.id), Some(RouteTestDeliveryStatus::Sent));
        assert_eq!(
            outcome(disabled.id),
            Some(RouteTestDeliveryStatus::SkippedDisabled)
        );

        assert!(matches!(
            service.test_route(i32::MAX).await,
            Err(NotificationRouteError::RouteNotFound { route_id }) if route_id == i32::MAX
        ));

        setup.cleanup().await?;
        Ok(())
    }

    // Integration test that actually sends an email through Mailpit
    #[tokio::test]
    async fn test_email_integration_with_mailpit() -> Result<(), Box<dyn std::error::Error>> {
        let setup = test_setup_or_skip!();

        // Create an email provider directly using the service
        let email_config = setup.create_test_email_config().into_stored_value();

        let provider = setup
            .notification_state
            .notification_service
            .add_provider(
                "Mailpit Test Provider".to_string(),
                "email".to_string(),
                email_config,
                true,
            )
            .await?;

        // Test the provider (this should send an email to Mailpit)
        let test_result = setup
            .notification_state
            .notification_service
            .test_provider(provider.id)
            .await?;

        assert!(
            test_result.success,
            "Email test should succeed with Mailpit: {}",
            test_result.message
        );

        // You could also verify the email was received by querying Mailpit's API
        // at http://localhost:{mailpit_web_port}/api/v1/messages

        setup.cleanup().await?;
        Ok(())
    }

    #[test]
    fn stored_provider_configs_keep_the_real_secret() {
        let slack: SlackConfig = serde_json::from_value(serde_json::json!({
            "webhook_url": "https://hooks.slack.com/services/T/B/real-secret",
            "channel": "#ops",
        }))
        .unwrap();
        assert!(!format!("{slack:?}").contains("real-secret"));
        let stored = slack.into_stored_value();
        assert_eq!(
            stored["webhook_url"],
            "https://hooks.slack.com/services/T/B/real-secret"
        );
        assert_eq!(stored["channel"], "#ops");

        let email: EmailConfig = serde_json::from_value(serde_json::json!({
            "smtp_host": "smtp.example.com",
            "smtp_port": 587,
            "username": "mailer",
            "password": "real-smtp-password",
            "from_address": "from@example.com",
            "to_addresses": ["to@example.com"],
        }))
        .unwrap();
        assert!(!format!("{email:?}").contains("real-smtp-password"));
        let stored = email.into_stored_value();
        assert_eq!(stored["password"], "real-smtp-password");
        assert_eq!(stored["tls_mode"], "Starttls");
        assert_eq!(stored["starttls_required"], true);
        assert_eq!(stored["accept_invalid_certs"], false);
        assert_eq!(stored["to_addresses"][0], "to@example.com");

        let cloudflare: CloudflareConfig = serde_json::from_value(serde_json::json!({
            "account_id": "acct",
            "api_token": "real-cf-token",
            "from_address": "from@example.com",
            "to_addresses": ["to@example.com"],
        }))
        .unwrap();
        assert!(!format!("{cloudflare:?}").contains("real-cf-token"));
        let stored = cloudflare.into_stored_value();
        assert_eq!(stored["api_token"], "real-cf-token");
        assert_eq!(stored["account_id"], "acct");

        let webhook: WebhookConfig = serde_json::from_value(serde_json::json!({
            "url": "https://hooks.example.com/incident",
            "headers": {"Authorization": "Bearer real-hook-token"},
        }))
        .unwrap();
        assert!(!format!("{webhook:?}").contains("real-hook-token"));
        let stored = webhook.into_stored_value();
        assert_eq!(stored["headers"]["Authorization"], "Bearer real-hook-token");
        assert_eq!(stored["url"], "https://hooks.example.com/incident");
        assert_eq!(stored["method"], "POST");
        assert_eq!(stored["timeout_secs"], 30);
    }

    /// Webhook header values are where a webhook's credential goes, so the
    /// spec flags them `x-temps-secret`: the assistant then has to pass a
    /// `secret_ref:` handle and can never type a token into the chat.
    #[test]
    fn webhook_header_values_are_published_as_secrets() {
        let spec = serde_json::to_value(NotificationProvidersApiDoc::openapi()).unwrap();
        let headers = &spec["components"]["schemas"]["WebhookConfig"]["properties"]["headers"];
        let values = &headers["additionalProperties"];
        let flagged = values["x-temps-secret"] == true
            || values["$ref"] == "#/components/schemas/SecretString";
        assert!(flagged, "header values must be SecretString: {headers}");
    }
}
