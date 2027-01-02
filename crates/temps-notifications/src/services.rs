// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::delivery::{
    BoundedProvider, Deadline, DeliveryTimeout, HttpLimits, ADMIN_LOOKUP_TIMEOUT,
    CLOUD_DELIVERY_TIMEOUT, CLOUD_PROVIDER_TYPE, DELIVERY_TIMEOUT, HOLD_REPEATS_TIMEOUT,
    MAX_CONCURRENT_DELIVERIES, RECIPIENTS_TIMEOUT, RESOLVE_TIMEOUT,
};
use crate::error::{
    config_parse_reason, retry_after, webhook_url_display, NotificationError, RequestFailure,
    Result,
};
use crate::routing::AuthorizedRouteProjects;
use crate::smtp::{SmtpLimits, SmtpMailer, SmtpSendError};
use crate::telegram::{TelegramError, TelegramProvider, TELEGRAM_PROVIDER_TYPE};
use crate::types::{
    Notification, NotificationPriority, NotificationSeverity, NotificationSource, NotificationType,
};
use crate::{
    NotificationRouteError, NotificationRouteTestResult, NotificationRoutingService, RouteQuery,
    RouteTestDelivery, RouteTestDeliveryStatus,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use futures::{stream, StreamExt};
use lettre::{
    message::{header::ContentType, Mailbox, MultiPart, SinglePart},
    transport::smtp::{
        authentication::Credentials,
        client::{Tls, TlsParameters, TlsParametersBuilder},
    },
    Message,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, JoinType, ModelTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    RelationTrait, Set, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use temps_cloud::CloudService;
use temps_cloud_protocol::{ManagedNotificationRequest, ManagedNotificationSeverity};
use temps_core::notifications::{
    AlertDelivery, AlertOutcome, EmailMessage, NotificationData,
    NotificationError as CoreNotificationError, NotificationService as CoreNotificationService,
};
use temps_core::url_validation::{resolve_and_validate_domain, validate_external_url};
use temps_entities::approval_settings::ConfirmError;
use temps_entities::types::RoleType;
use temps_entities::{
    notification_preferences, notification_providers, notification_route_providers,
    notification_routes, notifications, roles, user_roles, users,
};
use tracing::{debug, error, info, warn};
use utoipa::ToSchema;

mod account_notice;
mod cloud_retry;
mod delivery_failure;
use delivery_failure::refused_for_good;
mod departures;
pub use departures::{Departures, DestinationSnapshot};
mod provider_changes;
pub use provider_changes::{
    ChangedProvider, DeletedProvider, ProviderChangeError, ProviderEditor,
    PROVIDER_DELETED_OPERATION, PROVIDER_UPDATED_OPERATION,
};
mod security_delivery;
pub use security_delivery::SecurityDestination;

#[derive(Debug, thiserror::Error)]
pub enum NotificationProviderRevealError {
    #[error("Notification provider {provider_id} was not found")]
    ProviderNotFound { provider_id: i32 },
    #[error(
        "Field '{field}' is not a sensitive field for notification provider {provider_id} ({provider_type})"
    )]
    FieldNotRevealable {
        provider_id: i32,
        provider_type: String,
        field: String,
    },
    #[error("Sensitive field '{field}' was not found in notification provider {provider_id}")]
    FieldNotFound { provider_id: i32, field: String },
    #[error("Failed to load notification provider {provider_id}: {source}")]
    Database {
        provider_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Failed to decrypt notification provider {provider_id} configuration: {reason}")]
    Decryption { provider_id: i32, reason: String },
    #[error(
        "Failed to serialize field '{field}' for notification provider {provider_id}: {reason}"
    )]
    Serialization {
        provider_id: i32,
        field: String,
        reason: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum NotificationProviderConfigMergeError {
    #[error("Masked notification provider value at '{path}' has no existing value to preserve")]
    UnmatchedMaskedValue { path: String },
    #[error(
        "Masked notification provider values inside array '{path}' cannot be safely matched after an edit"
    )]
    AmbiguousMaskedArray { path: String },
    #[error(
        "'{field}' was changed, so the masked value at '{path}' must be entered again instead of '***'"
    )]
    DestinationChangedWithMaskedValue { field: String, path: String },
}

#[derive(Debug, thiserror::Error)]
pub enum NotificationProviderCreateError {
    #[error(
        "Failed to serialize configuration for notification provider '{provider_name}': {source}"
    )]
    Serialization {
        provider_name: String,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "Failed to encrypt configuration for notification provider '{provider_name}': {reason}"
    )]
    Encryption {
        provider_name: String,
        reason: String,
    },
    #[error(
        "Failed to {operation} notification provider '{provider_name}' ({provider_id:?}): {source}"
    )]
    Database {
        provider_id: Option<i32>,
        provider_name: String,
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Failed to create the catch-all route for notification provider '{provider_name}' ({provider_id}): {source}")]
    CatchAllRoute {
        provider_id: i32,
        provider_name: String,
        #[source]
        source: crate::routing::NotificationRouteError,
    },
    #[error("Cannot create notification provider '{provider_name}': {source}")]
    InvalidConfig {
        provider_name: String,
        #[source]
        source: NotificationProviderConfigError,
    },
    /// A mail server needs a second person by now (ADR-136).
    #[error(transparent)]
    Clearance(#[from] temps_core::ClearanceRefused),
}

/// Refuse to write a mail server once second-person approvals are on: password
/// reset links go out through it (ADR-136). The handlers refuse it before they
/// call the service; this asks again in the transaction that writes, so
/// approvals turned on in between are not passed by. No other kind of
/// provider is asked about.
async fn confirm_account_mail_unasked<C: sea_orm::ConnectionTrait>(
    transaction: &C,
    provider_type: &str,
) -> std::result::Result<(), ConfirmError> {
    if provider_type != "email" {
        return Ok(());
    }
    let unasked = temps_core::Clearance::NotAsked {
        action: "change_account_mail_server",
    };
    temps_entities::approval_settings::confirm(&unasked, transaction, String::new).await
}

/// A provider configuration that would be stored but could never deliver.
/// Checked on every create and update path (typed and generic endpoints), so
/// a malformed config is refused with the reason instead of failing silently
/// at send time.
#[derive(Debug, thiserror::Error)]
pub enum NotificationProviderConfigError {
    #[error("Invalid {provider_type} notification provider configuration: {reason}")]
    Invalid {
        provider_type: String,
        reason: String,
    },

    /// Not a config problem strictly, but refused on the same paths and for
    /// the same reason: a blank name is stored but useless (and the catch-all
    /// route built from it reads "All notifications -  (provider N)").
    #[error("A notification provider name must not be empty or only whitespace")]
    BlankName,

    /// Only `email` providers can deliver account emails.
    #[error(
        "Notification provider {} is a {provider_type} provider: only email providers can be \
         used for account emails",
        provider_id.map_or_else(|| "being created".to_string(), |id| id.to_string())
    )]
    AccountEmailNeedsEmailProvider {
        provider_id: Option<i32>,
        provider_type: String,
    },
}

/// Refuse to mark a provider that is not of type `email` for account emails.
fn ensure_account_email_capable(
    provider_id: Option<i32>,
    provider_type: &str,
) -> std::result::Result<(), NotificationProviderConfigError> {
    if provider_type != "email" {
        return Err(
            NotificationProviderConfigError::AccountEmailNeedsEmailProvider {
                provider_id,
                provider_type: provider_type.to_string(),
            },
        );
    }
    Ok(())
}

/// Send `message` to its own recipients through the first of `providers`
/// that delivers it. Not a fan-out: a one-to-one email should arrive once. A
/// provider that timed out counts as failed even if it may have taken the
/// message: a second copy is better than a reset link that never comes.
async fn deliver_to_recipients(
    providers: &[(i32, EmailProvider)],
    message: &EmailMessage,
) -> std::result::Result<(), CoreNotificationError> {
    // Prefer the HTML body; fall back to the plain-text body so we never
    // send an empty message.
    let body = message
        .html_body
        .clone()
        .unwrap_or_else(|| message.body.clone());

    let mut last_err: Option<NotificationError> = None;
    for (provider_id, provider) in providers {
        match provider
            .send_to(
                &message.to,
                &message.subject,
                &body,
                message.from.as_deref(),
            )
            .await
        {
            Ok(_) => return Ok(()),
            Err(e) => {
                let e = e.for_provider(*provider_id);
                error!("Transactional email provider {} failed: {}", provider_id, e);
                last_err = Some(e);
            }
        }
    }

    Err(CoreNotificationError::SendError(
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "All email providers failed".to_string()),
    ))
}

/// Shortest delivery timeout a webhook provider may configure. `0` would make
/// every delivery time out before it is sent.
pub const MIN_WEBHOOK_TIMEOUT_SECS: u64 = 1;

/// Longest delivery timeout a webhook provider may configure. One slow
/// endpoint must not hold a delivery task for longer than this.
pub const MAX_WEBHOOK_TIMEOUT_SECS: u64 = 120;

/// HTTP methods a webhook provider can deliver with.
const WEBHOOK_METHODS: [&str; 3] = ["POST", "PUT", "PATCH"];

/// Refuse a provider name that is empty or only whitespace.
pub fn validate_provider_name(
    name: &str,
) -> std::result::Result<(), NotificationProviderConfigError> {
    if name.trim().is_empty() {
        return Err(NotificationProviderConfigError::BlankName);
    }
    Ok(())
}

/// Validate the shape of a provider configuration for the provider types that
/// define one. Other types are accepted as before.
///
/// Every rule delivery applies without the network is applied here too, so a
/// config that could never deliver is refused when it is saved instead of
/// failing at send time. [`validate_provider_destination`] adds the checks that
/// need DNS.
pub fn validate_provider_config(
    provider_type: &str,
    config: &serde_json::Value,
) -> std::result::Result<(), NotificationProviderConfigError> {
    let invalid = |reason: String| NotificationProviderConfigError::Invalid {
        provider_type: provider_type.to_string(),
        reason,
    };
    match provider_type {
        "slack" => {
            let provider: SlackProvider = serde_json::from_value(config.clone()).map_err(|e| {
                invalid(format!(
                    "expected webhook_url and optional channel: {}",
                    config_parse_reason(&e)
                ))
            })?;
            // The same check `SlackProvider::initialize` makes before sending.
            if !provider.webhook_url.starts_with(SLACK_WEBHOOK_PREFIX) {
                return Err(invalid(format!(
                    "webhook_url must be a Slack incoming-webhook URL starting with \
                     {SLACK_WEBHOOK_PREFIX}"
                )));
            }
            validate_external_url(&provider.webhook_url)
                .map_err(|e| invalid(format!("webhook_url is not allowed: {e}")))?;
            Ok(())
        }
        "webhook" => {
            let provider: WebhookProvider =
                serde_json::from_value(config.clone()).map_err(|e| {
                    invalid(format!(
                        "expected url and optional method, headers and timeout_secs: {}",
                        config_parse_reason(&e)
                    ))
                })?;
            validate_external_url(&provider.url).map_err(|e| {
                invalid(format!(
                    "url '{}' is not allowed: {e}",
                    webhook_url_display(&provider.url)
                ))
            })?;
            if !WEBHOOK_METHODS.contains(&provider.method.to_uppercase().as_str()) {
                return Err(invalid(format!(
                    "method '{}' is not supported; use POST, PUT or PATCH",
                    provider.method
                )));
            }
            if !(MIN_WEBHOOK_TIMEOUT_SECS..=MAX_WEBHOOK_TIMEOUT_SECS)
                .contains(&provider.timeout_secs)
            {
                return Err(invalid(format!(
                    "timeout_secs is {}; it must be between {MIN_WEBHOOK_TIMEOUT_SECS} and \
                     {MAX_WEBHOOK_TIMEOUT_SECS} seconds",
                    provider.timeout_secs
                )));
            }
            Ok(())
        }
        TELEGRAM_PROVIDER_TYPE => {
            let provider: TelegramProvider =
                serde_json::from_value(config.clone()).map_err(|e| {
                    invalid(format!(
                        "expected bot_token, chat_id and optional message_thread_id: {e}"
                    ))
                })?;
            provider.validate().map_err(|e| {
                invalid(match e {
                    TelegramError::InvalidConfig { reason } => reason,
                    other => other.to_string(),
                })
            })
        }
        "email" => {
            let provider: EmailProvider = serde_json::from_value(config.clone()).map_err(|e| {
                invalid(format!(
                    "expected smtp_host, smtp_port, from_address and to_addresses, with \
                     optional username, password, from_name, tls_mode, starttls_required and \
                     accept_invalid_certs: {}",
                    config_parse_reason(&e)
                ))
            })?;
            let host = provider.smtp_host.trim();
            if host.is_empty() {
                return Err(invalid("smtp_host must not be empty".to_string()));
            }
            if host.chars().any(char::is_whitespace) || host.contains('/') {
                return Err(invalid(format!(
                    "smtp_host '{host}' is not a host name or IP address"
                )));
            }
            if provider.smtp_port == 0 {
                return Err(invalid(
                    "smtp_port is 0; it must be between 1 and 65535".to_string(),
                ));
            }
            validate_sender_address(&provider.from_address).map_err(invalid)?;
            // An empty list is allowed: delivery falls back to the admin
            // users' addresses (see `EmailDeliveryError::NoRecipients`).
            validate_recipient_addresses(&provider.to_addresses).map_err(invalid)
        }
        "cloudflare" => {
            let provider: CloudflareProvider =
                serde_json::from_value(config.clone()).map_err(|e| {
                    invalid(format!(
                        "expected account_id, api_token, from_address, to_addresses and \
                         optional from_name: {}",
                        config_parse_reason(&e)
                    ))
                })?;
            if provider.account_id.trim().is_empty() {
                return Err(invalid("account_id must not be empty".to_string()));
            }
            if provider.api_token.trim().is_empty() {
                return Err(invalid("api_token must not be empty".to_string()));
            }
            validate_sender_address(&provider.from_address).map_err(invalid)?;
            // Unlike SMTP there is no admin fallback: `CloudflareProvider`
            // refuses to send without configured recipients.
            if provider.to_addresses.is_empty() {
                return Err(invalid(
                    "to_addresses must contain at least one valid address".to_string(),
                ));
            }
            validate_recipient_addresses(&provider.to_addresses).map_err(invalid)
        }
        other => Err(invalid(format!(
            "'{other}' is not a supported provider type; use one of {}",
            SUPPORTED_PROVIDER_TYPES.join(", ")
        ))),
    }
}

/// Every provider type `NotificationService` can build and deliver through.
/// A stored row of any other type fails with `UnsupportedProviderType` on
/// every send, so it is refused when saved.
const SUPPORTED_PROVIDER_TYPES: &[&str] = &[
    "email",
    "slack",
    "webhook",
    "cloudflare",
    TELEGRAM_PROVIDER_TYPE,
];

/// The channel a notification provider delivers on: what an operator's
/// "Email notifications" or "Slack notifications" switch turns off, whatever
/// service carries the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationChannel {
    /// A message to a mailbox: SMTP (`email`) and Cloudflare Email Sending
    /// (`cloudflare`).
    Email,
    Slack,
    Webhook,
    Telegram,
}

/// The channel a provider of `provider_type` delivers on, `None` for a type
/// that is not one of [`SUPPORTED_PROVIDER_TYPES`]. A provider type added
/// there gets its channel here: this is the one place that says which
/// providers send email, and a test holds the two lists together.
pub fn notification_channel_of(provider_type: &str) -> Option<NotificationChannel> {
    match provider_type {
        "email" | "cloudflare" => Some(NotificationChannel::Email),
        "slack" => Some(NotificationChannel::Slack),
        "webhook" => Some(NotificationChannel::Webhook),
        TELEGRAM_PROVIDER_TYPE => Some(NotificationChannel::Telegram),
        _ => None,
    }
}

/// Every provider type that delivers on `channel`: the kinds a sender leaves
/// out of a notification
/// ([`temps_core::notifications::NotificationService::send_notification_excluding`])
/// while the operator has that channel turned off.
pub fn provider_types_on(channel: NotificationChannel) -> Vec<&'static str> {
    SUPPORTED_PROVIDER_TYPES
        .iter()
        .copied()
        .filter(|provider_type| notification_channel_of(provider_type) == Some(channel))
        .collect()
}

/// The sender as delivery parses it: a bare address, the display name lives
/// in `from_name`.
fn validate_sender_address(address: &str) -> std::result::Result<(), String> {
    address
        .parse::<lettre::Address>()
        .map(|_| ())
        .map_err(|e| format!("from_address '{address}' is not a valid email address: {e}"))
}

/// Each recipient as delivery parses it (`Mailbox`, so `Name <addr>` works).
fn validate_recipient_addresses(addresses: &[String]) -> std::result::Result<(), String> {
    for address in addresses {
        address.parse::<Mailbox>().map_err(|e| {
            format!("to_addresses entry '{address}' is not a valid email address: {e}")
        })?;
    }
    Ok(())
}

/// Longest a webhook provider's host is looked up when the provider is saved.
const DESTINATION_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The part of delivery's URL check that needs DNS: a webhook host that
/// resolves to a loopback, private, link-local or metadata address is refused
/// when it is saved, as project webhooks are, instead of only failing later at
/// delivery ("Loopback addresses are not allowed").
///
/// A name that does not resolve right now is accepted: DNS may be published
/// after the provider is configured, and every delivery resolves and checks
/// it again, so `POST /notification-providers/{id}/test` reports it. So is
/// one whose lookup takes longer than [`DESTINATION_LOOKUP_TIMEOUT`].
/// Call after [`validate_provider_config`], which has checked the URL's shape.
pub async fn validate_provider_destination(
    provider_type: &str,
    config: &serde_json::Value,
) -> std::result::Result<(), NotificationProviderConfigError> {
    validate_provider_destination_within(provider_type, config, DESTINATION_LOOKUP_TIMEOUT).await
}

async fn validate_provider_destination_within(
    provider_type: &str,
    config: &serde_json::Value,
    within: std::time::Duration,
) -> std::result::Result<(), NotificationProviderConfigError> {
    if provider_type != "webhook" {
        // Slack only accepts hooks.slack.com, a public host; the other types
        // have no URL a caller chooses.
        return Ok(());
    }
    let Some(url) = config.get("url").and_then(serde_json::Value::as_str) else {
        return Ok(());
    };
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return Ok(());
    };
    // IP literals were checked by `validate_provider_config`; only names
    // need resolving.
    let Some(domain) = parsed
        .host_str()
        .filter(|host| host.parse::<std::net::IpAddr>().is_err())
    else {
        return Ok(());
    };
    let Some(port) = parsed.port_or_known_default() else {
        return Ok(());
    };
    let Ok(resolved) =
        tokio::time::timeout(within, resolve_and_validate_domain(domain, port)).await
    else {
        tracing::warn!(
            host = %domain,
            timeout_secs = within.as_secs(),
            "looking up a webhook provider's host timed out; delivery will check it again"
        );
        return Ok(());
    };
    match resolved {
        Ok(_) => Ok(()),
        Err(temps_core::url_validation::UrlValidationError::DnsResolutionFailed(reason)) => {
            tracing::debug!(
                host = %domain,
                reason = %reason,
                "Webhook provider host does not resolve yet; delivery will check it again"
            );
            Ok(())
        }
        Err(error) => Err(NotificationProviderConfigError::Invalid {
            provider_type: provider_type.to_string(),
            reason: format!("url '{}' is not allowed: {error}", webhook_url_display(url)),
        }),
    }
}

/// Every check a new provider's config must pass before it is stored.
async fn validate_provider_config_for_storage(
    provider_type: &str,
    config: &serde_json::Value,
) -> std::result::Result<(), NotificationProviderConfigError> {
    validate_provider_config(provider_type, config)?;
    validate_provider_destination(provider_type, config).await
}

const MASKED_CONFIG_VALUE: &str = "***";

fn normalize_config_key(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut previous_was_lowercase_or_digit = false;
    for character in name.chars() {
        if matches!(character, '-' | ' ' | '.') {
            if !normalized.ends_with('_') {
                normalized.push('_');
            }
            previous_was_lowercase_or_digit = false;
            continue;
        }
        if character.is_ascii_uppercase() && previous_was_lowercase_or_digit {
            normalized.push('_');
        }
        normalized.push(character.to_ascii_lowercase());
        previous_was_lowercase_or_digit =
            character.is_ascii_lowercase() || character.is_ascii_digit();
    }
    normalized
}

fn is_sensitive_config_key(name: &str) -> bool {
    let normalized = normalize_config_key(name);
    normalized == "url"
        || normalized.ends_with("_url")
        || normalized == "authorization"
        || normalized.ends_with("_authorization")
        || [
            "password",
            "passwd",
            "secret",
            "token",
            "credential",
            "api_key",
            "apikey",
            "private_key",
            "access_key",
            "signing_key",
            "key",
            "auth",
        ]
        .iter()
        .any(|marker| {
            normalized == *marker
                || normalized.starts_with(&format!("{marker}_"))
                || normalized.ends_with(&format!("_{marker}"))
        })
}

fn is_provider_config_field_revealable(_provider_type: &str, field: &str) -> bool {
    if field
        .strip_prefix("headers.")
        .is_some_and(|name| !name.is_empty())
    {
        return true;
    }

    field.split('.').all(|segment| !segment.is_empty())
        && field
            .rsplit('.')
            .next()
            .is_some_and(is_sensitive_config_key)
}

fn provider_config_field<'a>(
    config: &'a serde_json::Value,
    field: &str,
) -> Option<&'a serde_json::Value> {
    match field
        .strip_prefix("headers.")
        .filter(|name| !name.is_empty())
    {
        Some(header_name) => config
            .get("headers")
            .and_then(|headers| headers.get(header_name)),
        None => {
            let mut value = config;
            for segment in field.split('.') {
                value = value.get(segment)?;
            }
            Some(value)
        }
    }
}

/// Result of [`NotificationService::test_provider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTestOutcome {
    /// Whether every destination accepted the test notification.
    pub success: bool,
    /// What was confirmed, or why delivery failed and what to check.
    pub message: String,
}

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct UpdateProviderRequest {
    pub name: Option<String>,
    pub config: Option<serde_json::Value>,
    pub enabled: Option<bool>,
    /// Mark or unmark the provider for account emails (password reset,
    /// email verification). Only `email` providers can be marked; callers
    /// must have checked the principal is an instance administrator.
    #[serde(default)]
    pub use_for_account_email: Option<bool>,
}

impl UpdateProviderRequest {
    /// Look up the host a webhook is given, the one check of an update that
    /// needs the network. It is a step of its own, which
    /// [`NotificationService::update_provider`] requires, because provider
    /// changes are made under [`NotificationService::lock_channel_changes`]:
    /// whoever may edit any provider chooses the host, and a slow name server
    /// must not hold up everybody's changes. Call it before taking that lock.
    ///
    /// A URL sent masked is the stored one, which was checked when it was
    /// stored and is checked again by every delivery.
    pub async fn check_destination(self) -> CheckedProviderUpdate {
        let destination = match &self.config {
            // The provider's type is not known yet; only a webhook has a
            // `url`, and only a webhook's update reads the result.
            Some(config) => validate_provider_destination("webhook", config).await,
            None => Ok(()),
        };
        CheckedProviderUpdate {
            update: self,
            destination,
        }
    }
}

/// An update from [`UpdateProviderRequest::check_destination`]. What that
/// found is reported by the update itself, after the checks that come first
/// (the provider exists, is of the expected type and has a valid
/// configuration).
#[derive(Debug)]
pub struct CheckedProviderUpdate {
    update: UpdateProviderRequest,
    destination: std::result::Result<(), NotificationProviderConfigError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub enum TlsMode {
    None,     // No encryption
    Starttls, // STARTTLS (opportunistic TLS)
    Tls,      // Direct TLS connection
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

impl std::fmt::Display for TlsMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TlsMode::None => f.write_str("none"),
            TlsMode::Starttls => f.write_str("STARTTLS"),
            TlsMode::Tls => f.write_str("TLS"),
        }
    }
}

/// Why an SMTP notification was not (fully) accepted. Messages carry the SMTP
/// endpoint and TLS mode an operator needs to fix it, never credentials.
#[derive(Debug, thiserror::Error)]
pub enum EmailDeliveryError {
    #[error(
        "Email provider for SMTP server {smtp_host}:{smtp_port} has no valid recipients: \
         add at least one recipient address or an admin user with an email address"
    )]
    NoRecipients { smtp_host: String, smtp_port: u16 },

    #[error(
        "SMTP server {smtp_host}:{smtp_port} (TLS mode: {tls_mode}) did not accept the message \
         for any of {attempted} recipient(s): {failures}. Check that {smtp_host}:{smtp_port} is \
         reachable from the Temps server and that the TLS mode matches what the server expects, \
         then retry"
    )]
    AllRecipientsFailed {
        smtp_host: String,
        smtp_port: u16,
        tls_mode: String,
        attempted: usize,
        failures: String,
        /// Whether the same message may be accepted later: false when every
        /// failure was an address that is not one or a refusal the server
        /// called permanent (no such mailbox, a rejected sign-in, a refused
        /// sender), which sending again does not change.
        may_pass: bool,
    },

    #[error(
        "SMTP server {smtp_host}:{smtp_port} accepted the message for only {accepted} of \
         {attempted} recipient(s); not accepted: {failures}"
    )]
    PartialDelivery {
        smtp_host: String,
        smtp_port: u16,
        accepted: usize,
        attempted: usize,
        failures: String,
    },
}

/// Outcomes are returned to provider operators, who may not be able to
/// list users. Never retain addresses or SMTP replies that may quote them.
#[derive(Debug, Default)]
struct EmailDeliveryReport {
    accepted: usize,
    invalid: usize,
    refused: usize,
    /// How many of `refused` the server refused for good (a 5xx reply).
    refused_for_good: usize,
    timed_out: usize,
    /// The first timeout, marked as possibly delivered if any of them was.
    timeout: Option<DeliveryTimeout>,
}

impl EmailDeliveryReport {
    fn attempted(&self) -> usize {
        self.accepted + self.invalid + self.refused + self.timed_out
    }

    fn record(&mut self, result: std::result::Result<(), SmtpSendError>) {
        match result {
            Ok(()) => self.accepted += 1,
            Err(SmtpSendError::Refused(error)) => {
                self.refused += 1;
                if error.is_permanent() {
                    self.refused_for_good += 1;
                }
            }
            Err(SmtpSendError::RefusedThenSilent | SmtpSendError::Unresolved { .. }) => {
                self.refused += 1;
            }
            Err(SmtpSendError::TimedOut(timeout)) => {
                self.timed_out += 1;
                let unconfirmed = timeout.may_have_been_delivered;
                self.timeout.get_or_insert(timeout).may_have_been_delivered |= unconfirmed;
            }
        }
    }

    fn describe_failures(&self) -> String {
        let mut failures = format!(
            "{} invalid address(es), {} SMTP delivery failure(s)",
            self.invalid, self.refused
        );
        if self.timed_out > 0 {
            failures.push_str(&format!(", {} timed out", self.timed_out));
        }
        failures
    }
}

// Provider-specific structs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailProvider {
    pub smtp_host: String,
    pub smtp_port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    pub from_address: String,
    pub from_name: Option<String>,
    pub to_addresses: Vec<String>,
    #[serde(default = "default_tls_mode")]
    pub tls_mode: TlsMode,
    #[serde(default = "default_starttls_required")]
    pub starttls_required: bool, // Only used when tls_mode is Starttls
    #[serde(default = "default_accept_invalid_certs")]
    pub accept_invalid_certs: bool, // Accept self-signed certificates (use with caution)
    #[serde(skip)]
    mailer: Option<SmtpMailer>,
    #[serde(skip)]
    db: Arc<DatabaseConnection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlackProvider {
    pub webhook_url: String,
    #[serde(default)]
    pub channel: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SMSProvider {
    pub api_key: String,
    pub from_number: String,
    pub to_numbers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhatsAppProvider {
    pub api_key: String,
    pub from_number: String,
    pub to_numbers: Vec<String>,
}

fn default_http_method() -> String {
    "POST".to_string()
}

fn default_timeout_secs() -> u64 {
    30
}

/// Generic webhook provider for custom integrations
/// Sends notification data as JSON payload to any HTTP endpoint
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookProvider {
    /// The URL to send webhook requests to
    pub url: String,
    /// HTTP method (POST, PUT, PATCH). Defaults to POST.
    #[serde(default = "default_http_method")]
    pub method: String,
    /// Custom headers to include in the request (e.g., for authentication)
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    /// Request timeout in seconds. Defaults to 30.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

async fn validate_webhook_url(url: &str) -> std::result::Result<(), WebhookDeliveryError> {
    let invalid = |reason: String| WebhookDeliveryError::InvalidUrl {
        url: webhook_url_display(url),
        reason,
    };
    let parsed = validate_external_url(url).map_err(|error| invalid(error.to_string()))?;
    if let Some(domain) = parsed
        .host_str()
        .filter(|host| host.parse::<std::net::IpAddr>().is_err())
    {
        let port = parsed.port_or_known_default().ok_or_else(|| {
            WebhookDeliveryError::NoResolvablePort {
                url: webhook_url_display(url),
            }
        })?;
        resolve_webhook_host(domain, port, &webhook_url_display(url), RESOLVE_TIMEOUT).await?;
    }
    Ok(())
}

/// Resolve and check a webhook host, for at most `limit`: the system resolver
/// can take much longer to give up on name servers that do not answer.
async fn resolve_webhook_host(
    domain: &str,
    port: u16,
    display: &str,
    limit: std::time::Duration,
) -> std::result::Result<Vec<std::net::SocketAddr>, WebhookDeliveryError> {
    match Deadline::after(limit)
        .run(limit, resolve_and_validate_domain(domain, port))
        .await
    {
        Ok(resolved) => resolved.map_err(|error| WebhookDeliveryError::InvalidUrl {
            url: display.to_string(),
            reason: error.to_string(),
        }),
        Err(elapsed) => Err(WebhookDeliveryError::TimedOut(DeliveryTimeout {
            provider_id: None,
            provider_type: webhook_provider_type(display).to_string(),
            activity: "resolving the host of",
            destination: display.to_string(),
            limit: elapsed.limit,
            may_have_been_delivered: false,
        })),
    }
}

/// Slack and generic webhook deliveries share the client code; only Slack
/// shows this fixed text in place of its URL.
fn webhook_provider_type(display: &str) -> &'static str {
    if display == SLACK_WEBHOOK_DISPLAY {
        "slack"
    } else {
        "webhook"
    }
}

async fn webhook_http_client(
    url: &str,
    limits: HttpLimits,
) -> std::result::Result<reqwest::Client, WebhookDeliveryError> {
    pinned_webhook_http_client(url, &webhook_url_display(url), limits).await
}

/// Why an outbound webhook client could not be built or a webhook delivery
/// failed. `url` is always the display form chosen by the caller, so a
/// credential-bearing URL (a Slack incoming webhook) is never echoed.
#[derive(Debug, thiserror::Error)]
pub enum WebhookDeliveryError {
    #[error("Invalid Slack webhook URL '{url}': it must start with {prefix}")]
    NotSlackWebhook {
        url: &'static str,
        prefix: &'static str,
    },

    #[error("Invalid webhook URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("Invalid webhook URL '{url}': URL has no resolvable port")]
    NoResolvablePort { url: String },

    #[error("Failed to build the HTTP client for webhook '{url}': {reason}")]
    ClientBuild { url: String, reason: String },

    #[error("{stage} for webhook '{url}': {reason}")]
    Request {
        stage: &'static str,
        url: String,
        reason: String,
        /// How far the request got; see [`RequestFailure`].
        failure: RequestFailure,
    },

    #[error(transparent)]
    TimedOut(#[from] DeliveryTimeout),
}

/// Build the hardened outbound client for `url`: SSRF-validated, DNS-pinned
/// to the addresses that passed validation, and with redirects disabled.
///
/// `display` is what error messages show in place of the URL, for callers
/// whose URL is itself a secret (a Slack incoming-webhook URL is the
/// credential).
async fn pinned_webhook_http_client(
    url: &str,
    display: &str,
    limits: HttpLimits,
) -> std::result::Result<reqwest::Client, WebhookDeliveryError> {
    let parsed = validate_external_url(url).map_err(|error| WebhookDeliveryError::InvalidUrl {
        url: display.to_string(),
        reason: error.to_string(),
    })?;
    let mut builder = limits
        .client_builder()
        .redirect(reqwest::redirect::Policy::none());

    if let Some(domain) = parsed
        .host_str()
        .filter(|host| host.parse::<std::net::IpAddr>().is_err())
    {
        let port = parsed.port_or_known_default().ok_or_else(|| {
            WebhookDeliveryError::NoResolvablePort {
                url: display.to_string(),
            }
        })?;
        let addrs = resolve_webhook_host(domain, port, display, limits.resolve()).await?;
        builder = builder.resolve_to_addrs(domain, &addrs);
    }

    builder
        .build()
        .map_err(|error| WebhookDeliveryError::ClientBuild {
            url: display.to_string(),
            reason: error.without_url().to_string(),
        })
}

/// Cloudflare Email Sending provider.
///
/// Delivers notification emails through Cloudflare's transactional Email
/// Sending API (`POST /accounts/{account_id}/email/sending/send`) instead of a
/// self-managed SMTP relay. The operator only needs to configure their
/// Cloudflare account id, an API token with the *Email Sending* permission, the
/// verified sender, and the list of recipients — everything else (HTML/text
/// rendering, subject) is derived from the notification itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudflareProvider {
    /// Cloudflare account id that owns the Email Sending configuration.
    pub account_id: String,
    /// Cloudflare API token with the Email Sending permission. Stored encrypted.
    pub api_token: String,
    /// Verified sender address (must belong to a domain configured for
    /// Cloudflare Email Sending, e.g. `welcome@infracf.example.com`).
    pub from_address: String,
    /// Optional human-friendly sender name shown in the recipient's inbox.
    #[serde(default)]
    pub from_name: Option<String>,
    /// Recipients that should receive the notification.
    pub to_addresses: Vec<String>,
    /// Override for the Cloudflare API base URL. Never serialized into stored
    /// config — it exists only so integration tests can point the provider at a
    /// local mock server. Production always uses [`Self::API_BASE`]; only this
    /// crate's own unit tests read it from a configuration.
    #[cfg_attr(not(test), serde(skip))]
    #[cfg_attr(test, serde(default, skip_serializing))]
    pub api_base: Option<String>,
}

impl CloudflareProvider {
    /// Cloudflare API base. Kept as an associated const so tests and call sites
    /// build the same URL.
    const API_BASE: &'static str = "https://api.cloudflare.com/client/v4";

    /// What a timeout names as the destination.
    const DESTINATION: &'static str = "the Cloudflare Email Sending API";

    /// Effective API base — the test override if set, otherwise the real one.
    fn api_base(&self) -> &str {
        self.api_base.as_deref().unwrap_or(Self::API_BASE)
    }

    fn send_endpoint(&self) -> String {
        format!(
            "{}/accounts/{}/email/sending/send",
            self.api_base(),
            self.account_id
        )
    }

    /// Build the `from` field for the Cloudflare payload.
    ///
    /// Cloudflare Email Sending accepts either a bare address string or a
    /// structured `{ "email", "name" }` object for a display name (the RFC 5322
    /// `Name <address>` *string* form is NOT parsed — it would be treated as a
    /// literal address). We emit the object form only when a name is set.
    fn sender_value(&self) -> serde_json::Value {
        match &self.from_name {
            Some(name) if !name.trim().is_empty() => serde_json::json!({
                "email": self.from_address,
                "name": name,
            }),
            _ => serde_json::json!(self.from_address),
        }
    }

    /// Plain-text fallback body. Cloudflare requires a `text` part alongside the
    /// HTML one, so derive a readable version from the notification.
    fn render_text_body(notification: &Notification) -> String {
        let mut body = format!("{}\n\n{}", notification.title, notification.text_body());
        let mut metadata = notification
            .metadata
            .iter()
            .filter(|(key, _)| is_human_visible_metadata_key(key, &notification.metadata))
            .peekable();
        if metadata.peek().is_some() {
            body.push_str("\n\n---\n");
            for (key, value) in metadata {
                body.push_str(&format!("{}: {}\n", key, value));
            }
        }
        body
    }

    /// POST a single rendered email to Cloudflare. Returns an error carrying the
    /// status and response body so failures are diagnosable from the logs.
    async fn post_email(
        &self,
        client: &reqwest::Client,
        to: &str,
        subject: &str,
        html: &str,
        text: &str,
        limits: HttpLimits,
    ) -> Result<()> {
        let payload = serde_json::json!({
            "to": to,
            "from": self.sender_value(),
            "subject": subject,
            "html": html,
            "text": text,
        });

        let response = client
            .post(self.send_endpoint())
            .bearer_auth(&self.api_token)
            .header("Content-Type", "application/json")
            .timeout(limits.request)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                match DeliveryTimeout::from_request(
                    "cloudflare",
                    Self::DESTINATION.to_string(),
                    limits,
                    &e,
                ) {
                    Some(timeout) => timeout.into(),
                    None => NotificationError::CloudflareRequest {
                        to: to.to_string(),
                        failure: RequestFailure::of(&e),
                        reason: e.without_url().to_string(),
                    },
                }
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = retry_after(response.headers());
            let body = response.text().await.unwrap_or_default();
            return Err(NotificationError::CloudflareRejected {
                to: to.to_string(),
                status: status.as_u16(),
                body,
                retry_after,
            });
        }

        Ok(())
    }

    /// Send one message per recipient, all of them within `total`.
    async fn send_within(
        &self,
        notification: &Notification,
        limits: HttpLimits,
        total: std::time::Duration,
    ) -> Result<()> {
        // Each message gets what is left of `total` when it is sent.
        let client = limits
            .client_builder()
            .build()
            .map_err(cloudflare_client_error)?;
        let deadline = Deadline::after(total);

        let priority_prefix = match notification.priority {
            NotificationPriority::Low => "[LOW] ",
            NotificationPriority::Normal => "",
            NotificationPriority::High => "[HIGH] ",
            NotificationPriority::Critical => "[CRITICAL] ",
        };
        let subject = format!("{}{}", priority_prefix, notification.title);

        // Reuse the shared notification email template unless the message is
        // already a full HTML document (matching EmailProvider's behaviour).
        let trimmed = notification.message.trim_start();
        let is_full_document = trimmed.starts_with("<!DOCTYPE")
            || trimmed.starts_with("<!doctype")
            || trimmed.starts_with("<html")
            || trimmed.starts_with("<HTML");
        let html = if is_full_document {
            notification.message.clone()
        } else {
            EmailProvider::render_notification_email(notification)
        };
        let text = Self::render_text_body(notification);

        // De-duplicate recipients while preserving determinism.
        let mut recipients = self.to_addresses.clone();
        recipients.sort();
        recipients.dedup();

        let mut last_err: Option<NotificationError> = None;
        let mut delivered = false;
        for addr in &recipients {
            let remaining = deadline.remaining();
            if remaining.is_zero() {
                let timeout = DeliveryTimeout {
                    provider_id: None,
                    provider_type: "cloudflare".to_string(),
                    activity: "sending to every recipient through",
                    destination: Self::DESTINATION.to_string(),
                    limit: deadline.limit(),
                    may_have_been_delivered: false,
                };
                error!(
                    "Not every recipient was sent the Cloudflare email: {}",
                    timeout
                );
                last_err.get_or_insert(timeout.into());
                break;
            }
            let limits = HttpLimits {
                request: limits.request.min(remaining),
                ..limits
            };
            match self
                .post_email(&client, addr, &subject, &html, &text, limits)
                .await
            {
                Ok(()) => delivered = true,
                Err(e) => {
                    error!("Failed to send Cloudflare email to {}: {}", addr, e);
                    last_err = Some(e.unless_unconfirmed(last_err));
                }
            }
        }

        // Surface a failure only if every recipient failed — partial delivery
        // still counts as a successful notification, consistent with SMTP.
        if !delivered {
            return Err(last_err.unwrap_or(NotificationError::CloudflareNoRecipients));
        }

        Ok(())
    }
}

fn cloudflare_client_error(error: reqwest::Error) -> NotificationError {
    NotificationError::HttpClientBuild {
        provider: "Cloudflare",
        reason: error.without_url().to_string(),
    }
}

#[async_trait]
impl NotificationProvider for CloudflareProvider {
    async fn initialize(&mut self, _db: Arc<DatabaseConnection>) -> Result<()> {
        if self.account_id.trim().is_empty() {
            return Err(NotificationError::CloudflareFieldEmpty {
                field: "account_id",
            });
        }
        if self.api_token.trim().is_empty() {
            return Err(NotificationError::CloudflareFieldEmpty { field: "api_token" });
        }
        if self.from_address.trim().is_empty() {
            return Err(NotificationError::CloudflareFieldEmpty {
                field: "from_address",
            });
        }
        if self.to_addresses.is_empty() {
            return Err(NotificationError::CloudflareNoRecipientsConfigured);
        }
        Ok(())
    }

    async fn send(&self, notification: &Notification) -> Result<()> {
        self.send_within(notification, HttpLimits::default(), RECIPIENTS_TIMEOUT)
            .await
    }

    async fn health_check(&self) -> Result<bool> {
        // Validate the API token via Cloudflare's documented token-verify
        // endpoint (`GET /user/tokens/verify`). This is a cheap, side-effect-free
        // check that fails fast on bad/expired credentials without sending a real
        // email. It is account-independent by design.
        let client = reqwest::Client::builder()
            .connect_timeout(HttpLimits::default().connect)
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(cloudflare_client_error)?;

        let url = format!("{}/user/tokens/verify", self.api_base());

        match client.get(url).bearer_auth(&self.api_token).send().await {
            Ok(response) => Ok(response.status().is_success()),
            Err(e) => {
                error!(
                    "Cloudflare provider health check failed: {}",
                    e.without_url()
                );
                Ok(false)
            }
        }
    }
}

/// Decide whether a metadata key should be shown in a human-facing render
/// (Slack fields, email rows). Webhook payloads and persisted metadata keep
/// every key — including raw numeric IDs — for correlation, since external
/// integrations may depend on them. This filter only trims what a person
/// reads: `_`-prefixed keys are channel-internal payloads (e.g. the email's
/// `_chart_svg`), and a `<prefix>_id` key is redundant once the same
/// metadata map already carries a `<prefix>_name` or `<prefix>_slug` twin.
fn is_human_visible_metadata_key(
    key: &str,
    metadata: &std::collections::HashMap<String, String>,
) -> bool {
    if key.starts_with('_') || key == "text_body" {
        return false;
    }
    if let Some(prefix) = key.strip_suffix("_id") {
        let has_readable_twin = metadata.contains_key(&format!("{prefix}_name"))
            || metadata.contains_key(&format!("{prefix}_slug"));
        if has_readable_twin {
            return false;
        }
    }
    true
}

/// Decide whether a metadata key becomes a Slack attachment field. Slack is
/// read by people scanning a channel, where a raw database ID carries no
/// meaning, so every `<prefix>_id` key is dropped — including ones without a
/// readable twin. Producers that want an entity identified in Slack must send
/// its `<prefix>_name` or `<prefix>_slug` (e.g. `project_slug`). The IDs still
/// reach webhook payloads and persisted metadata for correlation.
pub(crate) fn is_slack_visible_metadata_key(
    key: &str,
    metadata: &std::collections::HashMap<String, String>,
) -> bool {
    is_human_visible_metadata_key(key, metadata) && !key.ends_with("_id")
}

/// Turn a metadata key into a readable label: `project_slug` -> `Project Slug`.
pub(crate) fn metadata_label(key: &str) -> String {
    key.split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                None => String::new(),
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// HTML-encode the five characters that can break element structure or inject
/// new tags when user-controlled text is interpolated into an HTML template.
pub(crate) fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

/// Drop the request URL from a reqwest error before it is logged or
/// propagated. `reqwest::Error`'s `Display` embeds the full request URL
/// (`" for url (...)"`) whenever one is attached — for webhook-style
/// destinations (Slack incoming webhooks, Discord-style webhook URLs) that
/// URL IS the credential, so leaving it in triggers CWE-532 (secrets in
/// logs) the moment a delivery or health check fails.
fn webhook_request_error(
    stage: &'static str,
    display: String,
    limits: HttpLimits,
    error: reqwest::Error,
) -> WebhookDeliveryError {
    let provider_type = webhook_provider_type(&display);
    if let Some(timeout) =
        DeliveryTimeout::from_request(provider_type, display.clone(), limits, &error)
    {
        return timeout.into();
    }
    WebhookDeliveryError::Request {
        stage,
        url: display,
        failure: RequestFailure::of(&error),
        reason: error.without_url().to_string(),
    }
}

/// Escape Slack mrkdwn special characters so user-controlled text cannot inject
/// hyperlinks (`<url|text>`), `<!channel>` mention floods, `&entity;` refs, or
/// forge bold/italic/code/strikethrough formatting.
fn slack_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('*', "\\*")
        .replace('_', "\\_")
        .replace('`', "\\`")
        .replace('~', "\\~")
}

#[async_trait]
pub trait NotificationProvider: Send + Sync {
    async fn initialize(&mut self, db: Arc<DatabaseConnection>) -> Result<()>;
    async fn send(&self, notification: &Notification) -> Result<()>;
    async fn health_check(&self) -> Result<bool>;

    /// Sends an operator-triggered test notification and describes what was
    /// confirmed. Unlike [`NotificationProvider::send`], a test must fail on
    /// *any* undelivered destination, so the operator never reads success
    /// while part of the configuration is broken.
    async fn send_test(&self, notification: &Notification) -> Result<String> {
        self.send(notification).await?;
        Ok("Test notification sent successfully".to_string())
    }
}

const CLOUD_TITLE_MAX_CHARS: usize = 200;
const CLOUD_MESSAGE_MAX_CHARS: usize = 4_000;
const CLOUD_METADATA_VALUE_MAX_CHARS: usize = 256;
const CLOUD_METADATA_MAX_ENTRIES: usize = 3;
const CLOUD_METADATA_ALLOWLIST: &[&str] = &["environment", "event_kind", "resource_type"];

#[derive(Debug, thiserror::Error)]
pub enum CloudNotificationError {
    #[error("Could not create a private identifier for the managed notification")]
    Pseudonymization,
    /// It could not be reached, or it answered that it is busy or failing:
    /// the one failure the same notification is worth sending again after.
    #[error(
        "The managed notification provider could not be reached or is not accepting notifications now"
    )]
    Unavailable,
    #[error("The managed notification provider could not accept the notification")]
    Delivery,
    /// The notification was prepared for a link that is gone. The next one
    /// may be another account's, which it is not for.
    #[error("The instance was linked to Temps Cloud again since the notification was prepared")]
    LinkReplaced,
}

impl CloudNotificationError {
    /// What a failed send to Temps Cloud means. Only a backend that could not
    /// be reached or said it is busy or failing may accept the same request
    /// later; a rejected credential, a switched-off feature, a missing link
    /// and a refused payload stay as they are until somebody changes them.
    fn of(error: &temps_cloud::CloudServiceError) -> Self {
        if error.is_backend_unavailable() {
            Self::Unavailable
        } else if error.is_link_replaced() {
            Self::LinkReplaced
        } else {
            Self::Delivery
        }
    }
}

#[async_trait]
trait ManagedNotificationSender: Send + Sync {
    fn notifications_enabled(&self) -> bool;
    fn notifications_available(&self) -> bool;
    fn pseudonymize_notification_id(
        &self,
        notification_id: &str,
    ) -> std::result::Result<String, CloudNotificationError>;
    /// Send `request`, with the few quick attempts the client makes itself.
    async fn send_managed_notification(
        &self,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError>;
    /// The account the instance is linked to.
    fn account(&self) -> Option<String>;
    /// [`Self::send_managed_notification`] while `account` is linked.
    async fn send_managed_notification_to(
        &self,
        account: &str,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError>;
    /// Send `request` as one request, for a caller that makes the later
    /// attempts itself ([`cloud_retry`]). `request` was prepared for
    /// notification `notification_id`; a link made since does not take it.
    async fn send_managed_notification_once(
        &self,
        notification_id: &str,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError>;
}

#[async_trait]
impl ManagedNotificationSender for CloudService {
    fn notifications_enabled(&self) -> bool {
        self.link().notifications_enabled()
    }

    fn notifications_available(&self) -> bool {
        self.link().notifications_available()
    }

    fn pseudonymize_notification_id(
        &self,
        notification_id: &str,
    ) -> std::result::Result<String, CloudNotificationError> {
        self.link()
            .pseudonymize_notification_id(notification_id)
            .map_err(|_| CloudNotificationError::Pseudonymization)
    }

    async fn send_managed_notification(
        &self,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError> {
        self.send_notification(request)
            .await
            .map(|_| ())
            .map_err(|error| CloudNotificationError::of(&error))
    }

    fn account(&self) -> Option<String> {
        let link = self.link();
        link.is_linked()
            .then(|| link.tenant_id())
            .flatten()
            .map(|tenant| tenant.to_string())
    }

    async fn send_managed_notification_to(
        &self,
        account: &str,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError> {
        let Ok(tenant) = account.parse() else {
            return Err(CloudNotificationError::LinkReplaced);
        };
        self.send_notification_to(tenant, request)
            .await
            .map(|_| ())
            .map_err(|error| CloudNotificationError::of(&error))
    }

    async fn send_managed_notification_once(
        &self,
        notification_id: &str,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError> {
        self.send_notification_once(notification_id, request)
            .await
            .map(|_| ())
            .map_err(|error| CloudNotificationError::of(&error))
    }
}

/// The only managed provider exposed by OSS. Cloud owns all concrete sinks.
#[derive(Clone)]
pub struct TempsCloudProvider {
    cloud: Arc<dyn ManagedNotificationSender>,
    /// Send only while this account is linked.
    only_account: Option<String>,
}

fn bound_cloud_text(value: &str, max_chars: usize) -> String {
    let redacted = redact_sensitive_text(value.trim());
    if redacted.chars().count() <= max_chars {
        return redacted;
    }

    let mut bounded: String = redacted.chars().take(max_chars.saturating_sub(1)).collect();
    bounded.push('…');
    bounded
}

fn redact_sensitive_text(value: &str) -> String {
    let value = redact_url_credentials(value);
    let value = redact_secret_prefixes(&value);
    redact_key_value_secrets(&value)
}

fn redact_url_credentials(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut remaining = value;
    while let Some(scheme_index) = remaining.find("://") {
        let credential_start = scheme_index + 3;
        let tail = &remaining[credential_start..];
        let boundary = tail
            .find(|character: char| {
                character.is_whitespace() || matches!(character, '/' | '?' | '#')
            })
            .unwrap_or(tail.len());
        let Some(at_index) = tail[..boundary].find('@') else {
            output.push_str(&remaining[..credential_start]);
            remaining = tail;
            continue;
        };
        output.push_str(&remaining[..credential_start]);
        output.push_str("[redacted]@");
        remaining = &tail[at_index + 1..];
    }
    output.push_str(remaining);
    output
}

fn redact_secret_prefixes(value: &str) -> String {
    const PREFIXES: &[&str] = &[
        "bearer ", "sk-ant-", "sk-", "ghp_", "gho_", "glpat-", "xoxb-", "xoxp-",
    ];
    let lowercase = value.to_ascii_lowercase();
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;
    while cursor < value.len() {
        let earliest = PREFIXES
            .iter()
            .filter_map(|prefix| {
                lowercase[cursor..]
                    .find(prefix)
                    .map(|index| (cursor + index, prefix.len()))
            })
            .min_by_key(|(start, _)| *start);
        let Some((start, prefix_len)) = earliest else {
            output.push_str(&value[cursor..]);
            break;
        };
        output.push_str(&value[cursor..start]);
        output.push_str("[redacted]");
        let token_start = start + prefix_len;
        let end = value[token_start..]
            .find(|character: char| {
                character.is_whitespace() || matches!(character, ',' | ';' | '"' | '\'' | '&')
            })
            .map_or(value.len(), |offset| token_start + offset);
        cursor = end.max(token_start);
    }
    output
}

fn redact_key_value_secrets(value: &str) -> String {
    const KEYS: &[&str] = &[
        "api_key",
        "apikey",
        "authorization",
        "password",
        "passwd",
        "secret",
        "token",
    ];
    let lowercase = value.to_ascii_lowercase();
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;
    while cursor < value.len() {
        let candidate = KEYS
            .iter()
            .filter_map(|key| {
                lowercase[cursor..]
                    .find(key)
                    .map(|offset| (cursor + offset, *key))
            })
            .filter_map(|(start, key)| {
                let before_is_boundary = start == 0
                    || value[..start].chars().next_back().is_some_and(|character| {
                        !character.is_ascii_alphanumeric() && character != '_'
                    });
                let mut separator = start + key.len();
                while value[separator..]
                    .starts_with(|character: char| character.is_ascii_whitespace())
                {
                    separator += value[separator..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(0);
                }
                let has_separator = value[separator..].starts_with(['=', ':']);
                (before_is_boundary && has_separator).then_some((start, separator + 1))
            })
            .min_by_key(|(start, _)| *start);
        let Some((start, mut value_start)) = candidate else {
            output.push_str(&value[cursor..]);
            break;
        };
        while value[value_start..].starts_with(|character: char| {
            character.is_ascii_whitespace() || matches!(character, '"' | '\'')
        }) {
            value_start += value[value_start..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(0);
        }
        let value_end = value[value_start..]
            .find(|character: char| {
                character.is_whitespace() || matches!(character, ',' | ';' | '"' | '\'' | '&')
            })
            .map_or(value.len(), |offset| value_start + offset);
        output.push_str(&value[cursor..value_start]);
        output.push_str("[redacted]");
        cursor = value_end.max(start + 1);
    }
    output
}

fn cloud_metadata(notification: &Notification) -> BTreeMap<String, String> {
    notification
        .metadata
        .iter()
        .filter(|(key, _)| CLOUD_METADATA_ALLOWLIST.contains(&key.as_str()))
        .take(CLOUD_METADATA_MAX_ENTRIES)
        .map(|(key, value)| {
            (
                key.clone(),
                bound_cloud_text(value, CLOUD_METADATA_VALUE_MAX_CHARS),
            )
        })
        .collect()
}

impl TempsCloudProvider {
    /// What Temps Cloud is sent for `notification`. Its
    /// `source_notification_id` is the notification's ID keyed with the
    /// link's credential: the same for every send of one notification through
    /// one link, and Temps Cloud keeps one notification for each. That is
    /// what makes sending it again safe.
    fn request(
        &self,
        notification: &Notification,
    ) -> std::result::Result<ManagedNotificationRequest, CloudNotificationError> {
        let severity = match notification.effective_severity() {
            NotificationSeverity::Debug => ManagedNotificationSeverity::Debug,
            NotificationSeverity::Info => ManagedNotificationSeverity::Info,
            NotificationSeverity::Warning => ManagedNotificationSeverity::Warning,
            NotificationSeverity::Error => ManagedNotificationSeverity::Error,
            NotificationSeverity::Critical => ManagedNotificationSeverity::Critical,
            NotificationSeverity::Emergency => ManagedNotificationSeverity::Emergency,
        };
        Ok(ManagedNotificationRequest {
            source_notification_id: self.cloud.pseudonymize_notification_id(&notification.id)?,
            title: bound_cloud_text(&notification.title, CLOUD_TITLE_MAX_CHARS),
            message: bound_cloud_text(notification.text_body(), CLOUD_MESSAGE_MAX_CHARS),
            severity,
            metadata: cloud_metadata(notification),
        })
    }

    /// Send `request`, prepared by [`Self::request`] for notification
    /// `notification_id`, as one request: for [`cloud_retry`], which makes
    /// the later attempts with the same one.
    async fn send_once(
        &self,
        notification_id: &str,
        request: &ManagedNotificationRequest,
    ) -> std::result::Result<(), CloudNotificationError> {
        self.cloud
            .send_managed_notification_once(notification_id, request)
            .await
    }

    /// Whether the instance is linked and its notifications are switched on.
    fn can_send(&self) -> bool {
        self.cloud.notifications_enabled() && self.cloud.notifications_available()
    }
}

#[async_trait]
impl NotificationProvider for TempsCloudProvider {
    async fn initialize(&mut self, _db: Arc<DatabaseConnection>) -> Result<()> {
        Ok(())
    }

    async fn send(&self, notification: &Notification) -> Result<()> {
        let request = self.request(notification)?;
        match &self.only_account {
            Some(account) => {
                self.cloud
                    .send_managed_notification_to(account, &request)
                    .await?
            }
            None => self.cloud.send_managed_notification(&request).await?,
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<bool> {
        Ok(self.cloud.notifications_available())
    }
}

/// The users with the administrator role. A deleted account keeps its role for
/// when it is restored, and is not one of them until then.
async fn admin_users(db: &DatabaseConnection) -> Result<Vec<users::Model>> {
    // First get the admin role
    let admin_role = roles::Entity::find()
        .filter(roles::Column::Name.eq(RoleType::Admin.as_str()))
        .one(db)
        .await
        .map_err(|e| {
            error!("Failed to get admin role: {}", e);
            NotificationError::database("get admin role")(e)
        })?
        .ok_or(NotificationError::AdminRoleNotFound)?;

    // Then get all users with admin role through user_roles join
    let admin_users = users::Entity::find()
        .join(JoinType::InnerJoin, users::Relation::UserRoles.def())
        .filter(user_roles::Column::RoleId.eq(admin_role.id))
        .filter(users::Column::DeletedAt.is_null())
        .all(db)
        .await
        .map_err(|e| {
            error!("Failed to get admin users: {}", e);
            NotificationError::database("get admin users")(e)
        })?;

    Ok(admin_users)
}

impl EmailProvider {
    fn smtp_transport_error(&self, error: lettre::transport::smtp::Error) -> NotificationError {
        NotificationError::SmtpTransport {
            smtp_host: self.smtp_host.clone(),
            smtp_port: self.smtp_port,
            reason: error.to_string(),
        }
    }

    fn sender_mailbox(&self, address: &str) -> Result<Mailbox> {
        let parsed = address
            .parse()
            .map_err(
                |e: lettre::address::AddressError| NotificationError::InvalidSender {
                    address: address.to_string(),
                    reason: e.to_string(),
                },
            )?;
        Ok(Mailbox::new(self.from_name.clone(), parsed))
    }

    fn initialize_mailer(&mut self, db: Arc<DatabaseConnection>, limits: SmtpLimits) -> Result<()> {
        let credentials = match (&self.username, &self.password) {
            (Some(username), Some(password)) if !username.is_empty() => {
                Some(Credentials::new(username.clone(), password.clone()))
            }
            _ => None,
        };
        let tls = match self.tls_mode {
            TlsMode::None => Tls::None,
            // Upgrade the plain connection, or refuse to send without TLS.
            TlsMode::Starttls if self.starttls_required => Tls::Required(self.tls_parameters()?),
            // Upgrade it only if the server offers to.
            TlsMode::Starttls => Tls::Opportunistic(self.tls_parameters()?),
            // TLS from the first byte (SMTPS).
            TlsMode::Tls => Tls::Wrapper(self.tls_parameters()?),
        };
        self.mailer = Some(SmtpMailer {
            host: self.smtp_host.clone(),
            port: self.smtp_port,
            tls,
            credentials,
            limits,
        });
        self.db = db;

        Ok(())
    }

    /// Self-signed certificates are accepted when configured, and always for a
    /// server on this machine.
    fn tls_parameters(&self) -> Result<TlsParameters> {
        let accept_invalid = self.accept_invalid_certs
            || self.smtp_host == "localhost"
            || self.smtp_host == "127.0.0.1";
        TlsParametersBuilder::new(self.smtp_host.clone())
            .dangerous_accept_invalid_certs(accept_invalid)
            .dangerous_accept_invalid_hostnames(accept_invalid)
            .build()
            .map_err(|e| self.smtp_transport_error(e))
    }

    /// Sends one message per recipient and records which ones the SMTP
    /// server accepted. Per-recipient failures are collected, not returned.
    async fn deliver(&self, notification: &Notification) -> Result<EmailDeliveryReport> {
        // Combine configured addresses and admin emails into a single list
        let mut all_recipients = self.to_addresses.clone();
        all_recipients.extend(admin_addresses(&self.db, ADMIN_LOOKUP_TIMEOUT).await);
        self.deliver_to(notification, all_recipients).await
    }

    /// Send `notification` to exactly `recipients`: not the configured
    /// `to_addresses` and not the administrators unless they are listed.
    /// Used to tell the recipients a channel change took away without
    /// telling the ones it kept.
    async fn send_only_to(
        &self,
        notification: &Notification,
        recipients: Vec<String>,
    ) -> Result<()> {
        let report = self.deliver_to(notification, recipients).await?;
        self.delivery_result(&report, false)?;
        Ok(())
    }

    async fn deliver_to(
        &self,
        notification: &Notification,
        mut all_recipients: Vec<String>,
    ) -> Result<EmailDeliveryReport> {
        let mailer = self
            .mailer
            .as_ref()
            .ok_or(NotificationError::EmailProviderNotInitialized)?;

        let priority_prefix = match notification.priority {
            NotificationPriority::Low => "[LOW] ",
            NotificationPriority::Normal => "",
            NotificationPriority::High => "[HIGH] ",
            NotificationPriority::Critical => "[CRITICAL] ",
        };

        let from = self.sender_mailbox(&self.from_address)?;

        // If the notification message is already a full HTML document, send it
        // as-is. Otherwise wrap it in the standard notification email template.
        let trimmed = notification.message.trim_start();
        let is_full_document = trimmed.starts_with("<!DOCTYPE")
            || trimmed.starts_with("<!doctype")
            || trimmed.starts_with("<html")
            || trimmed.starts_with("<HTML");
        let email_body = if is_full_document {
            notification.message.clone()
        } else {
            Self::render_notification_email(notification)
        };

        // Remove duplicates
        all_recipients.sort();
        all_recipients.dedup();

        // Send individual emails to each recipient
        let mut report = EmailDeliveryReport::default();
        let mut session = mailer.session();
        for addr in &all_recipients {
            match addr.parse::<Mailbox>() {
                Ok(to_mailbox) => {
                    let email_msg = Message::builder()
                        .from(from.clone())
                        .to(to_mailbox)
                        .subject(format!("{}{}", priority_prefix, notification.title))
                        .header(ContentType::TEXT_HTML)
                        .body(email_body.clone())
                        .map_err(|_| NotificationError::EmailBuild {
                            recipient: "a notification recipient".into(),
                            reason: "could not construct the notification message".into(),
                        })?;

                    report.record(session.send(&email_msg).await);
                }
                Err(_) => report.invalid += 1,
            }
        }
        session.finish();

        Ok(report)
    }

    /// Maps a delivery report onto the provider contract. With
    /// `require_all`, any recipient the SMTP server refused is an error
    /// (provider tests); otherwise only a send that reached nobody is.
    ///
    /// A recipient whose send timed out counts as not reached, even when the
    /// server may have accepted the message without saying so: the caller's
    /// retry can then deliver it twice, which beats never.
    fn delivery_result(&self, report: &EmailDeliveryReport, require_all: bool) -> Result<()> {
        if report.attempted() == 0 {
            return Err(EmailDeliveryError::NoRecipients {
                smtp_host: self.smtp_host.clone(),
                smtp_port: self.smtp_port,
            }
            .into());
        }
        if report.accepted == 0 {
            if let Some(timeout) = &report.timeout {
                return Err(timeout.clone().into());
            }
            return Err(EmailDeliveryError::AllRecipientsFailed {
                smtp_host: self.smtp_host.clone(),
                smtp_port: self.smtp_port,
                tls_mode: self.tls_mode.to_string(),
                attempted: report.attempted(),
                failures: report.describe_failures(),
                may_pass: report.refused > report.refused_for_good,
            }
            .into());
        }
        if report.accepted < report.attempted() {
            let partial = EmailDeliveryError::PartialDelivery {
                smtp_host: self.smtp_host.clone(),
                smtp_port: self.smtp_port,
                accepted: report.accepted,
                attempted: report.attempted(),
                failures: report.describe_failures(),
            };
            if require_all {
                return Err(partial.into());
            }
            // A real alert reached some recipients; resending would duplicate
            // it for them, so it counts as delivered but is logged loudly.
            warn!("{}", partial);
        }
        Ok(())
    }
}

#[async_trait]
impl NotificationProvider for EmailProvider {
    async fn initialize(&mut self, db: Arc<DatabaseConnection>) -> Result<()> {
        self.initialize_mailer(db, SmtpLimits::default())
    }

    async fn send(&self, notification: &Notification) -> Result<()> {
        let report = self.deliver(notification).await?;
        self.delivery_result(&report, false)?;
        Ok(())
    }

    async fn send_test(&self, notification: &Notification) -> Result<String> {
        let report = self.deliver(notification).await?;
        self.delivery_result(&report, true)?;
        // SMTP acceptance is all Temps can observe; the receiving mail server
        // may still bounce or spam-filter the message afterwards.
        Ok(format!(
            "SMTP server {}:{} accepted the test message for {} recipient(s). \
             Check the inbox (and spam folder) to confirm final delivery.",
            self.smtp_host, self.smtp_port, report.accepted
        ))
    }

    async fn health_check(&self) -> Result<bool> {
        EmailProvider::email_health_check(self).await
    }
}

impl EmailProvider {
    /// Send a transactional email to explicit recipients.
    ///
    /// Unlike [`NotificationProvider::send`], this does NOT pull in the
    /// configured `to_addresses` or admin users — it delivers only to the
    /// addresses passed in (e.g. the user who requested a password reset).
    /// The From defaults to the provider's configured sender unless
    /// `from_override` is supplied. The body is sent as-is when it's a full
    /// HTML document, matching the notification send-path behaviour.
    async fn send_to(
        &self,
        recipients: &[String],
        subject: &str,
        html_body: &str,
        from_override: Option<&str>,
    ) -> Result<()> {
        let mailer = self
            .mailer
            .as_ref()
            .ok_or(NotificationError::EmailProviderNotInitialized)?;

        let from_address = from_override.unwrap_or(&self.from_address);
        let from = self.sender_mailbox(from_address)?;

        if recipients.is_empty() {
            return Err(NotificationError::NoTransactionalRecipient);
        }

        let mut session = mailer.session();
        let mut last_err: Option<NotificationError> = None;
        let mut delivered = false;
        for addr in recipients {
            let to_mailbox = match addr.parse::<Mailbox>() {
                Ok(m) => m,
                Err(e) => {
                    error!("Invalid transactional email recipient {}: {}", addr, e);
                    let invalid = NotificationError::InvalidRecipient {
                        address: addr.clone(),
                        reason: e.to_string(),
                    };
                    last_err = Some(invalid.unless_unconfirmed(last_err));
                    continue;
                }
            };

            let email_msg = Message::builder()
                .from(from.clone())
                .to(to_mailbox)
                .subject(subject)
                .header(ContentType::TEXT_HTML)
                .body(html_body.to_string())
                .map_err(|e| NotificationError::EmailBuild {
                    recipient: addr.clone(),
                    reason: e.to_string(),
                })?;

            match session.send(&email_msg).await {
                Ok(()) => delivered = true,
                Err(e) => {
                    error!("Failed to send transactional email to {}: {}", addr, e);
                    let e = match e {
                        SmtpSendError::TimedOut(timeout) => timeout.into(),
                        e @ (SmtpSendError::Refused(_)
                        | SmtpSendError::RefusedThenSilent
                        | SmtpSendError::Unresolved { .. }) => NotificationError::SmtpSend {
                            address: addr.clone(),
                            reason: e.to_string(),
                        },
                    };
                    last_err = Some(e.unless_unconfirmed(last_err));
                }
            }
        }
        session.finish();

        if delivered {
            Ok(())
        } else {
            Err(last_err.unwrap_or(NotificationError::TransactionalUndelivered))
        }
    }

    fn render_notification_email(notification: &Notification) -> String {
        let (accent_color, bg_color, icon, label) = match notification.priority {
            NotificationPriority::Low => ("#6b7280", "#f9fafb", "&#8505;", "Info"),
            NotificationPriority::Normal => ("#2563eb", "#eff6ff", "&#9432;", "Notice"),
            NotificationPriority::High => ("#d97706", "#fffbeb", "&#9888;", "Warning"),
            NotificationPriority::Critical => ("#dc2626", "#fef2f2", "&#128680;", "Critical"),
        };

        // Inline chart (e.g. an OTel metric-alert's recent series) carried as a
        // reserved `_chart_svg` key and rendered raw. `_`-prefixed keys are
        // channel payloads — never shown as plain detail rows.
        let chart_html = notification
            .metadata
            .get("_chart_svg")
            .map(|svg| {
                format!(
                    r#"<tr><td colspan="2" style="padding: 20px 0 0;">{}</td></tr>"#,
                    svg
                )
            })
            .unwrap_or_default();

        // Optional CTA button carried as reserved `_action_url`/`_action_label`
        // keys (e.g. "View error details" linking to the error group page).
        let action_html = notification
            .metadata
            .get("_action_url")
            .map(|url| {
                let label = notification
                    .metadata
                    .get("_action_label")
                    .map(String::as_str)
                    .unwrap_or("View details");
                format!(
                    r#"<tr><td style="padding: 24px 0 0;">
                        <a href="{}" style="display: inline-block; padding: 10px 20px; background: {}; border-radius: 6px; color: #ffffff; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif; font-size: 14px; font-weight: 600; text-decoration: none;">{}</a>
                    </td></tr>"#,
                    html_escape(url),
                    accent_color,
                    html_escape(label)
                )
            })
            .unwrap_or_default();

        let visible_metadata: Vec<(&String, &String)> = notification
            .metadata
            .iter()
            .filter(|(k, _)| is_human_visible_metadata_key(k, &notification.metadata))
            .collect();
        let metadata_html = if visible_metadata.is_empty() {
            String::new()
        } else {
            let rows: String = visible_metadata
                .iter()
                .map(|(k, v)| {
                    let label = metadata_label(k);
                    format!(
                        r#"<tr>
                            <td style="padding: 8px 12px; color: #6b7280; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif; font-size: 13px; white-space: nowrap; vertical-align: top;">{}</td>
                            <td style="padding: 8px 12px; color: #1f2937; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif; font-size: 13px; word-break: break-all;">{}</td>
                        </tr>"#,
                        html_escape(&label), html_escape(v)
                    )
                })
                .collect();

            format!(
                r#"<tr><td colspan="2" style="padding: 0;">
                    <table width="100%" cellpadding="0" cellspacing="0" style="margin-top: 24px; border-top: 1px solid #e5e7eb;">
                        <tr><td style="padding: 16px 0 8px; color: #374151; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif; font-size: 12px; font-weight: 600; text-transform: uppercase; letter-spacing: 0.05em;">Details</td></tr>
                        <tr><td style="padding: 0;">
                            <table width="100%" cellpadding="0" cellspacing="0" style="background: #f9fafb; border-radius: 6px;">
                                {}
                            </table>
                        </td></tr>
                    </table>
                </td></tr>"#,
                rows
            )
        };

        // Always escape the message as plain text, then convert newlines to <br>.
        // Escape must happen first so the literal <br> tags we insert are not
        // themselves escaped in a subsequent pass.
        let message_html = html_escape(&notification.message).replace('\n', "<br>");
        let title_html = html_escape(&notification.title);

        format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>{title}</title>
</head>
<body style="margin: 0; padding: 0; background-color: #f3f4f6; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif; -webkit-font-smoothing: antialiased;">
    <table width="100%" cellpadding="0" cellspacing="0" style="background-color: #f3f4f6; padding: 32px 16px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;">
        <tr><td align="center" style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;">
            <table width="600" cellpadding="0" cellspacing="0" style="max-width: 600px; width: 100%;">
                <!-- Header -->
                <tr><td style="padding: 24px 32px; background: #0f172a; border-radius: 8px 8px 0 0;">
                    <table width="100%" cellpadding="0" cellspacing="0">
                        <tr>
                            <td style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 18px; font-weight: 700; color: #ffffff; letter-spacing: -0.02em;">Temps</td>
                            <td align="right" style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #94a3b8;">{timestamp}</td>
                        </tr>
                    </table>
                </td></tr>

                <!-- Priority Badge -->
                <tr><td style="padding: 24px 32px 0; background: #ffffff; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;">
                    <table cellpadding="0" cellspacing="0">
                        <tr><td style="padding: 4px 12px; background: {bg_color}; border: 1px solid {accent_color}22; border-radius: 100px;">
                            <span style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; font-weight: 600; color: {accent_color};">{icon} {label}</span>
                        </td></tr>
                    </table>
                </td></tr>

                <!-- Title -->
                <tr><td style="padding: 12px 32px 0; background: #ffffff; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;">
                    <h1 style="margin: 0; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 20px; font-weight: 600; color: #111827; line-height: 1.4;">{title}</h1>
                </td></tr>

                <!-- Message Body -->
                <tr><td style="padding: 16px 32px 24px; background: #ffffff; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;">
                    <table width="100%" cellpadding="0" cellspacing="0">
                        <tr><td style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 14px; color: #374151; line-height: 1.7;">
                            {message}
                        </td></tr>
                        {chart}
                        {metadata}
                        {action}
                    </table>
                </td></tr>

                <!-- Footer -->
                <tr><td style="padding: 16px 32px; background: #f9fafb; border-top: 1px solid #e5e7eb; border-radius: 0 0 8px 8px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;">
                    <table width="100%" cellpadding="0" cellspacing="0">
                        <tr>
                            <td style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #9ca3af;">Sent by Temps &middot; Self-hosted PaaS</td>
                            <td align="right" style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #9ca3af;">{priority} priority</td>
                        </tr>
                    </table>
                </td></tr>
            </table>
        </td></tr>
    </table>
</body>
</html>"#,
            title = title_html,
            timestamp = notification.timestamp.format("%b %d, %Y at %H:%M UTC"),
            accent_color = accent_color,
            bg_color = bg_color,
            icon = icon,
            label = label,
            message = message_html,
            chart = chart_html,
            metadata = metadata_html,
            action = action_html,
            priority = notification.priority,
        )
    }

    async fn email_health_check(&self) -> Result<bool> {
        let Some(mailer) = &self.mailer else {
            return Ok(false);
        };

        // First, prove the SMTP connection itself works. If this fails we
        // return Ok(false) (the contract of health_check) rather than bubble
        // an error — operators see "provider unhealthy" instead of a 500.
        let mut session = mailer.session();
        if let Err(e) = session.check().await {
            error!(
                "Email provider health check failed at connection stage ({}): {}",
                self.smtp_host, e
            );
            return Ok(false);
        }

        // The send-path needs at least one recipient. Connection-only success
        // is still a useful signal, so we report healthy without bouncing an
        // unaddressable email.
        let Some(recipient) = self.to_addresses.first() else {
            session.finish();
            return Ok(true);
        };
        let to_mailbox = match recipient.parse::<Mailbox>() {
            Ok(m) => m,
            Err(e) => {
                error!(
                    "Health check skipped send: recipient '{}' is not a valid email: {}",
                    recipient, e
                );
                // The connection is fine; the misconfiguration is on the recipient list.
                session.finish();
                return Ok(true);
            }
        };

        let from = self.sender_mailbox(&self.from_address)?;
        let timestamp = chrono::Utc::now()
            .format("%b %d, %Y at %H:%M UTC")
            .to_string();
        // Best-effort identifier of which Temps instance sent the email.
        // `TEMPS_HOSTNAME` is set by the deploy scripts; falls back to the
        // public address if configured, then a generic label.
        #[allow(
            clippy::disallowed_methods,
            reason = "legacy runtime env config; follow-up: move to a DB-backed setting (P0.7 follow-up). TEMPS_HOSTNAME / TEMPS_PUBLIC_HOSTNAME"
        )]
        let host = std::env::var("TEMPS_HOSTNAME")
            .or_else(|_| std::env::var("TEMPS_PUBLIC_HOSTNAME"))
            .unwrap_or_else(|_| "temps instance".to_string());

        let subject = "[Temps] Notification provider health check";
        let plain_body = format!(
            "Temps notification provider health check\n\
             \n\
             This is an automated message confirming that the email notification provider \
             is reachable and authorised to send mail.\n\
             \n\
             Sent from:  {host}\n\
             SMTP host:  {smtp_host}:{smtp_port}\n\
             From:       {from_address}\n\
             Timestamp:  {timestamp}\n\
             \n\
             If you didn't expect this email, an operator triggered a health check from \
             the Temps notifications dashboard. No action is required.\n",
            host = host,
            smtp_host = self.smtp_host,
            smtp_port = self.smtp_port,
            from_address = self.from_address,
            timestamp = timestamp,
        );
        let html_body = Self::render_health_check_email(
            &host,
            &self.smtp_host,
            self.smtp_port,
            &self.from_address,
            &timestamp,
        );

        let message = Message::builder()
            .from(from)
            .to(to_mailbox)
            .subject(subject)
            .multipart(
                MultiPart::alternative()
                    .singlepart(
                        SinglePart::builder()
                            .header(ContentType::TEXT_PLAIN)
                            .body(plain_body),
                    )
                    .singlepart(
                        SinglePart::builder()
                            .header(ContentType::TEXT_HTML)
                            .body(html_body),
                    ),
            )
            .map_err(|e| NotificationError::EmailBuild {
                recipient: recipient.clone(),
                reason: e.to_string(),
            })?;

        match session.send(&message).await {
            Ok(()) => {
                session.finish();
                Ok(true)
            }
            Err(e) => {
                error!(
                    "Email provider health check failed at send stage ({} → {}): {}",
                    self.smtp_host, recipient, e
                );
                Ok(false)
            }
        }
    }

    /// Render the HTML body for the health-check email. Visually matches the
    /// regular notification template (`render_notification_email`) so it lands
    /// in the inbox looking like a real Temps message rather than a debug ping.
    fn render_health_check_email(
        host: &str,
        smtp_host: &str,
        smtp_port: u16,
        from_address: &str,
        timestamp: &str,
    ) -> String {
        // "Info" priority palette — same colors as NotificationPriority::Normal.
        let accent_color = "#2563eb";
        let bg_color = "#eff6ff";
        format!(
            r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Notification provider health check</title>
</head>
<body style="margin: 0; padding: 0; background-color: #f3f4f6; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif; -webkit-font-smoothing: antialiased;">
    <table width="100%" cellpadding="0" cellspacing="0" style="background-color: #f3f4f6; padding: 32px 16px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;">
        <tr><td align="center">
            <table width="600" cellpadding="0" cellspacing="0" style="max-width: 600px; width: 100%;">
                <!-- Header -->
                <tr><td style="padding: 24px 32px; background: #0f172a; border-radius: 8px 8px 0 0;">
                    <table width="100%" cellpadding="0" cellspacing="0">
                        <tr>
                            <td style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 18px; font-weight: 700; color: #ffffff; letter-spacing: -0.02em;">Temps</td>
                            <td align="right" style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #94a3b8;">{timestamp}</td>
                        </tr>
                    </table>
                </td></tr>

                <!-- Status Badge -->
                <tr><td style="padding: 24px 32px 0; background: #ffffff;">
                    <table cellpadding="0" cellspacing="0">
                        <tr><td style="padding: 4px 12px; background: {bg_color}; border: 1px solid {accent_color}22; border-radius: 100px;">
                            <span style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; font-weight: 600; color: {accent_color};">&#9432; Health check</span>
                        </td></tr>
                    </table>
                </td></tr>

                <!-- Title -->
                <tr><td style="padding: 12px 32px 0; background: #ffffff;">
                    <h1 style="margin: 0; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 20px; font-weight: 600; color: #111827; line-height: 1.4;">Notification provider is reachable</h1>
                </td></tr>

                <!-- Message -->
                <tr><td style="padding: 16px 32px 8px; background: #ffffff;">
                    <p style="margin: 0; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 14px; color: #374151; line-height: 1.7;">
                        Your Temps instance just verified that this email notification provider can authenticate against the SMTP relay and deliver mail to the configured recipients. No action is required &mdash; if you didn&rsquo;t trigger this check from the dashboard, you can safely ignore the message.
                    </p>
                </td></tr>

                <!-- Connection details -->
                <tr><td style="padding: 12px 32px 24px; background: #ffffff;">
                    <table width="100%" cellpadding="0" cellspacing="0" style="background: #f9fafb; border: 1px solid #e5e7eb; border-radius: 6px;">
                        <tr>
                            <td style="padding: 10px 14px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #6b7280; white-space: nowrap; vertical-align: top; width: 110px;">Instance</td>
                            <td style="padding: 10px 14px; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 13px; color: #111827; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; word-break: break-all;">{host}</td>
                        </tr>
                        <tr>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #6b7280; white-space: nowrap; vertical-align: top;">SMTP relay</td>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 13px; color: #111827; word-break: break-all;">{smtp_host}:{smtp_port}</td>
                        </tr>
                        <tr>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #6b7280; white-space: nowrap; vertical-align: top;">From</td>
                            <td style="padding: 10px 14px; border-top: 1px solid #e5e7eb; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 13px; color: #111827; word-break: break-all;">{from_address}</td>
                        </tr>
                    </table>
                </td></tr>

                <!-- Footer -->
                <tr><td style="padding: 16px 32px; background: #f9fafb; border-top: 1px solid #e5e7eb; border-radius: 0 0 8px 8px;">
                    <table width="100%" cellpadding="0" cellspacing="0">
                        <tr>
                            <td style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #9ca3af;">Sent by Temps &middot; Self-hosted PaaS</td>
                            <td align="right" style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; font-size: 12px; color: #9ca3af;">Automated health check</td>
                        </tr>
                    </table>
                </td></tr>
            </table>
        </td></tr>
    </table>
</body>
</html>"#,
            host = host,
            smtp_host = smtp_host,
            smtp_port = smtp_port,
            from_address = from_address,
            timestamp = timestamp,
            accent_color = accent_color,
            bg_color = bg_color,
        )
    }
}

/// Only Slack's own incoming-webhook host is accepted for the Slack provider.
const SLACK_WEBHOOK_PREFIX: &str = "https://hooks.slack.com/";

/// Shown in errors instead of the Slack webhook URL, which is the credential.
const SLACK_WEBHOOK_DISPLAY: &str = "https://hooks.slack.com/services/***";

impl SlackProvider {
    /// The hardened client every Slack request goes through: host allowlist,
    /// SSRF validation of the resolved addresses, DNS pinning to them, and no
    /// redirect following -- the same guarantees as the generic webhook
    /// provider rather than a bare `reqwest::Client::new()`.
    async fn http_client(&self) -> std::result::Result<reqwest::Client, WebhookDeliveryError> {
        if !self.webhook_url.starts_with(SLACK_WEBHOOK_PREFIX) {
            return Err(WebhookDeliveryError::NotSlackWebhook {
                url: SLACK_WEBHOOK_DISPLAY,
                prefix: SLACK_WEBHOOK_PREFIX,
            });
        }
        pinned_webhook_http_client(
            &self.webhook_url,
            SLACK_WEBHOOK_DISPLAY,
            HttpLimits::default(),
        )
        .await
    }

    /// Build and post the Slack payload with an already-constructed client.
    /// Production goes through [`Self::http_client`] via `send`; tests pass a
    /// plain client so they can target a local mock server.
    async fn send_with_client(
        &self,
        client: &reqwest::Client,
        notification: &Notification,
    ) -> std::result::Result<(), WebhookDeliveryError> {
        let request_error = |stage: &'static str, error: reqwest::Error| {
            webhook_request_error(
                stage,
                SLACK_WEBHOOK_DISPLAY.to_string(),
                HttpLimits::default(),
                error,
            )
        };
        let color = match notification.notification_type {
            NotificationType::Info => "#0088cc",
            NotificationType::Warning => "#ffa500",
            NotificationType::Error => "#ff0000",
            NotificationType::Alert => "#ff0000",
        };

        let metadata_fields = notification
            .metadata
            .iter()
            .filter(|(k, _)| is_slack_visible_metadata_key(k, &notification.metadata))
            .map(|(k, v)| {
                serde_json::json!({
                    "title": slack_escape(&metadata_label(k)),
                    "value": slack_escape(v),
                    "short": true
                })
            })
            .collect::<Vec<_>>();

        let safe_title = slack_escape(&notification.title);
        let safe_message = slack_escape(notification.text_body());
        let payload = serde_json::json!({
            "attachments": [{
                "color": color,
                "title": safe_title,
                "text": safe_message,
                "fields": metadata_fields,
                "footer": format!("Priority: {:?} | Type: {:?}", notification.priority, notification.notification_type)
            }]
        });
        let response = client
            .post(&self.webhook_url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| request_error("Slack webhook request failed", e))?;
        let answered = RequestFailure::Answered {
            status: response.status().as_u16(),
            retry_after: retry_after(response.headers()),
        };
        response
            .error_for_status()
            .map_err(|e| WebhookDeliveryError::Request {
                stage: "Slack webhook rejected the request",
                url: SLACK_WEBHOOK_DISPLAY.to_string(),
                reason: e.without_url().to_string(),
                failure: answered,
            })?;

        Ok(())
    }
}

#[async_trait]
impl NotificationProvider for SlackProvider {
    async fn initialize(&mut self, _db: Arc<DatabaseConnection>) -> Result<()> {
        // Validate webhook URL format
        if !self.webhook_url.starts_with(SLACK_WEBHOOK_PREFIX) {
            return Err(NotificationError::InvalidSlackWebhook);
        }
        Ok(())
    }

    async fn send(&self, notification: &Notification) -> Result<()> {
        let client = self.http_client().await?;
        Ok(self.send_with_client(&client, notification).await?)
    }

    async fn health_check(&self) -> Result<bool> {
        let client = match self.http_client().await {
            Ok(client) => client,
            Err(e) => {
                error!("Slack provider health check failed: {}", e);
                return Ok(false);
            }
        };

        let test_payload = serde_json::json!({ "text": "Health check" });

        match client
            .post(&self.webhook_url)
            .json(&test_payload)
            .send()
            .await
        {
            Ok(response) => Ok(response.status().is_success()),
            Err(e) => {
                error!("Slack provider health check failed: {}", e.without_url());
                Ok(false)
            }
        }
    }
}

impl WebhookProvider {
    /// The configured request timeout. Clamped to what the API accepts, for a
    /// value stored before that range was enforced.
    fn limits(&self) -> HttpLimits {
        HttpLimits::with_request(std::time::Duration::from_secs(
            self.timeout_secs
                .clamp(MIN_WEBHOOK_TIMEOUT_SECS, MAX_WEBHOOK_TIMEOUT_SECS),
        ))
    }

    /// Everything about the configuration that can be checked without the
    /// network.
    fn validate_method(&self) -> Result<()> {
        if !WEBHOOK_METHODS.contains(&self.method.to_uppercase().as_str()) {
            return Err(NotificationError::InvalidWebhookMethod {
                method: self.method.clone(),
            });
        }
        Ok(())
    }

    /// Production supplies an SSRF-checked client; tests can inspect delivery
    /// against a local mock server without weakening the production checks.
    async fn send_with_client(
        &self,
        client: &reqwest::Client,
        notification: &Notification,
    ) -> Result<()> {
        // Build the payload with all notification data. `_`-prefixed keys are
        // channel-specific payloads (e.g. the email's `_chart_svg`). Drop them
        // and the already-selected text alternative
        // so they don't bloat the webhook body.
        let metadata: std::collections::HashMap<&String, &String> = notification
            .metadata
            .iter()
            .filter(|(k, _)| !k.starts_with('_') && k.as_str() != "text_body")
            .collect();
        let payload = serde_json::json!({
            "id": notification.id,
            "title": notification.title,
            "message": notification.text_body(),
            "type": notification.notification_type.to_string(),
            "priority": notification.priority.to_string(),
            "severity": notification.effective_severity().to_string(),
            "timestamp": notification.timestamp.to_rfc3339(),
            "metadata": metadata,
        });

        // Build the request with configured method
        let method: reqwest::Method = self
            .method
            .to_uppercase()
            .parse()
            .unwrap_or(reqwest::Method::POST);
        let mut request = client
            .request(method, &self.url)
            .header("Content-Type", "application/json")
            .json(&payload);

        // Add custom headers (useful for auth tokens, API keys, etc.)
        for (key, value) in &self.headers {
            request = request.header(key.as_str(), value.as_str());
        }

        let response = request.send().await.map_err(|e| {
            webhook_request_error(
                "Webhook request failed",
                webhook_url_display(&self.url),
                self.limits(),
                e,
            )
        })?;

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = retry_after(response.headers());
            let body = response.text().await.unwrap_or_default();
            error!("Webhook request failed with status {}: {}", status, body);
            return Err(NotificationError::WebhookRejected {
                status: status.as_u16(),
                body,
                retry_after,
            });
        }

        Ok(())
    }
}

#[async_trait]
impl NotificationProvider for WebhookProvider {
    async fn initialize(&mut self, _db: Arc<DatabaseConnection>) -> Result<()> {
        // Validate webhook URL with full SSRF protection (blocks private IPs,
        // loopback, cloud metadata, link-local, etc.)
        validate_webhook_url(&self.url).await?;

        self.validate_method()
    }

    async fn send(&self, notification: &Notification) -> Result<()> {
        let client = webhook_http_client(&self.url, self.limits()).await?;

        self.send_with_client(&client, notification).await
    }

    async fn health_check(&self) -> Result<bool> {
        let client = webhook_http_client(&self.url, self.limits()).await?;

        // Send a test payload
        let test_payload = serde_json::json!({
            "test": true,
            "type": "health_check",
            "message": "Temps webhook health check",
            "timestamp": Utc::now().to_rfc3339(),
        });

        let method: reqwest::Method = self
            .method
            .to_uppercase()
            .parse()
            .unwrap_or(reqwest::Method::POST);
        let mut request = client
            .request(method, &self.url)
            .header("Content-Type", "application/json")
            .json(&test_payload);

        // Add custom headers
        for (key, value) in &self.headers {
            request = request.header(key.as_str(), value.as_str());
        }

        match request.send().await {
            Ok(response) => Ok(response.status().is_success()),
            Err(e) => {
                error!("Webhook provider health check failed: {}", e.without_url());
                Ok(false)
            }
        }
    }
}

/// What sending through several providers came to.
#[derive(Debug, Default)]
struct SentToAll {
    /// The positions of those that accepted it, in order.
    accepted: Vec<usize>,
    /// How many of the others will not accept it later either.
    refused_for_good: usize,
}

/// Send `notification` through every provider.
/// `first_accepted` runs as soon as one has, next to the sends still under way:
/// their time runs on, so a slow database update must not stop their work.
///
/// They run at the same time, so one that stalls until its timeout does not
/// hold back the others, up to [`MAX_CONCURRENT_DELIVERIES`] of them.
async fn send_to_all(
    providers: &[&dyn NotificationProvider],
    notification: &Notification,
    first_accepted: impl std::future::Future<Output = ()>,
) -> SentToAll {
    let sends: Vec<_> =
        providers
            .iter()
            .enumerate()
            .map(|(position, provider)| async move {
                provider.send(notification).await.map(|()| position)
            })
            .collect();
    // Unordered, so that a finished send makes room at once. In order, it would
    // keep its place until every stalled one before it ended.
    let mut results = stream::iter(sends).buffer_unordered(MAX_CONCURRENT_DELIVERIES);
    let mut first_accepted = std::pin::pin!(first_accepted);
    let mut update_runs = false;
    let mut sending = true;
    let mut sent = SentToAll::default();
    while sending || update_runs {
        tokio::select! {
            () = &mut first_accepted, if update_runs => update_runs = false,
            result = results.next(), if sending => match result {
                Some(Ok(position)) => {
                    sent.accepted.push(position);
                    update_runs |= sent.accepted.len() == 1;
                }
                Some(Err(e)) => {
                    error!("Failed to send notification via provider: {}", e);
                    sent.refused_for_good += usize::from(refused_for_good(&e));
                }
                None => sending = false,
            },
        }
    }
    sent.accepted.sort_unstable();
    sent
}

/// The email addresses of the administrators, which every email provider
/// also writes ordinary notifications to. Empty when they cannot be read
/// `within` the time allowed.
async fn admin_addresses(db: &DatabaseConnection, within: std::time::Duration) -> Vec<String> {
    let Ok(administrators) = tokio::time::timeout(within, admin_users(db)).await else {
        error!(
            "Reading the administrators' addresses took longer than {:?}; the notification goes to the configured recipients only",
            within
        );
        return Vec::new();
    };
    match administrators {
        Ok(admin_users) => admin_users
            .into_iter()
            .map(|user| user.email)
            .filter(|email| !email.trim().is_empty())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Hold back repeats of the notification recorded as row `id` until
/// `next_allowed`, and record with it when a destination accepted it
/// (`accepted_at`), which is what keeps a later attempt at the same alert from
/// sending it twice. When this cannot be saved `within` the time allowed, the
/// short gap the row was recorded with stays, so a repeat goes out early rather
/// than never.
async fn hold_repeats_until(
    db: &DatabaseConnection,
    id: i32,
    next_allowed: DateTime<Utc>,
    accepted_at: impl FnOnce() -> Option<DateTime<Utc>>,
    within: std::time::Duration,
) {
    let mut update = notifications::Entity::update_many()
        .col_expr(
            notifications::Column::NextAllowedAt,
            sea_orm::sea_query::Expr::value(next_allowed),
        )
        .filter(notifications::Column::Id.eq(id));
    if let Some(accepted_at) = accepted_at() {
        update = update.col_expr(
            notifications::Column::SentAt,
            sea_orm::sea_query::Expr::value(accepted_at),
        );
    }
    let update = update.exec(db);
    match tokio::time::timeout(within, update).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => warn!(
            notification_row = id,
            error = %e,
            "Could not record when a notification may be repeated; a repeat may be sent early"
        ),
        Err(_) => warn!(
            notification_row = id,
            limit = ?within,
            "Recording when a notification may be repeated took too long; a repeat may be sent early"
        ),
    }
}

/// A destination a notification goes to.
struct Destination {
    /// How [`AlertOutcome::Delivered`] names it.
    key: String,
    kind: String,
    provider: Box<dyn NotificationProvider>,
}

/// The destinations selected for a notification.
#[derive(Default)]
struct SelectedDestinations {
    usable: Vec<Destination>,
    /// The types of those whose stored settings cannot be used.
    unusable: Vec<String>,
    /// How many of these may be usable later, as they are.
    unusable_now: usize,
}

/// The name of Temps Cloud among the destinations of an alert.
const CLOUD_DESTINATION: &str = "temps_cloud";
const PROVIDER_DESTINATION_PREFIX: &str = "provider:";

fn destination_key(provider_id: i32) -> String {
    format!("{PROVIDER_DESTINATION_PREFIX}{provider_id}")
}

fn provider_of(destination: &str) -> Option<i32> {
    destination
        .strip_prefix(PROVIDER_DESTINATION_PREFIX)?
        .parse()
        .ok()
}

/// How a notification is sent besides its batch key.
#[derive(Debug, Clone, Copy, Default)]
struct SendOptions<'a> {
    /// Provider types left out.
    excluded_provider_kinds: &'a [&'a str],
    /// Exactly these destinations, instead of those the routes select.
    only_destinations: Option<&'a [String]>,
    /// An alert that is sent again under one id until it is received.
    alert: Option<RepeatedAlert<'a>>,
}

#[derive(Debug, Clone, Copy)]
struct RepeatedAlert<'a> {
    /// Whether it was held back before, and counted then.
    counted: bool,
    /// The only Temps Cloud account it may go to.
    cloud_account: Option<&'a str>,
}

/// Whether a notification is sent now.
enum Admission {
    /// An earlier attempt at it was accepted.
    AlreadyAccepted,
    /// A similar one went out too recently.
    HeldBack {
        until: DateTime<Utc>,
        accepted: bool,
    },
    Send {
        row: Box<notifications::Model>,
        /// Until when its repeats are held back once it is accepted.
        next_allowed: DateTime<Utc>,
        /// How often it happened since the last one sent, this one included.
        occurrences: i32,
    },
}

pub struct NotificationService {
    db: Arc<DatabaseConnection>,
    encryption_service: Arc<temps_core::EncryptionService>,
    cloud: Option<Arc<dyn ManagedNotificationSender>>,
    routing_service: NotificationRoutingService,
    /// Held across a notification provider or route change, from the
    /// snapshot of who receives security alerts to the comparison after it,
    /// so the two bracket exactly that change.
    channel_changes: Arc<tokio::sync::Mutex<()>>,
    /// The security notifications still being sent to Temps Cloud.
    cloud_retries: Arc<cloud_retry::CloudRetries>,
}

/// Whose notifications a provider change may act on, as the caller's access
/// was checked before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderChangeApproval {
    /// The caller may act on every project.
    EveryProject,
    /// The caller was checked for exactly these projects. The change is
    /// refused ([`NotificationError::ProviderProjectsChanged`]) when a route
    /// it acts on forwards any other, or every project, by the time it is
    /// written.
    Projects(Vec<i32>),
}

impl NotificationService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self {
            routing_service: NotificationRoutingService::new(db.clone()),
            channel_changes: Arc::new(tokio::sync::Mutex::new(())),
            cloud_retries: Arc::default(),
            db,
            encryption_service,
            cloud: None,
        }
    }

    pub fn new_with_cloud(
        db: Arc<DatabaseConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
        cloud: Arc<CloudService>,
    ) -> Self {
        Self {
            routing_service: NotificationRoutingService::new(db.clone()),
            channel_changes: Arc::new(tokio::sync::Mutex::new(())),
            cloud_retries: Arc::default(),
            db,
            encryption_service,
            cloud: Some(cloud),
        }
    }

    /// The throttle row a notification counts against. It includes the
    /// severity it is routed at: notifications of different severities reach
    /// different routes, so one must never hold back the other (a warning
    /// all-clear would silence a critical one sent to a critical-only route).
    /// One about a cron monitor also includes which: monitors of different
    /// projects can share a title, and the first failure of one must not be
    /// taken for a repeat of the other's.
    /// Notifications that differ in project or source can go to different
    /// routes too, so one is never throttled as a repeat of the other. A
    /// scoped key starts with its scope, before the type: an unscoped key
    /// starts with the type, so no free-form title can spell another scope.
    /// Rows stored under the older `type:priority:title` key no longer match,
    /// so after an upgrade each notification is sent once before throttling
    /// resumes.
    fn get_batch_key(notification: &Notification) -> String {
        let key = format!(
            "{}:{}:{}:{}",
            notification.notification_type,
            notification.priority,
            notification.effective_severity(),
            notification.title
        );
        let base = match notification
            .metadata
            .get(temps_core::notifications::CRON_MONITOR_ID_KEY)
        {
            Some(monitor) => format!("{key}:cron_monitor:{monitor}"),
            None => key,
        };
        if notification.project_id.is_none()
            && notification.environment_id.is_none()
            && notification.sources().is_empty()
        {
            return base;
        }
        let part = |value: Option<String>| value.unwrap_or_else(|| "-".to_string());
        format!(
            "scope[project={},environment={},source={}]:{base}",
            part(notification.project_id.map(|id| id.to_string())),
            part(notification.environment_id.map(|id| id.to_string())),
            part(
                Some(
                    notification
                        .sources()
                        .iter()
                        .map(NotificationSource::as_str)
                        .collect::<Vec<_>>()
                        .join("+"),
                )
                .filter(|sources| !sources.is_empty())
            ),
        )
    }

    /// [`Self::get_batch_key`] of an alert that goes to exactly the
    /// destinations `only`: one sent to others does not hold it back, because
    /// whoever gets this one did not get that one.
    fn get_alert_batch_key(notification: &Notification, only: Option<&[String]>) -> String {
        let key = Self::get_batch_key(notification);
        let Some(only) = only else {
            return key;
        };
        let mut only: Vec<&str> = only.iter().map(String::as_str).collect();
        only.sort_unstable();
        only.dedup();
        format!("to[{}]:{key}", only.join(","))
    }

    /// The providers `notification` goes to: the enabled ones its routes
    /// select, without the kinds in `excluded_provider_kinds` (a sender
    /// whose operator turned those channels off), plus Temps Cloud when it
    /// delivers and, for an alert, while the account it is for is linked.
    /// With `only_destinations`, those of them its routes select at some
    /// severity: a provider can be given to another project, and pointed
    /// somewhere else, after it received the alert this one follows.
    async fn select_destinations(
        &self,
        notification: &Notification,
        options: SendOptions<'_>,
    ) -> Result<SelectedDestinations, NotificationRouteError> {
        let SendOptions {
            excluded_provider_kinds,
            only_destinations: only,
            alert,
        } = options;
        let query = RouteQuery::for_notification(notification);
        let db_providers = match only {
            None => {
                self.routing_service
                    .resolve_provider_models(notification.effective_severity(), &query)
                    .await?
            }
            Some(only) => {
                let mut providers = self
                    .routing_service
                    .resolve_provider_models_at_any_severity(&query)
                    .await?;
                providers.retain(|provider| {
                    only.iter().any(|key| provider_of(key) == Some(provider.id))
                });
                providers
            }
        };
        let mut selected = SelectedDestinations::default();
        for db_provider in db_providers {
            if excluded_provider_kinds.contains(&db_provider.provider_type.as_str()) {
                debug!(
                    provider_id = db_provider.id,
                    provider_type = %db_provider.provider_type,
                    title = %notification.title,
                    "Notification provider left out: its channel is turned off for this notification"
                );
                continue;
            }
            match self.load_provider(&db_provider).await {
                Ok(provider) => selected.usable.push(Destination {
                    key: destination_key(db_provider.id),
                    kind: db_provider.provider_type,
                    provider,
                }),
                Err(e) => {
                    error!("Failed to load provider {}: {}", db_provider.name, e);
                    selected.unusable_now += usize::from(!refused_for_good(&e));
                    selected.unusable.push(db_provider.provider_type);
                }
            }
        }
        let cloud = self
            .temps_cloud_provider()
            .filter(|_| only.is_none_or(|only| only.iter().any(|key| key == CLOUD_DESTINATION)))
            .filter(|_| {
                alert.is_none_or(|alert| {
                    alert.cloud_account.is_some()
                        && alert.cloud_account == self.cloud_account().as_deref()
                })
            });
        if let Some(mut cloud) = cloud {
            cloud.only_account = alert.and_then(|alert| alert.cloud_account.map(str::to_string));
            selected.usable.push(Destination {
                key: CLOUD_DESTINATION.to_string(),
                kind: CLOUD_PROVIDER_TYPE.to_string(),
                provider: Box::new(BoundedProvider {
                    provider_id: None,
                    provider_type: CLOUD_PROVIDER_TYPE.to_string(),
                    limit: CLOUD_DELIVERY_TIMEOUT,
                    inner: Box::new(cloud),
                }),
            });
        }
        Ok(selected)
    }

    #[cfg(test)]
    async fn get_enabled_providers(
        &self,
        notification: &Notification,
        excluded_provider_kinds: &[&str],
    ) -> Result<Vec<Box<dyn NotificationProvider>>, NotificationRouteError> {
        let selected = self
            .select_destinations(
                notification,
                SendOptions {
                    excluded_provider_kinds,
                    ..SendOptions::default()
                },
            )
            .await?;
        Ok(selected
            .usable
            .into_iter()
            .map(|destination| destination.provider)
            .collect())
    }

    /// Load only enabled `email`-type providers, initialized and ready to
    /// send. Used by the transactional email path so reset/verification
    /// links never route to Slack/webhook providers. Each comes with its id.
    async fn get_enabled_email_providers(&self) -> Result<Vec<(i32, EmailProvider)>> {
        let records = notification_providers::Entity::find()
            .filter(notification_providers::Column::Enabled.eq(true))
            .filter(notification_providers::Column::ProviderType.eq("email"))
            .all(self.db.as_ref())
            .await
            .map_err(NotificationError::database("load enabled email providers"))?;
        self.load_email_providers(records).await
    }

    /// Enabled `email` providers an administrator marked for account emails
    /// (password reset, email verification), and no others: whoever runs
    /// the provider reads the reset link.
    async fn get_account_email_providers(&self) -> Result<Vec<(i32, EmailProvider)>> {
        let records = Self::account_email_providers_query()
            .all(self.db.as_ref())
            .await
            .map_err(NotificationError::database(
                "load the email providers marked for account emails",
            ))?;
        self.load_email_providers(records).await
    }

    /// What decides whether account emails are sent, for the settings page:
    /// how many email providers exist and which are marked for account
    /// emails, enabled or not. Read from every provider, not one page.
    pub async fn account_email_setup(&self) -> Result<AccountEmailSetup> {
        let email_providers = notification_providers::Entity::find()
            .filter(notification_providers::Column::ProviderType.eq("email"))
            .count(self.db.as_ref())
            .await
            .map_err(NotificationError::database("count email providers"))?;
        let marked = notification_providers::Entity::find()
            .filter(notification_providers::Column::ProviderType.eq("email"))
            .filter(notification_providers::Column::UseForAccountEmail.eq(true))
            .order_by_desc(notification_providers::Column::Enabled)
            .order_by_asc(notification_providers::Column::Id)
            .limit(ACCOUNT_EMAIL_SETUP_MAX_MARKED)
            .all(self.db.as_ref())
            .await
            .map_err(NotificationError::database(
                "list providers marked for account emails",
            ))?;
        Ok(AccountEmailSetup {
            email_providers,
            marked: marked
                .into_iter()
                .map(|provider| MarkedAccountEmailProvider {
                    id: provider.id,
                    name: provider.name,
                    enabled: provider.enabled,
                })
                .collect(),
        })
    }

    fn account_email_providers_query() -> sea_orm::Select<notification_providers::Entity> {
        notification_providers::Entity::find()
            .filter(notification_providers::Column::Enabled.eq(true))
            .filter(notification_providers::Column::ProviderType.eq("email"))
            .filter(notification_providers::Column::UseForAccountEmail.eq(true))
    }

    async fn load_email_providers(
        &self,
        records: Vec<notification_providers::Model>,
    ) -> Result<Vec<(i32, EmailProvider)>> {
        let mut providers = Vec::new();
        for record in records {
            let decrypted_config = match self.encryption_service.decrypt_string(&record.config) {
                Ok(c) => c,
                Err(e) => {
                    error!("Failed to decrypt email provider {}: {}", record.name, e);
                    continue;
                }
            };
            let mut config: EmailProvider = match serde_json::from_str(&decrypted_config) {
                Ok(c) => c,
                Err(e) => {
                    error!(
                        "Failed to parse email provider {}: {}",
                        record.name,
                        config_parse_reason(&e)
                    );
                    continue;
                }
            };
            if let Err(e) = config.initialize(self.db.clone()).await {
                error!("Failed to initialize email provider {}: {}", record.name, e);
                continue;
            }
            providers.push((record.id, config));
        }
        Ok(providers)
    }

    /// Returns the base delay between notifications for a given priority.
    /// This is the gap after the very first notification — subsequent gaps
    /// grow exponentially (see `get_next_allowed_time`).
    fn base_delay(priority: &NotificationPriority) -> Duration {
        match priority {
            NotificationPriority::Low => Duration::days(7),
            NotificationPriority::Normal => Duration::days(1),
            NotificationPriority::High => Duration::hours(1),
            NotificationPriority::Critical => Duration::minutes(15),
        }
    }

    /// How long repeats of a notification no destination has accepted yet are
    /// held back. Shorter than the five minutes after which callers retry an
    /// alert that did not go out, so that retry is sent.
    const UNACCEPTED_RETRY_DELAY: Duration = Duration::minutes(4);

    /// Returns the maximum gap between notifications for a given priority.
    /// Exponential backoff is clamped here so a long-running incident still
    /// produces an occasional reminder rather than going completely silent.
    fn max_delay(priority: &NotificationPriority) -> Duration {
        match priority {
            NotificationPriority::Low => Duration::days(30),
            NotificationPriority::Normal => Duration::days(7),
            NotificationPriority::High => Duration::hours(24),
            NotificationPriority::Critical => Duration::hours(24),
        }
    }

    /// Compute the next-allowed timestamp using exponential backoff.
    ///
    /// `previous_attempts` is the `occurrence_count` of the previous record for
    /// this batch_key — i.e., how many times the same alarm tried to fire
    /// (1 send + N throttled events) before this send. The first ever send
    /// passes 0 and gets the base delay; persistent incidents grow the gap
    /// exponentially, clamped at `max_delay`. This stops a flapping container
    /// from generating one email every 15 minutes forever.
    fn get_next_allowed_time(
        priority: &NotificationPriority,
        previous_attempts: i32,
    ) -> DateTime<Utc> {
        let base = Self::base_delay(priority);
        let cap = Self::max_delay(priority);

        // First-time send (no prior attempts) uses the base delay.
        // Otherwise double per prior attempt: 1 prior -> 2x, 2 prior -> 4x, etc.
        // Clamp shift at 20 so we never overflow i64 before clamping to `cap`.
        let shift = previous_attempts.clamp(0, 20) as u32;
        let multiplier: i64 = 1i64 << shift;

        let scaled_secs = base
            .num_seconds()
            .saturating_mul(multiplier)
            .min(cap.num_seconds());

        Utc::now() + Duration::seconds(scaled_secs)
    }

    pub async fn send_notification(&self, notification: Notification) -> Result<()> {
        let batch_key = Self::get_batch_key(&notification);
        self.send_with_batch_key(notification, batch_key).await
    }

    /// Send `notification` like [`Self::send_notification`] and say what
    /// became of it, for callers that record whether an alert reached
    /// anyone.
    pub async fn deliver_notification(
        &self,
        notification: Notification,
    ) -> Result<NotificationOutcome> {
        let batch_key = Self::get_batch_key(&notification);
        Ok(
            match self.deliver_with_batch_key(notification, batch_key).await? {
                Delivery::Batched { .. } => NotificationOutcome::Throttled,
                Delivery::Sent { accepted, .. } if accepted.is_empty() => {
                    NotificationOutcome::Undelivered
                }
                Delivery::Sent { accepted, .. } => NotificationOutcome::Delivered {
                    destinations: accepted.len(),
                },
                // Only an alert sent again under its id.
                Delivery::AlreadyAccepted => NotificationOutcome::Delivered { destinations: 1 },
            },
        )
    }

    /// The marker an episode's row carries once its condition cleared
    /// (ADR 068 D5).
    const EPISODE_CLEARED_AT: &'static str = "episode_cleared_at";
    /// The marker an episode's row carries when no destination accepted it,
    /// so the next open sends it again instead of staying silent.
    const EPISODE_UNDELIVERED_AT: &'static str = "episode_undelivered_at";

    /// The newest row under `batch_key`, when its episode is still open.
    async fn open_episode_row(&self, batch_key: &str) -> Result<Option<notifications::Model>> {
        let latest = notifications::Entity::find()
            .filter(notifications::Column::BatchKey.eq(batch_key))
            .order_by_desc(notifications::Column::CreatedAt)
            .one(self.db.as_ref())
            .await
            .map_err(NotificationError::database(
                "load the open notification episode",
            ))?;
        Ok(latest.filter(|row| episode_open(&row.metadata)))
    }

    /// Send once per episode under `batch_key`; see
    /// [`temps_core::notifications::NotificationService::open_episode`].
    pub async fn open_episode(&self, batch_key: &str, notification: Notification) -> Result<bool> {
        if self.open_episode_row(batch_key).await?.is_some() {
            return Ok(false);
        }
        let notification = Notification {
            bypass_throttling: true,
            ..notification
        };
        let delivery = self
            .deliver_with_batch_key(notification, batch_key.to_string())
            .await?;
        if let Delivery::Sent { row, accepted, .. } = delivery {
            if accepted.is_empty() {
                // Nobody got it: leave the episode closed so the next open
                // retries, rather than "once per episode" becoming never.
                Self::mark_episode_row(self.db.as_ref(), *row, Self::EPISODE_UNDELIVERED_AT)
                    .await?;
                warn!(
                    batch_key,
                    "no notification destination accepted the episode; it will be sent again"
                );
                return Ok(false);
            }
        }
        info!(batch_key, "opened a notification episode");
        Ok(true)
    }

    /// Add `marker` (now) to an episode row's metadata.
    async fn mark_episode_row(
        db: &DatabaseConnection,
        row: notifications::Model,
        marker: &str,
    ) -> Result<()> {
        let mut metadata: std::collections::HashMap<String, String> =
            serde_json::from_str(&row.metadata).unwrap_or_default();
        metadata.insert(marker.to_string(), Utc::now().to_rfc3339());
        let batch_key = row.batch_key.clone();
        let mut update: notifications::ActiveModel = row.into();
        update.metadata = Set(serde_json::to_string(&metadata).map_err(|source| {
            NotificationError::MetadataSerialization {
                what: "episode metadata",
                batch_key,
                source,
            }
        })?);
        update
            .update(db)
            .await
            .map_err(NotificationError::database("mark the notification episode"))?;
        Ok(())
    }

    /// Mark the open episode under `batch_key` cleared, if there is one.
    pub async fn close_episode(&self, batch_key: &str) -> Result<()> {
        let Some(row) = self.open_episode_row(batch_key).await? else {
            return Ok(());
        };
        Self::mark_episode_row(self.db.as_ref(), row, Self::EPISODE_CLEARED_AT).await?;
        info!(batch_key, "closed a notification episode");
        Ok(())
    }

    async fn send_with_batch_key(
        &self,
        notification: Notification,
        batch_key_str: String,
    ) -> Result<()> {
        self.deliver_with_batch_key(notification, batch_key_str)
            .await
            .map(|_| ())
    }

    async fn deliver_with_batch_key(
        &self,
        notification: Notification,
        batch_key_str: String,
    ) -> Result<Delivery> {
        self.deliver_with_options(notification, batch_key_str, SendOptions::default())
            .await
    }

    /// Decide whether `notification` is sent now, and record it when it is.
    async fn admit<C: ConnectionTrait>(
        db: &C,
        notification: &Notification,
        batch_key: &str,
        alert: Option<RepeatedAlert<'_>>,
    ) -> Result<Admission> {
        let now = Utc::now();
        let similar =
            || notifications::Entity::find().filter(notifications::Column::BatchKey.eq(batch_key));

        // The row an earlier attempt at this alert left, whoever accepted it
        // and whatever the alert said then.
        let earlier_attempt = match alert {
            Some(_) => notifications::Entity::find()
                .filter(notifications::Column::NotificationId.eq(&notification.id))
                .order_by_desc(notifications::Column::CreatedAt)
                .one(db)
                .await
                .map_err(NotificationError::database(
                    "load the alert's earlier attempt",
                ))?,
            None => None,
        };
        if earlier_attempt
            .as_ref()
            .is_some_and(|row| row.sent_at.is_some())
        {
            return Ok(Admission::AlreadyAccepted);
        }
        let others = || match &earlier_attempt {
            Some(earlier) => similar().filter(notifications::Column::Id.ne(earlier.id)),
            None => similar(),
        };
        let existing = others()
            .order_by_desc(notifications::Column::CreatedAt)
            .one(db)
            .await
            .map_err(NotificationError::database(
                "load the previous notification",
            ))?;
        // Several alerts can repeat each other and be sent again for hours, so
        // the newest one is not always the one that went out last.
        let in_the_way = match (&existing, alert) {
            (None, _) => None,
            (Some(existing), None) => Some(existing.clone()),
            (Some(_), Some(_)) => others()
                .filter(notifications::Column::NextAllowedAt.gt(now))
                .order_by_desc(notifications::Column::SentAt.is_not_null())
                .order_by_desc(notifications::Column::NextAllowedAt)
                .one(db)
                .await
                .map_err(NotificationError::database(
                    "load what holds back the alert",
                ))?,
        };

        // If we have a similar notification, check if we should send it or batch it.
        // `bypass_throttling` lets callers (e.g. weekly digest, manual test sends)
        // skip the gate entirely. Critical alarms intentionally still respect the
        // backoff — bypassing them is what produced 100 emails/day.
        if let Some(blocking) = in_the_way
            .filter(|blocking| !notification.bypass_throttling && now < blocking.next_allowed_at)
        {
            let held_back = Admission::HeldBack {
                until: blocking.next_allowed_at,
                accepted: blocking.sent_at.is_some(),
            };
            // Held back before, it was counted then.
            if alert.is_some_and(|alert| alert.counted) {
                return Ok(held_back);
            }
            let occurrences = blocking.occurrence_count + 1;
            info!(
                "Batching notification '{}'. Current count: {}, next send allowed at {}",
                notification.title, occurrences, blocking.next_allowed_at,
            );
            let mut counted: notifications::ActiveModel = blocking.into();
            counted.occurrence_count = Set(occurrences);
            counted
                .update(db)
                .await
                .map_err(NotificationError::database("batch the notification"))?;
            return Ok(held_back);
        }

        // If we reach here, we should send the notification.
        // Pass the previous record's occurrence_count so the gap doubles per
        // ongoing-incident attempt instead of staying at the base delay forever.
        let previous_attempts = existing.as_ref().map(|e| e.occurrence_count).unwrap_or(0);
        // Persist only human-facing metadata; `_`-prefixed channel payloads
        // (e.g. the email's `_chart_svg`) would bloat the row needlessly.
        let persisted_metadata: std::collections::HashMap<&String, &String> = notification
            .metadata
            .iter()
            .filter(|(k, _)| !k.starts_with('_'))
            .collect();
        let metadata_json = serde_json::to_string(&persisted_metadata).map_err(|source| {
            NotificationError::MetadataSerialization {
                what: "notification metadata",
                batch_key: batch_key.to_string(),
                source,
            }
        })?;
        let next_allowed = Self::get_next_allowed_time(&notification.priority, previous_attempts);
        // Repeats are held back for the whole gap only once a destination
        // accepted this one ([`hold_repeats_until`]). Until then a
        // short gap applies, also when every destination fails or the caller
        // gives up waiting: an alert nobody received must not keep its own
        // retry quiet for a day.
        let retry_allowed = next_allowed.min(now + Self::UNACCEPTED_RETRY_DELAY);

        // An alert keeps the record of its first attempt: its repeats must not
        // read as more occurrences. Each holds the others back while it runs.
        let row = match earlier_attempt {
            Some(earlier) => {
                let mut again: notifications::ActiveModel = earlier.into();
                again.next_allowed_at = Set(retry_allowed);
                again
                    .update(db)
                    .await
                    .map_err(NotificationError::database("record the repeated attempt"))?
            }
            None => notifications::ActiveModel {
                notification_id: Set(notification.id.clone()),
                title: Set(notification.title.clone()),
                message: Set(notification.message.clone()),
                notification_type: Set(notification.notification_type.to_string()),
                priority: Set(notification.priority.to_string()),
                metadata: Set(metadata_json),
                created_at: Set(now),
                batch_key: Set(batch_key.to_string()),
                occurrence_count: Set(1),
                next_allowed_at: Set(retry_allowed),
                ..Default::default()
            }
            .insert(db)
            .await
            .map_err(NotificationError::database("record the notification"))?,
        };

        // A send that bypasses throttling was never held back, so nothing was
        // batched behind it: it reports only its own event, never the previous
        // row's count (a security alert must not claim events that did not
        // happen). One that was held back is in the previous row's count.
        let itself = i32::from(!alert.is_some_and(|alert| alert.counted));
        let occurrences = match existing {
            Some(existing) if !notification.bypass_throttling => existing.occurrence_count + itself,
            _ => 1,
        };
        Ok(Admission::Send {
            row: Box::new(row),
            next_allowed,
            occurrences,
        })
    }

    /// [`Self::admit`] for an alert, one at a time per batch key: several that
    /// repeat each other can come due together, and only one is sent.
    async fn admit_alert(
        &self,
        notification: &Notification,
        batch_key: &str,
        alert: RepeatedAlert<'_>,
    ) -> Result<Admission> {
        let transaction = self
            .db
            .begin()
            .await
            .map_err(NotificationError::database("start admitting the alert"))?;
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                [format!("alert:{batch_key}").into()],
            ))
            .await
            .map_err(NotificationError::database(
                "wait for the alerts it repeats",
            ))?;
        let admission = Self::admit(&transaction, notification, batch_key, Some(alert)).await?;
        transaction
            .commit()
            .await
            .map_err(NotificationError::database("admit the alert"))?;
        Ok(admission)
    }

    /// [`Self::deliver_with_batch_key`], sent as `options` say.
    async fn deliver_with_options(
        &self,
        notification: Notification,
        batch_key_str: String,
        options: SendOptions<'_>,
    ) -> Result<Delivery> {
        let admission = match options.alert {
            Some(alert) => {
                self.admit_alert(&notification, &batch_key_str, alert)
                    .await?
            }
            None => Self::admit(self.db.as_ref(), &notification, &batch_key_str, None).await?,
        };
        let (inserted, next_allowed, occurrence_count_val) = match admission {
            Admission::AlreadyAccepted => return Ok(Delivery::AlreadyAccepted),
            Admission::HeldBack { until, accepted } => {
                return Ok(Delivery::Batched { until, accepted })
            }
            Admission::Send {
                row,
                next_allowed,
                occurrences,
            } => (row, next_allowed, occurrences),
        };

        // Modify the notification message if there were batched occurrences
        let mut notification = notification.clone();
        if occurrence_count_val > 1 {
            let occurrence_suffix = format!(
                "\n\nThis issue has occurred {} times since the last notification.",
                occurrence_count_val
            );
            notification.message.push_str(&occurrence_suffix);
            if let Some(text_body) = notification
                .metadata
                .get_mut("text_body")
                .filter(|body| !body.trim().is_empty())
            {
                text_body.push_str(&occurrence_suffix);
            }
        }

        // Resolve routes and deliver once to each matching provider.
        let selected = self
            .select_destinations(&notification, options)
            .await
            .map_err(|source| NotificationError::ProviderResolution { source })?;
        if selected.usable.is_empty() {
            // Nothing was tried, so there is nothing to retry soon.
            hold_repeats_until(
                &self.db,
                inserted.id,
                next_allowed,
                || None,
                HOLD_REPEATS_TIMEOUT,
            )
            .await;
        }
        let providers: Vec<&dyn NotificationProvider> = selected
            .usable
            .iter()
            .map(|destination| destination.provider.as_ref())
            .collect();
        let SentToAll {
            accepted,
            refused_for_good,
        } = send_to_all(&providers, &notification, async {
            hold_repeats_until(
                &self.db,
                inserted.id,
                next_allowed,
                || Some(Utc::now()),
                HOLD_REPEATS_TIMEOUT,
            )
            .await;
        })
        .await;

        // What is in the way of every one of them stays until somebody
        // changes it.
        let for_good = selected.unusable_now == 0
            && accepted.len() + refused_for_good == selected.usable.len();
        let refused = selected
            .usable
            .iter()
            .enumerate()
            .filter(|(position, _)| !accepted.contains(position))
            .map(|(_, destination)| destination.kind.clone())
            .chain(selected.unusable)
            .collect();
        Ok(Delivery::Sent {
            row: inserted,
            accepted: selected
                .usable
                .into_iter()
                .enumerate()
                .filter(|(position, _)| accepted.contains(position))
                .map(|(_, destination)| destination.key)
                .collect(),
            refused,
            for_good,
        })
    }

    pub async fn is_configured(&self) -> Result<bool> {
        if self
            .cloud
            .as_ref()
            .is_some_and(|cloud| cloud.notifications_enabled())
        {
            return Ok(true);
        }
        Ok(self.routing_service.has_routable_provider().await?)
    }

    pub async fn list_providers(&self) -> Result<Vec<notification_providers::Model>> {
        let providers = notification_providers::Entity::find()
            .filter(notification_providers::Column::ProviderType.ne("cloud"))
            .all(self.db.as_ref())
            .await
            .map_err(NotificationError::database("list notification providers"))?;
        Ok(providers)
    }

    pub async fn list_providers_paginated(
        &self,
        page: u64,
        page_size: u64,
    ) -> Result<Vec<notification_providers::Model>> {
        // A stable order, newest first, so consecutive pages neither repeat
        // nor skip a provider.
        let providers = notification_providers::Entity::find()
            .filter(notification_providers::Column::ProviderType.ne("cloud"))
            .order_by_desc(notification_providers::Column::CreatedAt)
            .order_by_desc(notification_providers::Column::Id)
            .paginate(self.db.as_ref(), page_size)
            .fetch_page(temps_core::config::page_index(page))
            .await
            .map_err(NotificationError::database("list notification providers"))?;
        Ok(providers)
    }

    /// Decrypt and mask the provider config for API responses.
    pub fn decrypt_provider_config(&self, encrypted_config: &str) -> Result<serde_json::Value> {
        let mut config_value = self.decrypt_provider_config_raw(None, encrypted_config)?;
        Self::mask_provider_config(&mut config_value);
        Ok(config_value)
    }

    fn decrypt_provider_config_raw(
        &self,
        provider_id: Option<i32>,
        encrypted_config: &str,
    ) -> Result<serde_json::Value> {
        let decrypted_config = self
            .encryption_service
            .decrypt_string(encrypted_config)
            .map_err(|e| NotificationError::ConfigDecryption {
                provider_id,
                reason: e.to_string(),
            })?;

        let config_value: serde_json::Value =
            serde_json::from_str(&decrypted_config).map_err(|e| {
                NotificationError::ConfigParse {
                    provider_id,
                    reason: config_parse_reason(&e),
                }
            })?;

        Ok(config_value)
    }

    fn mask_provider_config(config: &mut serde_json::Value) {
        let Some(object) = config.as_object_mut() else {
            *config = serde_json::Value::String(MASKED_CONFIG_VALUE.to_string());
            return;
        };

        for (name, value) in object {
            if name == "headers" {
                if let Some(headers) = value.as_object_mut() {
                    for header_value in headers.values_mut() {
                        if !header_value.is_null() {
                            *header_value =
                                serde_json::Value::String(MASKED_CONFIG_VALUE.to_string());
                        }
                    }
                } else if !value.is_null() {
                    *value = serde_json::Value::String(MASKED_CONFIG_VALUE.to_string());
                }
                continue;
            }

            if is_sensitive_config_key(name) && !value.is_null() {
                *value = serde_json::Value::String(MASKED_CONFIG_VALUE.to_string());
                continue;
            }

            match value {
                serde_json::Value::Object(_) => Self::mask_provider_config(value),
                serde_json::Value::Array(_) => Self::mask_nested_provider_config(value),
                _ => {}
            }
        }
    }

    fn mask_nested_provider_config(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(_) => Self::mask_provider_config(value),
            serde_json::Value::Array(items) => {
                for item in items {
                    Self::mask_nested_provider_config(item);
                }
            }
            _ => {}
        }
    }

    fn contains_masked_value(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(value) => value == MASKED_CONFIG_VALUE,
            serde_json::Value::Object(object) => object.values().any(Self::contains_masked_value),
            serde_json::Value::Array(items) => items.iter().any(Self::contains_masked_value),
            _ => false,
        }
    }

    fn merge_masked_values(
        existing: &serde_json::Value,
        replacement: &mut serde_json::Value,
        path: &str,
    ) -> std::result::Result<(), NotificationProviderConfigMergeError> {
        match (existing, replacement) {
            (serde_json::Value::Object(existing), serde_json::Value::Object(replacement)) => {
                for (key, new_value) in replacement {
                    let child_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    if let Some(old_value) = existing.get(key) {
                        Self::merge_masked_values(old_value, new_value, &child_path)?;
                    } else if Self::contains_masked_value(new_value) {
                        return Err(NotificationProviderConfigMergeError::UnmatchedMaskedValue {
                            path: child_path,
                        });
                    }
                }
            }
            (_, serde_json::Value::Array(replacement)) => {
                if replacement.iter().any(Self::contains_masked_value) {
                    return Err(NotificationProviderConfigMergeError::AmbiguousMaskedArray {
                        path: path.to_string(),
                    });
                }
            }
            (existing, replacement)
                if replacement
                    .as_str()
                    .is_some_and(|value| value == MASKED_CONFIG_VALUE) =>
            {
                *replacement = existing.clone();
            }
            (_, replacement) => {
                if Self::contains_masked_value(replacement) {
                    return Err(NotificationProviderConfigMergeError::UnmatchedMaskedValue {
                        path: path.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Config fields that decide where a provider sends its credentials, or how
    /// well they are protected on the way.
    fn destination_fields(provider_type: &str) -> &'static [&'static str] {
        match provider_type {
            "webhook" => &["url"],
            "email" => &[
                "smtp_host",
                "smtp_port",
                "tls_mode",
                "starttls_required",
                "accept_invalid_certs",
            ],
            _ => &[],
        }
    }

    fn first_masked_path(value: &serde_json::Value, path: &str) -> Option<String> {
        match value {
            serde_json::Value::String(value) if value == MASKED_CONFIG_VALUE => {
                Some(path.to_string())
            }
            serde_json::Value::Object(object) => object.iter().find_map(|(key, child)| {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                Self::first_masked_path(child, &child_path)
            }),
            serde_json::Value::Array(_) if Self::contains_masked_value(value) => {
                Some(path.to_string())
            }
            _ => None,
        }
    }

    /// Refuse an update that moves a provider to a new destination while asking
    /// to keep its stored credentials.
    ///
    /// Reads return credentials as `***` and an update that sends `***` back
    /// keeps the stored value. Without this check, anyone allowed to edit a
    /// provider could change its URL or SMTP host to a server they control and
    /// keep the credentials, which the next delivery or test then sends there.
    /// A field sent as `***` (a masked URL) or equal to the stored value is
    /// unchanged. Run before [`Self::merge_masked_values`], which rewrites the
    /// placeholders.
    fn reject_masked_values_for_changed_destination(
        provider_type: &str,
        existing: &serde_json::Value,
        replacement: &serde_json::Value,
    ) -> std::result::Result<(), NotificationProviderConfigMergeError> {
        for field in Self::destination_fields(provider_type) {
            let Some(new_value) = replacement.get(*field) else {
                continue;
            };
            let unchanged = new_value.as_str() == Some(MASKED_CONFIG_VALUE)
                || existing.get(*field) == Some(new_value);
            if unchanged {
                continue;
            }
            if let Some(path) = Self::first_masked_path(replacement, "") {
                return Err(
                    NotificationProviderConfigMergeError::DestinationChangedWithMaskedValue {
                        field: (*field).to_string(),
                        path,
                    },
                );
            }
        }
        Ok(())
    }

    /// Reveal a single sensitive configuration field after the HTTP layer has
    /// applied authorization. The caller must audit every successful result.
    pub async fn reveal_provider_config_value(
        &self,
        provider_id: i32,
        field: &str,
    ) -> std::result::Result<(String, String), NotificationProviderRevealError> {
        let provider = notification_providers::Entity::find_by_id(provider_id)
            .one(self.db.as_ref())
            .await
            .map_err(|source| NotificationProviderRevealError::Database {
                provider_id,
                source,
            })?
            .ok_or(NotificationProviderRevealError::ProviderNotFound { provider_id })?;

        if !is_provider_config_field_revealable(&provider.provider_type, field) {
            return Err(NotificationProviderRevealError::FieldNotRevealable {
                provider_id,
                provider_type: provider.provider_type,
                field: field.to_string(),
            });
        }

        let config = self
            .decrypt_provider_config_raw(Some(provider_id), &provider.config)
            .map_err(|error| NotificationProviderRevealError::Decryption {
                provider_id,
                reason: error.to_string(),
            })?;
        let value = provider_config_field(&config, field).ok_or_else(|| {
            NotificationProviderRevealError::FieldNotFound {
                provider_id,
                field: field.to_string(),
            }
        })?;
        let value = match value {
            serde_json::Value::String(value) => value.clone(),
            other => serde_json::to_string(other).map_err(|error| {
                NotificationProviderRevealError::Serialization {
                    provider_id,
                    field: field.to_string(),
                    reason: error.to_string(),
                }
            })?,
        };
        Ok((provider.provider_type, value))
    }

    async fn load_provider(
        &self,
        record: &notification_providers::Model,
    ) -> Result<Box<dyn NotificationProvider>> {
        // Decrypt the config before parsing
        let decrypted_config = self
            .encryption_service
            .decrypt_string(&record.config)
            .map_err(|e| NotificationError::ConfigDecryption {
                provider_id: Some(record.id),
                reason: e.to_string(),
            })?;
        let parse_error = |e: serde_json::Error| NotificationError::ConfigParse {
            provider_id: Some(record.id),
            reason: config_parse_reason(&e),
        };

        let provider: Box<dyn NotificationProvider> = match record.provider_type.as_str() {
            "email" => {
                let mut config: EmailProvider =
                    serde_json::from_str(&decrypted_config).map_err(parse_error)?;
                config.initialize(self.db.clone()).await?;
                Box::new(config)
            }
            "slack" => {
                let mut config: SlackProvider =
                    serde_json::from_str(&decrypted_config).map_err(parse_error)?;
                config.initialize(self.db.clone()).await?;
                Box::new(config)
            }
            "webhook" => {
                let config: WebhookProvider =
                    serde_json::from_str(&decrypted_config).map_err(parse_error)?;
                // Not `initialize`, which also resolves the host: every
                // request resolves it, checks it and connects only to the
                // addresses that passed. Doing it here too would let one
                // stalled name server delay the other providers.
                config.validate_method()?;
                Box::new(config)
            }
            "cloudflare" => {
                let mut config: CloudflareProvider =
                    serde_json::from_str(&decrypted_config).map_err(parse_error)?;
                config.initialize(self.db.clone()).await?;
                Box::new(config)
            }
            TELEGRAM_PROVIDER_TYPE => {
                let mut config: TelegramProvider =
                    serde_json::from_str(&decrypted_config).map_err(parse_error)?;
                config.initialize(self.db.clone()).await?;
                Box::new(config)
            }
            other => {
                return Err(NotificationError::UnsupportedProviderType {
                    provider_id: record.id,
                    provider_type: other.to_string(),
                })
            }
        };
        Ok(Box::new(BoundedProvider {
            provider_id: Some(record.id),
            provider_type: record.provider_type.clone(),
            limit: DELIVERY_TIMEOUT,
            inner: provider,
        }))
    }

    pub async fn get_provider(
        &self,
        provider_id: i32,
    ) -> Result<Option<notification_providers::Model>> {
        let provider = notification_providers::Entity::find_by_id(provider_id)
            .one(self.db.as_ref())
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "load the configuration",
            ))?;
        Ok(provider)
    }

    pub async fn add_provider<T: Serialize>(
        &self,
        p_name: String,
        p_provider_type: String,
        p_config: T,
        p_enabled: bool,
    ) -> std::result::Result<notification_providers::Model, NotificationProviderCreateError> {
        self.add_provider_scoped(
            p_name,
            p_provider_type,
            p_config,
            p_enabled,
            &crate::routing::CatchAllScope::Global,
        )
        .await
        .map(|(provider, _)| provider)
    }

    /// [`Self::add_provider`] whose starting route forwards only what
    /// `scope` allows: every notification for a caller who may act on every
    /// project, otherwise only the projects they may access. Returns whether
    /// that route was created (not when `scope` has no project).
    pub async fn add_provider_scoped<T: Serialize>(
        &self,
        p_name: String,
        p_provider_type: String,
        p_config: T,
        p_enabled: bool,
        scope: &crate::routing::CatchAllScope,
    ) -> std::result::Result<(notification_providers::Model, bool), NotificationProviderCreateError>
    {
        self.add_provider_for_account_email(
            p_name,
            p_provider_type,
            p_config,
            p_enabled,
            false,
            scope,
        )
        .await
    }

    /// [`Self::add_provider_scoped`] that may also mark the new provider for
    /// account emails. Only an `email` provider can be marked; callers must
    /// have checked the principal is an instance administrator.
    pub async fn add_provider_for_account_email<T: Serialize>(
        &self,
        p_name: String,
        p_provider_type: String,
        p_config: T,
        p_enabled: bool,
        p_use_for_account_email: bool,
        scope: &crate::routing::CatchAllScope,
    ) -> std::result::Result<(notification_providers::Model, bool), NotificationProviderCreateError>
    {
        if p_use_for_account_email {
            ensure_account_email_capable(None, &p_provider_type).map_err(|source| {
                NotificationProviderCreateError::InvalidConfig {
                    provider_name: p_name.clone(),
                    source,
                }
            })?;
        }
        let config_value = serde_json::to_value(&p_config).map_err(|source| {
            NotificationProviderCreateError::Serialization {
                provider_name: p_name.clone(),
                source,
            }
        })?;
        validate_provider_name(&p_name).map_err(|source| {
            NotificationProviderCreateError::InvalidConfig {
                provider_name: p_name.clone(),
                source,
            }
        })?;
        validate_provider_config_for_storage(&p_provider_type, &config_value)
            .await
            .map_err(|source| NotificationProviderCreateError::InvalidConfig {
                provider_name: p_name.clone(),
                source,
            })?;
        let config_json = serde_json::to_string(&config_value).map_err(|source| {
            NotificationProviderCreateError::Serialization {
                provider_name: p_name.clone(),
                source,
            }
        })?;

        // Encrypt the config before storing
        let encrypted_config = self
            .encryption_service
            .encrypt_string(&config_json)
            .map_err(|error| NotificationProviderCreateError::Encryption {
                provider_name: p_name.clone(),
                reason: error.to_string(),
            })?;

        let transaction =
            self.db
                .begin()
                .await
                .map_err(|source| NotificationProviderCreateError::Database {
                    provider_id: None,
                    provider_name: p_name.clone(),
                    operation: "begin creating",
                    source,
                })?;

        confirm_account_mail_unasked(&transaction, &p_provider_type)
            .await
            .map_err(|error| match error {
                ConfirmError::Refused(refused) => {
                    NotificationProviderCreateError::Clearance(refused)
                }
                ConfirmError::Database(source) => NotificationProviderCreateError::Database {
                    provider_id: None,
                    provider_name: p_name.clone(),
                    operation: "read the approval settings before creating",
                    source,
                },
            })?;

        let new_provider = notification_providers::ActiveModel {
            name: Set(p_name.clone()),
            provider_type: Set(p_provider_type),
            config: Set(encrypted_config),
            enabled: Set(p_enabled),
            use_for_account_email: Set(p_use_for_account_email),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };

        let provider = new_provider.insert(&transaction).await.map_err(|source| {
            NotificationProviderCreateError::Database {
                provider_id: None,
                provider_name: p_name.clone(),
                operation: "insert",
                source,
            }
        })?;

        let route_created = NotificationRoutingService::create_catch_all_route_for_provider(
            &transaction,
            provider.id,
            &provider.name,
            scope,
        )
        .await
        .map_err(|source| NotificationProviderCreateError::CatchAllRoute {
            provider_id: provider.id,
            provider_name: provider.name.clone(),
            source,
        })?;

        transaction
            .commit()
            .await
            .map_err(|source| NotificationProviderCreateError::Database {
                provider_id: Some(provider.id),
                provider_name: provider.name.clone(),
                operation: "commit with catch-all route for",
                source,
            })?;

        Ok((provider, route_created))
    }

    /// Updates the provider, whatever projects its routes forward, for a test
    /// that is not about who may do it.
    #[cfg(test)]
    pub(crate) async fn update_provider(
        &self,
        provider_id: i32,
        update: CheckedProviderUpdate,
    ) -> Result<Option<notification_providers::Model>> {
        self.update_provider_authorized(provider_id, update, &ProviderChangeApproval::EveryProject)
            .await
    }

    /// Updates the provider only if its routes still forward no project
    /// beyond `approval`, compared under the locks the update holds.
    ///
    /// The write alone: [`Self::change_provider`] also decides whether the
    /// caller may change this provider, and tells the destinations it takes
    /// away.
    pub(crate) async fn update_provider_authorized(
        &self,
        provider_id: i32,
        update: CheckedProviderUpdate,
        approval: &ProviderChangeApproval,
    ) -> Result<Option<notification_providers::Model>> {
        self.update_provider_checked(provider_id, None, update, approval)
            .await
    }

    /// [`Self::update_provider_authorized`] for a type-specific endpoint:
    /// refuses, before writing anything, a provider whose stored type is not
    /// `expected_type`. The provider type never changes after creation, so the
    /// check made on the row loaded here holds for the write that follows.
    pub(crate) async fn update_provider_of_type(
        &self,
        provider_id: i32,
        expected_type: &'static str,
        update: CheckedProviderUpdate,
        approval: &ProviderChangeApproval,
    ) -> Result<Option<notification_providers::Model>> {
        self.update_provider_checked(provider_id, Some(expected_type), update, approval)
            .await
    }

    /// Refuses a provider change whose routes now forward a project outside
    /// `approval`. The provider's row must be locked `FOR UPDATE`; this locks
    /// the routes, so neither can change before the write commits.
    async fn ensure_provider_projects_approved<C: sea_orm::ConnectionTrait>(
        db: &C,
        provider_id: i32,
        approval: &ProviderChangeApproval,
    ) -> Result<()> {
        let ProviderChangeApproval::Projects(approved) = approval else {
            return Ok(());
        };
        let routes =
            NotificationRoutingService::lock_routes_using_provider(db, provider_id).await?;
        let approved_only = routes.iter().all(|route| {
            route.project_filter
                && route
                    .project_ids
                    .iter()
                    .all(|project_id| approved.contains(project_id))
        });
        if approved_only {
            Ok(())
        } else {
            Err(NotificationError::ProviderProjectsChanged { provider_id })
        }
    }

    async fn update_provider_checked(
        &self,
        provider_id: i32,
        expected_type: Option<&'static str>,
        update: CheckedProviderUpdate,
        approval: &ProviderChangeApproval,
    ) -> Result<Option<notification_providers::Model>> {
        let CheckedProviderUpdate {
            update,
            destination,
        } = update;
        // First check if the provider exists
        let provider = notification_providers::Entity::find_by_id(provider_id)
            .one(self.db.as_ref())
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "load the configuration",
            ))?;

        if let Some(provider) = provider {
            if let Some(expected) = expected_type {
                if provider.provider_type != expected {
                    return Err(NotificationError::ProviderTypeMismatch {
                        provider_id,
                        expected,
                        actual: provider.provider_type,
                    });
                }
            }
            let existing_config = provider.config.clone();
            let provider_type = provider.provider_type.clone();
            let renamed_to = update
                .name
                .as_ref()
                .filter(|new_name| *new_name != &provider.name)
                .cloned();
            // Renaming it, or turning it off, sends no mail anywhere new.
            let sends_mail_elsewhere = update.config.is_some() || update.enabled == Some(true);
            let mut active_model: notification_providers::ActiveModel = provider.into();

            // Update fields if provided
            if let Some(new_name) = update.name {
                validate_provider_name(&new_name)?;
                active_model.name = Set(new_name);
            }
            if let Some(mut new_config) = update.config {
                let decrypted_existing =
                    self.decrypt_provider_config_raw(Some(provider_id), &existing_config)?;
                Self::reject_masked_values_for_changed_destination(
                    &provider_type,
                    &decrypted_existing,
                    &new_config,
                )?;
                Self::merge_masked_values(&decrypted_existing, &mut new_config, "")?;
                // Validate after the merge, so an unchanged masked secret is
                // checked as the stored value it stands for.
                validate_provider_config(&provider_type, &new_config)?;
                if provider_type == "webhook" {
                    destination?;
                }
                let config_json = serde_json::to_string(&new_config).map_err(|e| {
                    NotificationError::ConfigSerialization {
                        provider_id,
                        reason: config_parse_reason(&e),
                    }
                })?;
                // Encrypt the config before storing
                let encrypted_config = self
                    .encryption_service
                    .encrypt_string(&config_json)
                    .map_err(|e| NotificationError::ConfigEncryption {
                        provider_id,
                        reason: e.to_string(),
                    })?;
                active_model.config = Set(encrypted_config);
            }
            if let Some(new_enabled) = update.enabled {
                active_model.enabled = Set(new_enabled);
            }
            if let Some(use_for_account_email) = update.use_for_account_email {
                if use_for_account_email {
                    ensure_account_email_capable(Some(provider_id), &provider_type)?;
                }
                active_model.use_for_account_email = Set(use_for_account_email);
            }
            active_model.updated_at = Set(Utc::now());

            let transaction =
                self.db
                    .begin()
                    .await
                    .map_err(NotificationError::provider_database(
                        provider_id,
                        "start the update",
                    ))?;

            if matches!(approval, ProviderChangeApproval::Projects(_)) {
                let locked = notification_providers::Entity::find_by_id(provider_id)
                    .lock_exclusive()
                    .one(&transaction)
                    .await
                    .map_err(NotificationError::provider_database(
                        provider_id,
                        "lock the configuration",
                    ))?;
                if locked.is_none() {
                    return Ok(None);
                }
                Self::ensure_provider_projects_approved(&transaction, provider_id, approval)
                    .await?;
            }

            // Last: the approval settings are locked after the rows the change
            // itself locks.
            if sends_mail_elsewhere {
                confirm_account_mail_unasked(&transaction, &provider_type)
                    .await
                    .map_err(|error| match error {
                        ConfirmError::Refused(refused) => NotificationError::Clearance(refused),
                        ConfirmError::Database(source) => NotificationError::provider_database(
                            provider_id,
                            "read the approval settings",
                        )(source),
                    })?;
            }

            // Update the provider in the database
            let updated_provider = active_model.update(&transaction).await.map_err(
                NotificationError::provider_database(provider_id, "save the update"),
            )?;

            // Keep the auto-generated catch-all route's display name (baked
            // in at creation time from the provider's name) in sync with a
            // rename, so the Routes list doesn't keep showing a stale name
            // for the provider it belongs to.
            if let Some(new_name) = renamed_to {
                notification_routes::Entity::update_many()
                    .col_expr(
                        notification_routes::Column::Name,
                        sea_orm::sea_query::Expr::value(
                            NotificationRoutingService::catch_all_route_name(
                                provider_id,
                                &new_name,
                            ),
                        ),
                    )
                    .col_expr(
                        notification_routes::Column::UpdatedAt,
                        sea_orm::sea_query::Expr::value(Utc::now()),
                    )
                    .filter(notification_routes::Column::CatchAllProviderId.eq(provider_id))
                    .exec(&transaction)
                    .await
                    .map_err(NotificationError::provider_database(
                        provider_id,
                        "rename the catch-all route",
                    ))?;
            }

            transaction
                .commit()
                .await
                .map_err(NotificationError::provider_database(
                    provider_id,
                    "commit the update",
                ))?;

            Ok(Some(updated_provider))
        } else {
            Ok(None)
        }
    }

    /// Delete a provider. Refused with [`NotificationError::ProviderInUse`]
    /// when a route lists only this provider: the cascade would leave it
    /// enabled with no provider, a state the route endpoints themselves
    /// refuse, and its alerts would go nowhere without anything saying so.
    ///
    /// The provider row is locked for the check and the delete, so a route
    /// assigned to it concurrently waits (its `notification_route_providers`
    /// insert needs the row) and then fails on the deleted provider instead of
    /// slipping in between.
    ///
    /// Whatever projects its routes forward, for a test that is not about who
    /// may do it.
    #[cfg(test)]
    pub(crate) async fn delete_provider(&self, provider_id: i32) -> Result<bool> {
        self.delete_provider_authorized(provider_id, &ProviderChangeApproval::EveryProject)
            .await
    }

    /// [`Self::delete_provider`] only if its routes still forward no project
    /// beyond `approval`, compared under the locks the delete holds.
    ///
    /// The write alone: [`Self::remove_provider`] also decides whether the
    /// caller may delete this provider, and tells the destinations it takes
    /// away.
    pub(crate) async fn delete_provider_authorized(
        &self,
        provider_id: i32,
        approval: &ProviderChangeApproval,
    ) -> Result<bool> {
        let transaction = self
            .db
            .begin()
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "start the delete",
            ))?;
        let provider = notification_providers::Entity::find_by_id(provider_id)
            .lock_exclusive()
            .one(&transaction)
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "load the configuration",
            ))?;

        let Some(provider) = provider else {
            return Ok(false);
        };

        Self::ensure_provider_projects_approved(&transaction, provider_id, approval).await?;

        let stranded = Self::routes_only_served_by(&transaction, provider_id).await?;
        if !stranded.is_empty() {
            let routes = stranded
                .iter()
                .map(|(id, name)| format!("{id} '{name}'"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(NotificationError::ProviderInUse {
                provider_id,
                routes,
            });
        }

        // The provider's auto-generated catch-all route (if any) is
        // removed automatically via the `catch_all_provider_id` FK's
        // ON DELETE CASCADE — no orphaned "All notifications - <name>
        // (provider <id>)" route is left behind.
        provider
            .delete(&transaction)
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "delete the configuration",
            ))?;
        transaction
            .commit()
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "commit the delete",
            ))?;
        Ok(true)
    }

    /// Routes (id, name) whose only provider is `provider_id`, other than the
    /// provider's own catch-all route, sorted by id. Three queries, whatever
    /// the number of routes.
    ///
    /// The routes using the provider are locked (in id order, so overlapping
    /// deletes cannot deadlock) before their other providers are read. Two
    /// providers of one route deleted at once would otherwise each count the
    /// other as the route's remaining provider and both succeed, leaving the
    /// route with none: with the lock, the second waits for the first to
    /// commit, then reads the route without it and refuses (#2109).
    async fn routes_only_served_by<C: sea_orm::ConnectionTrait>(
        db: &C,
        provider_id: i32,
    ) -> Result<Vec<(i32, String)>> {
        let lookup = NotificationError::provider_database(provider_id, "load the routes using");
        let route_ids: Vec<i32> = notification_route_providers::Entity::find()
            .filter(notification_route_providers::Column::ProviderId.eq(provider_id))
            .all(db)
            .await
            .map_err(lookup)?
            .into_iter()
            .map(|assignment| assignment.route_id)
            .collect();
        if route_ids.is_empty() {
            return Ok(Vec::new());
        }

        let routes = notification_routes::Entity::find()
            .filter(notification_routes::Column::Id.is_in(route_ids.iter().copied()))
            .order_by_asc(notification_routes::Column::Id)
            .lock_exclusive()
            .all(db)
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "lock the routes using",
            ))?;

        let shared: std::collections::HashSet<i32> = notification_route_providers::Entity::find()
            .filter(notification_route_providers::Column::RouteId.is_in(route_ids.iter().copied()))
            .filter(notification_route_providers::Column::ProviderId.ne(provider_id))
            .all(db)
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "load the other providers of the routes using",
            ))?
            .into_iter()
            .map(|assignment| assignment.route_id)
            .collect();
        Ok(routes
            .into_iter()
            .filter(|route| !shared.contains(&route.id))
            // Its catch-all route is deleted with it (ON DELETE CASCADE).
            .filter(|route| route.catch_all_provider_id != Some(provider_id))
            .map(|route| (route.id, route.name))
            .collect())
    }

    /// Sends a real test notification through one provider. A delivery
    /// failure is a test *result* (`success: false` with the reason), not an
    /// error; only a missing provider or an unloadable config is an error.
    pub async fn test_provider(&self, provider_id: i32) -> Result<ProviderTestOutcome> {
        let provider = notification_providers::Entity::find_by_id(provider_id)
            .one(self.db.as_ref())
            .await
            .map_err(NotificationError::provider_database(
                provider_id,
                "load the configuration",
            ))?;

        if let Some(provider) = provider {
            let notification_provider = match self.load_provider(&provider).await {
                Ok(loaded) => loaded,
                // The stored config cannot be read: a server-side fault.
                Err(
                    error @ (NotificationError::ConfigDecryption { .. }
                    | NotificationError::ConfigParse { .. }
                    | NotificationError::UnsupportedProviderType { .. }
                    | NotificationError::Database { .. }
                    | NotificationError::ProviderDatabase { .. }),
                ) => return Err(error),
                // Preparing the delivery failed on the destination (a host
                // that does not resolve or resolves to a blocked address, a
                // rejected SMTP sender...): the test ran and its answer is
                // "not delivered", exactly as when the send itself fails.
                Err(error) => {
                    tracing::warn!(
                        provider_id,
                        provider_type = %provider.provider_type,
                        error = %error,
                        "Provider test notification could not be prepared"
                    );
                    return Ok(ProviderTestOutcome {
                        success: false,
                        message: format!("Test notification was not delivered: {error}"),
                    });
                }
            };
            let notification = Notification::new(
                "Temps test notification",
                "This is a test alert from your Temps notification settings. No action is required.",
            );
            // A provider test must exercise delivery, not only configuration.
            // Otherwise the UI can report success while credentials, routing,
            // or the remote destination are unable to accept a message.
            match notification_provider.send_test(&notification).await {
                Ok(message) => Ok(ProviderTestOutcome {
                    success: true,
                    message,
                }),
                Err(error) => {
                    tracing::warn!(
                        provider_id,
                        provider_type = %provider.provider_type,
                        error = %error,
                        "Provider test notification was not delivered"
                    );
                    Ok(ProviderTestOutcome {
                        success: false,
                        message: format!("Test notification was not delivered: {error}"),
                    })
                }
            }
        } else {
            Err(NotificationError::ProviderNotFound { provider_id })
        }
    }

    /// Destinations a notification at `severity` would reach with the current
    /// configuration: enabled providers on enabled routes covering that
    /// severity, plus Temps Cloud when it delivers. The caller names no
    /// project or source, so routes filtered on them count as reachable.
    pub async fn destination_count(
        &self,
        severity: NotificationSeverity,
    ) -> std::result::Result<usize, NotificationRouteError> {
        self.destinations_for(severity, &RouteQuery::any()).await
    }

    /// Destinations a notification at `severity` about exactly `scope` would
    /// reach: routes filtered on another project, environment or source do
    /// not count, nor do ones filtered on any when `scope` has none.
    pub async fn scoped_destination_count(
        &self,
        severity: NotificationSeverity,
        scope: &temps_core::notifications::NotificationScope,
    ) -> std::result::Result<usize, NotificationRouteError> {
        self.destinations_for(severity, &RouteQuery::exactly(scope))
            .await
    }

    /// [`Self::scoped_destination_count`] for several notifications, in the
    /// order given, all counted on one snapshot of the routes
    /// ([`NotificationRoutingService::provider_counts`]).
    pub async fn scoped_destination_counts(
        &self,
        cases: &[(
            NotificationSeverity,
            temps_core::notifications::NotificationScope,
        )],
    ) -> std::result::Result<Vec<usize>, NotificationRouteError> {
        let queries: Vec<(NotificationSeverity, RouteQuery)> = cases
            .iter()
            .map(|(severity, scope)| (*severity, RouteQuery::exactly(scope)))
            .collect();
        let cloud = usize::from(self.cloud_notifications_enabled());
        Ok(self
            .routing_service
            .provider_counts(&queries)
            .await?
            .into_iter()
            .map(|routed| routed + cloud)
            .collect())
    }

    /// Whether a notification about exactly `scope`, at some severity, would
    /// reach a destination: Temps Cloud, or an enabled provider on a route
    /// whose project and source filters accept it.
    pub async fn is_configured_for(
        &self,
        scope: &temps_core::notifications::NotificationScope,
    ) -> std::result::Result<bool, NotificationRouteError> {
        if self.cloud_notifications_enabled() {
            return Ok(true);
        }
        self.routing_service
            .has_routable_provider_for(&RouteQuery::exactly(scope))
            .await
    }

    /// Destinations this exact notification would reach: routes filtered on
    /// another project, environment or source do not count.
    pub async fn notification_destination_count(
        &self,
        notification: &Notification,
    ) -> std::result::Result<usize, NotificationRouteError> {
        self.destinations_for(
            notification.effective_severity(),
            &RouteQuery::for_notification(notification),
        )
        .await
    }

    async fn destinations_for(
        &self,
        severity: NotificationSeverity,
        query: &RouteQuery,
    ) -> std::result::Result<usize, NotificationRouteError> {
        let routed = self
            .routing_service
            .resolve_provider_models(severity, query)
            .await?
            .len();
        Ok(routed + usize::from(self.cloud_notifications_enabled()))
    }

    /// Whether Temps Cloud delivers notifications in addition to the routed
    /// providers. When it does, every notification reaches someone even with
    /// no provider configured locally.
    pub fn cloud_notifications_enabled(&self) -> bool {
        self.cloud
            .as_ref()
            .is_some_and(|cloud| cloud.notifications_enabled())
    }

    /// Whether a notification can reach Temps Cloud now. Disconnecting the
    /// instance leaves [`Self::cloud_notifications_enabled`] as it was.
    pub(crate) fn cloud_notifications_available(&self) -> bool {
        self.cloud
            .as_ref()
            .is_some_and(|cloud| cloud.notifications_available())
    }

    /// Sends a sample notification through one route: once to each provider
    /// assigned to it, at the lowest severity the route matches. Per-provider
    /// failures are reported in the result rather than failing the call, so
    /// the operator can see which destination is broken.
    pub async fn test_route(
        &self,
        route_id: i32,
    ) -> std::result::Result<NotificationRouteTestResult, NotificationRouteError> {
        self.test_route_checked(route_id, None).await
    }

    /// [`Self::test_route`] only if the route still forwards exactly what
    /// `authorized` records, the projects the caller's access was checked
    /// against: a route moved to other projects, or to every project, since
    /// is refused ([`NotificationRouteError::ProjectsChanged`]) before
    /// anything is sent.
    pub async fn test_route_authorized(
        &self,
        route_id: i32,
        authorized: &AuthorizedRouteProjects,
    ) -> std::result::Result<NotificationRouteTestResult, NotificationRouteError> {
        self.test_route_checked(route_id, Some(authorized)).await
    }

    async fn test_route_checked(
        &self,
        route_id: i32,
        authorized: Option<&AuthorizedRouteProjects>,
    ) -> std::result::Result<NotificationRouteTestResult, NotificationRouteError> {
        let (route, forwarded, providers) = self
            .routing_service
            .authorized_route_with_providers(route_id)
            .await?;
        if authorized.is_some_and(|authorized| forwarded != *authorized) {
            return Err(NotificationRouteError::ProjectsChanged { route_id });
        }
        let severity = NotificationRoutingService::parse_severity(&route.min_severity)?;
        let notification = Notification::new(
            format!("Temps test notification: route \"{}\"", route.name),
            "This is a test alert sent through a notification route from your Temps notification settings. No action is required.",
        )
        .with_severity(severity);

        // Together, so the operator waits for the slowest provider and not for
        // the sum of every one that stalls.
        let notification = &notification;
        let sends = providers.into_iter().map(|provider| async move {
            let (status, message) = if !provider.enabled {
                (
                    RouteTestDeliveryStatus::SkippedDisabled,
                    Some("Provider is disabled, so real notifications skip it too".to_string()),
                )
            } else {
                match self.load_provider(&provider).await {
                    Ok(loaded) => match loaded.send_test(notification).await {
                        Ok(_) => (RouteTestDeliveryStatus::Sent, None),
                        Err(error) => {
                            tracing::warn!(
                                route_id,
                                provider_id = provider.id,
                                error = %error,
                                "Route test notification failed to deliver"
                            );
                            (
                                RouteTestDeliveryStatus::Failed,
                                Some(format!("Delivery failed: {error}")),
                            )
                        }
                    },
                    Err(error) => {
                        tracing::warn!(
                            route_id,
                            provider_id = provider.id,
                            error = %error,
                            "Route test could not load provider configuration"
                        );
                        (
                            RouteTestDeliveryStatus::Failed,
                            Some(format!(
                                "Provider configuration could not be loaded: {error}"
                            )),
                        )
                    }
                }
            };
            RouteTestDelivery {
                provider_id: provider.id,
                provider_name: provider.name,
                provider_type: provider.provider_type,
                status,
                message,
            }
        });
        let mut deliveries: Vec<_> = stream::iter(sends)
            .buffer_unordered(MAX_CONCURRENT_DELIVERIES)
            .collect()
            .await;
        // Report them in the order the route lists them.
        deliveries.sort_by_key(|delivery| delivery.provider_id);

        Ok(NotificationRouteTestResult {
            route_id: route.id,
            route_name: route.name,
            route_enabled: route.enabled,
            severity: severity.as_str().to_string(),
            deliveries,
        })
    }

    // Add a method to clean up old notifications
    pub async fn cleanup_old_notifications(&self, retention_days: i64) -> Result<()> {
        let cutoff = Utc::now() - Duration::days(retention_days);

        notifications::Entity::delete_many()
            .filter(notifications::Column::CreatedAt.lt(cutoff))
            .exec(self.db.as_ref())
            .await
            .map_err(NotificationError::database("delete old notifications"))?;

        Ok(())
    }
}

// Implement the core NotificationService trait for integration with other services
#[async_trait]
impl CoreNotificationService for NotificationService {
    async fn send_email(&self, message: EmailMessage) -> Result<(), CoreNotificationError> {
        // Convert EmailMessage to our internal notification format
        let notification = Notification {
            id: uuid::Uuid::new_v4().to_string(),
            title: message.subject,
            message: message.body,
            notification_type: NotificationType::Info,
            priority: NotificationPriority::Normal,
            severity: None,
            timestamp: Utc::now(),
            metadata: [
                ("to".to_string(), message.to.join(", ")),
                ("from".to_string(), message.from.unwrap_or_default()),
                ("reply_to".to_string(), message.reply_to.unwrap_or_default()),
            ]
            .into_iter()
            .collect(),
            bypass_throttling: false,
            ..Default::default()
        };

        match self.send_notification(notification).await {
            Ok(_) => Ok(()),
            Err(e) => Err(CoreNotificationError::SendError(e.to_string())),
        }
    }

    async fn send_transactional_email(
        &self,
        message: EmailMessage,
    ) -> Result<(), CoreNotificationError> {
        if message.to.is_empty() {
            return Err(CoreNotificationError::InvalidRecipient(
                "Transactional email has no recipients".to_string(),
            ));
        }

        let providers = self
            .get_enabled_email_providers()
            .await
            .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))?;

        if providers.is_empty() {
            return Err(CoreNotificationError::ServiceUnavailable(
                "No enabled email provider is configured".to_string(),
            ));
        }

        deliver_to_recipients(&providers, &message).await
    }

    async fn send_account_email(&self, message: EmailMessage) -> Result<(), CoreNotificationError> {
        if message.to.is_empty() {
            return Err(CoreNotificationError::InvalidRecipient(
                "Account email has no recipients".to_string(),
            ));
        }

        let providers = self
            .get_account_email_providers()
            .await
            .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))?;

        // No fallback to the other email providers: one that was not marked
        // may be run by whoever added it.
        if providers.is_empty() {
            warn!("Account email not sent: no enabled email provider is marked for account emails");
            return Err(CoreNotificationError::AccountEmailNotConfigured);
        }

        deliver_to_recipients(&providers, &message).await
    }

    async fn is_account_email_configured(&self) -> Result<bool, CoreNotificationError> {
        let count = Self::account_email_providers_query()
            .count(self.db.as_ref())
            .await
            .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))?;
        Ok(count > 0)
    }

    async fn send_account_notice(
        &self,
        message: EmailMessage,
    ) -> Result<bool, CoreNotificationError> {
        self.send_through_any_email_provider(message).await
    }

    async fn is_email_provider_configured(&self) -> Result<bool, CoreNotificationError> {
        let count = notification_providers::Entity::find()
            .filter(notification_providers::Column::Enabled.eq(true))
            .filter(notification_providers::Column::ProviderType.eq("email"))
            .count(self.db.as_ref())
            .await
            .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))?;
        Ok(count > 0)
    }

    async fn send_notification(
        &self,
        notification_data: NotificationData,
    ) -> Result<(), CoreNotificationError> {
        let notification = notification_from_core(notification_data);
        match self.send_notification(notification).await {
            Ok(_) => Ok(()),
            Err(e) => Err(CoreNotificationError::SendError(e.to_string())),
        }
    }

    async fn send_notification_excluding(
        &self,
        notification_data: NotificationData,
        excluded_provider_kinds: &[&str],
    ) -> Result<(), CoreNotificationError> {
        let notification = notification_from_core(notification_data);
        let batch_key = Self::get_batch_key(&notification);
        let options = SendOptions {
            excluded_provider_kinds,
            ..SendOptions::default()
        };
        self.deliver_with_options(notification, batch_key, options)
            .await
            .map(|_| ())
            .map_err(|e| CoreNotificationError::SendError(e.to_string()))
    }

    fn cloud_account(&self) -> Option<String> {
        self.cloud.as_ref().and_then(|cloud| cloud.account())
    }

    async fn deliver_alert(
        &self,
        alert: AlertDelivery<'_>,
    ) -> Result<AlertOutcome, CoreNotificationError> {
        let notification = notification_from_core(alert.notification);
        let batch_key = Self::get_alert_batch_key(&notification, alert.only_destinations);
        let options = SendOptions {
            excluded_provider_kinds: alert.excluded_provider_kinds,
            only_destinations: alert.only_destinations,
            alert: Some(RepeatedAlert {
                counted: alert.counted,
                cloud_account: alert.cloud_account,
            }),
        };
        let delivery = self
            .deliver_with_options(notification, batch_key, options)
            .await
            .map_err(|e| CoreNotificationError::SendError(e.to_string()))?;
        Ok(match delivery {
            Delivery::Batched { until, accepted } => AlertOutcome::Throttled { until, accepted },
            Delivery::AlreadyAccepted => AlertOutcome::Delivered {
                destinations: Vec::new(),
            },
            Delivery::Sent {
                accepted,
                refused,
                for_good,
                ..
            } => match (accepted.is_empty(), refused.is_empty()) {
                (false, _) => AlertOutcome::Delivered {
                    destinations: accepted,
                },
                (true, true) => AlertOutcome::NoDestination,
                (true, false) => AlertOutcome::Undelivered {
                    reason: refusal_summary(refused, for_good),
                    for_good,
                },
            },
        })
    }

    async fn send_notification_confirmed(
        &self,
        notification_data: NotificationData,
    ) -> Result<bool, CoreNotificationError> {
        let notification = notification_from_core(notification_data);
        let batch_key = Self::get_batch_key(&notification);
        let delivery = self
            .deliver_with_batch_key(notification, batch_key)
            .await
            .map_err(|e| CoreNotificationError::SendError(e.to_string()))?;
        Ok(matches!(delivery, Delivery::Sent { accepted, .. } if !accepted.is_empty()))
    }

    async fn open_episode(
        &self,
        batch_key: &str,
        notification: NotificationData,
    ) -> Result<bool, CoreNotificationError> {
        self.open_episode(batch_key, notification_from_core(notification))
            .await
            .map_err(|e| {
                CoreNotificationError::SendError(format!(
                    "Could not open notification episode '{batch_key}': {e}"
                ))
            })
    }

    async fn close_episode(&self, batch_key: &str) -> Result<(), CoreNotificationError> {
        self.close_episode(batch_key).await.map_err(|e| {
            CoreNotificationError::SendError(format!(
                "Could not close notification episode '{batch_key}': {e}"
            ))
        })
    }

    async fn is_configured(&self) -> Result<bool, CoreNotificationError> {
        match self.is_configured().await {
            Ok(configured) => Ok(configured),
            Err(e) => Err(CoreNotificationError::ConfigurationError(e.to_string())),
        }
    }

    async fn destination_count(
        &self,
        severity: &str,
        scope: &temps_core::notifications::NotificationScope,
    ) -> Result<Option<usize>, CoreNotificationError> {
        let severity = NotificationRoutingService::parse_severity(severity)
            .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))?;
        self.scoped_destination_count(severity, scope)
            .await
            .map(Some)
            .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))
    }

    async fn destination_counts(
        &self,
        cases: &[(String, temps_core::notifications::NotificationScope)],
    ) -> Result<Vec<Option<usize>>, CoreNotificationError> {
        let cases = cases
            .iter()
            .map(|(severity, scope)| {
                NotificationRoutingService::parse_severity(severity)
                    .map(|severity| (severity, *scope))
                    .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.scoped_destination_counts(&cases)
            .await
            .map(|counts| counts.into_iter().map(Some).collect())
            .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))
    }

    async fn is_configured_for(
        &self,
        scope: &temps_core::notifications::NotificationScope,
    ) -> Result<bool, CoreNotificationError> {
        self.is_configured_for(scope)
            .await
            .map_err(|e| CoreNotificationError::ConfigurationError(e.to_string()))
    }
}

/// What became of a notification sent under a batch key.
/// What became of a notification, from [`NotificationService::deliver_notification`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationOutcome {
    /// `destinations` accepted it.
    Delivered { destinations: usize },
    /// Held back: a similar notification was sent moments ago, and this one
    /// is counted on it.
    Throttled,
    /// No destination accepted it: none is configured, or every one failed.
    Undelivered,
}

enum Delivery {
    /// Throttled: counted on the previous row, not sent before `until`.
    Batched {
        until: DateTime<Utc>,
        /// Whether what it repeats was accepted.
        accepted: bool,
    },
    /// Recorded as `row`.
    Sent {
        row: Box<notifications::Model>,
        /// The destinations that took it.
        accepted: Vec<String>,
        /// The types of those that did not.
        refused: Vec<String>,
        /// None of these will accept it later either.
        for_good: bool,
    },
    /// An alert a destination accepted in an earlier attempt: not sent again.
    AlreadyAccepted,
}

/// Why an alert reached nobody, for whoever can see the alarm: which types of
/// destination did not take it, and not their addresses or answers, which
/// only administrators may see and are in the server's log. One refused
/// `for_good` needs somebody to change something first.
fn refusal_summary(mut refused: Vec<String>, for_good: bool) -> String {
    let count = refused.len();
    refused.sort_unstable();
    refused.dedup();
    let kinds = refused.join(", ");
    let summary = match count {
        1 => format!("The notification destination ({kinds}) did not accept it"),
        _ => format!("None of the {count} notification destinations ({kinds}) accepted it"),
    };
    if for_good {
        format!("{summary}, and sending it again would not change that: check the settings")
    } else {
        summary
    }
}

/// Whether an episode row's metadata says its condition cleared.
fn episode_cleared(metadata: &str) -> bool {
    episode_marked(metadata, NotificationService::EPISODE_CLEARED_AT)
}

/// Whether an episode row still holds its episode open: its condition has
/// not cleared, and some destination accepted it.
fn episode_open(metadata: &str) -> bool {
    !episode_cleared(metadata)
        && !episode_marked(metadata, NotificationService::EPISODE_UNDELIVERED_AT)
}

fn episode_marked(metadata: &str, marker: &str) -> bool {
    serde_json::from_str::<std::collections::HashMap<String, String>>(metadata)
        .map(|m| m.contains_key(marker))
        .unwrap_or(false)
}

/// The core trait's notification as this crate's.
pub(crate) fn notification_from_core(notification_data: NotificationData) -> Notification {
    Notification {
        id: notification_data.id,
        title: notification_data.title,
        message: notification_data.message,
        notification_type: match notification_data.notification_type {
            temps_core::notifications::NotificationType::Info => NotificationType::Info,
            temps_core::notifications::NotificationType::Warning => NotificationType::Warning,
            temps_core::notifications::NotificationType::Error => NotificationType::Error,
            temps_core::notifications::NotificationType::Alert => NotificationType::Alert,
        },
        priority: match notification_data.priority {
            temps_core::notifications::NotificationPriority::Low => NotificationPriority::Low,
            temps_core::notifications::NotificationPriority::Normal => NotificationPriority::Normal,
            temps_core::notifications::NotificationPriority::High => NotificationPriority::High,
            temps_core::notifications::NotificationPriority::Critical => {
                NotificationPriority::Critical
            }
        },
        severity: notification_data
            .severity
            .and_then(|s| NotificationSeverity::from_str(&s)),
        timestamp: notification_data.timestamp,
        metadata: notification_data.metadata,
        bypass_throttling: notification_data.bypass_throttling,
        project_id: notification_data.project_id,
        environment_id: notification_data.environment_id,
        source: notification_data.source,
        extra_sources: notification_data.extra_sources,
    }
}

/// At most this many marked providers are listed by
/// [`NotificationService::account_email_setup`]; an instance marks one or two.
pub const ACCOUNT_EMAIL_SETUP_MAX_MARKED: u64 = 100;

/// An email provider marked for account emails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkedAccountEmailProvider {
    pub id: i32,
    pub name: String,
    pub enabled: bool,
}

/// What decides whether account emails are sent: see
/// [`NotificationService::account_email_setup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountEmailSetup {
    /// Email providers of any state.
    pub email_providers: u64,
    /// Providers marked for account emails, enabled ones first.
    pub marked: Vec<MarkedAccountEmailProvider>,
}

impl AccountEmailSetup {
    /// Account emails are sent only through a marked provider that is enabled.
    pub fn configured(&self) -> bool {
        self.marked.iter().any(|provider| provider.enabled)
    }
}

#[derive(Debug, Serialize)]
pub struct EmailProviderConfig {
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: String,
    pub password: String,
    pub from_address: String,
    pub from_name: String,
    pub to_addresses: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct SlackProviderConfig {
    pub webhook_url: String,
    pub channel: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WebhookProviderConfig {
    pub url: String,
    #[serde(default = "default_http_method")]
    pub method: String,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

// Notification Preferences Service
fn default_backup_successes_enabled() -> bool {
    true
}

fn default_weekly_digest_enabled() -> bool {
    true
}

fn default_digest_send_day() -> String {
    "monday".to_string()
}

fn default_digest_send_time() -> String {
    "09:00".to_string()
}

fn default_digest_sections() -> crate::digest::DigestSections {
    crate::digest::DigestSections {
        performance: true,
        deployments: true,
        errors: true,
        funnels: true,
        projects: true,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationPreferences {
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
    #[serde(default = "default_backup_successes_enabled")]
    pub backup_successes_enabled: bool,
    pub s3_connection_issues_enabled: bool,
    pub retention_policy_violations_enabled: bool,

    // Route Monitoring
    pub route_downtime_enabled: bool,
    pub load_balancer_issues_enabled: bool,

    // Weekly Digest Settings
    #[serde(default = "default_weekly_digest_enabled")]
    pub weekly_digest_enabled: bool,
    #[serde(default = "default_digest_send_day")]
    pub digest_send_day: String, // "monday" | "friday" | "sunday"
    #[serde(default = "default_digest_send_time")]
    pub digest_send_time: String, // "09:00" format (24-hour)
    #[serde(default = "default_digest_sections")]
    pub digest_sections: crate::digest::DigestSections,
}

impl Default for NotificationPreferences {
    fn default() -> Self {
        Self {
            email_enabled: true,
            // On, like email: a Slack provider has always been sent to
            // whatever this said, and what reads it (failed deployment
            // alerts) must not skip one the operator set up and never
            // turned off.
            slack_enabled: true,
            batch_similar_notifications: true,
            minimum_severity: "warning".to_string(),

            deployment_failures_enabled: true,
            build_errors_enabled: true,
            runtime_errors_enabled: true,
            error_threshold: 200,
            error_time_window: 5,

            ssl_expiration_enabled: true,
            ssl_days_before_expiration: 30,
            domain_expiration_enabled: true,
            dns_changes_enabled: true,

            backup_failures_enabled: true,
            backup_successes_enabled: true,
            s3_connection_issues_enabled: true,
            retention_policy_violations_enabled: true,

            route_downtime_enabled: true,
            load_balancer_issues_enabled: true,

            weekly_digest_enabled: true,
            digest_send_day: "monday".to_string(),
            digest_send_time: "09:00".to_string(),
            digest_sections: crate::digest::DigestSections::default(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NotificationPreferencesError {
    #[error("Failed to {operation} notification preferences: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Failed to {operation} notification preferences: {source}")]
    Serialization {
        operation: &'static str,
        #[source]
        source: serde_json::Error,
    },
    /// A value the caller sent can never work (a negative threshold, a digest
    /// time that is not a clock time). Refused before anything is stored.
    #[error("Invalid notification preferences: {field} {reason}")]
    Validation { field: &'static str, reason: String },
}

/// Weekdays `DigestScheduler::parse_weekday` understands. Anything else is
/// silently treated as Monday there, so it is refused when saved.
const DIGEST_SEND_DAYS: &[&str] = &[
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "mon",
    "tue",
    "wed",
    "thu",
    "fri",
    "sat",
    "sun",
];

/// Whether `time` is a 24-hour `HH:MM` clock time between 00:00 and 23:59.
fn is_valid_digest_send_time(time: &str) -> bool {
    let Some((hour, minute)) = time.split_once(':') else {
        return false;
    };
    let two_digits = |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
    if !two_digits(hour) || !two_digits(minute) {
        return false;
    }
    matches!((hour.parse::<u32>(), minute.parse::<u32>()), (Ok(h), Ok(m)) if h < 24 && m < 60)
}

impl NotificationPreferences {
    /// Refuse values that would silently disable or break an alert.
    ///
    /// Only checked when preferences are written: preferences stored before
    /// this check existed still load, so the console can show and correct
    /// them.
    pub fn validate(&self) -> Result<(), NotificationPreferencesError> {
        let invalid = |field: &'static str, reason: String| {
            Err(NotificationPreferencesError::Validation { field, reason })
        };
        if NotificationSeverity::from_str(&self.minimum_severity).is_none() {
            return invalid(
                "minimum_severity",
                format!(
                    "'{}' is not a severity; use one of debug, info, warning, error, critical \
                     or emergency",
                    self.minimum_severity
                ),
            );
        }
        for (field, value) in [
            ("error_threshold", self.error_threshold),
            ("error_time_window", self.error_time_window),
            (
                "ssl_days_before_expiration",
                self.ssl_days_before_expiration,
            ),
        ] {
            if value < 1 {
                return invalid(field, format!("is {value}; it must be at least 1"));
            }
        }
        if !DIGEST_SEND_DAYS.contains(&self.digest_send_day.to_lowercase().as_str()) {
            return invalid(
                "digest_send_day",
                format!(
                    "'{}' is not a day of the week; use monday to sunday",
                    self.digest_send_day
                ),
            );
        }
        if !is_valid_digest_send_time(&self.digest_send_time) {
            return invalid(
                "digest_send_time",
                format!(
                    "'{}' is not a time; use 24-hour HH:MM between 00:00 and 23:59",
                    self.digest_send_time
                ),
            );
        }
        Ok(())
    }
}

impl NotificationPreferencesError {
    fn database(operation: &'static str) -> impl FnOnce(sea_orm::DbErr) -> Self {
        move |source| Self::Database { operation, source }
    }
}

pub struct NotificationPreferencesService {
    db: Arc<DatabaseConnection>,
}

impl NotificationPreferencesService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    pub async fn get_preferences(
        &self,
    ) -> Result<NotificationPreferences, NotificationPreferencesError> {
        let record = notification_preferences::Entity::find()
            .one(self.db.as_ref())
            .await
            .map_err(NotificationPreferencesError::database("load"))?;

        match record {
            Some(record) => {
                let preferences: NotificationPreferences =
                    serde_json::from_str(&record.preferences).map_err(|source| {
                        NotificationPreferencesError::Serialization {
                            operation: "deserialize",
                            source,
                        }
                    })?;
                Ok(preferences)
            }
            None => {
                info!("No notification preferences found, returning defaults");
                Ok(NotificationPreferences::default())
            }
        }
    }

    pub async fn update_preferences(
        &self,
        preferences: NotificationPreferences,
    ) -> Result<NotificationPreferences, NotificationPreferencesError> {
        preferences.validate()?;
        let preferences_json = serde_json::to_string(&preferences).map_err(|source| {
            NotificationPreferencesError::Serialization {
                operation: "serialize",
                source,
            }
        })?;

        let record = notification_preferences::Entity::find()
            .one(self.db.as_ref())
            .await
            .map_err(NotificationPreferencesError::database("load"))?;

        match record {
            Some(record) => {
                let mut active_model: notification_preferences::ActiveModel = record.into();
                active_model.preferences = Set(preferences_json);
                active_model.updated_at = Set(Utc::now());

                active_model
                    .update(self.db.as_ref())
                    .await
                    .map_err(NotificationPreferencesError::database("update"))?;
            }
            None => {
                let new_pref = notification_preferences::ActiveModel {
                    preferences: Set(preferences_json),
                    created_at: Set(Utc::now()),
                    updated_at: Set(Utc::now()),
                    ..Default::default()
                };

                new_pref
                    .insert(self.db.as_ref())
                    .await
                    .map_err(NotificationPreferencesError::database("create"))?;
            }
        }

        info!("Updated notification preferences");
        Ok(preferences)
    }

    pub async fn delete_preferences(&self) -> Result<(), NotificationPreferencesError> {
        notification_preferences::Entity::delete_many()
            .exec(self.db.as_ref())
            .await
            .map_err(NotificationPreferencesError::database("delete"))?;

        info!("Deleted notification preferences");
        Ok(())
    }
}

#[cfg(test)]
mod admin_recipients_tests;
#[cfg(test)]
mod alert_delivery_tests;
#[cfg(test)]
mod provider_channel_tests;
#[cfg(test)]
mod timeout_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::MockDatabase;
    use std::sync::Mutex;
    use temps_test_utils::TestDatabase;

    macro_rules! test_database_or_skip {
        () => {
            match TestDatabase::with_migrations().await {
                Ok(test_db) => test_db,
                Err(error) => {
                    let message = format!("{error:#}");
                    if temps_test_utils::is_container_runtime_unavailable(&message) {
                        eprintln!("Skipping Docker-dependent notification test: {message}");
                        return;
                    }
                    panic!("Failed to set up notification test database: {message}");
                }
            }
        };
    }

    fn create_test_notification() -> Notification {
        Notification {
            id: "test-123".to_string(),
            title: "Test Notification".to_string(),
            message: "This is a test message".to_string(),
            notification_type: NotificationType::Info,
            priority: NotificationPriority::Normal,
            severity: None,
            timestamp: Utc::now(),
            metadata: vec![
                ("key1".to_string(), "value1".to_string()),
                ("key2".to_string(), "value2".to_string()),
            ]
            .into_iter()
            .collect(),
            bypass_throttling: false,
            ..Default::default()
        }
    }

    pub(super) struct MockManagedNotificationSender {
        enabled: bool,
        available: bool,
        fail_delivery: bool,
        /// How many more requests find Temps Cloud away.
        away_for: std::sync::atomic::AtomicUsize,
        /// What identifiers are keyed with; another link has another.
        link: Mutex<&'static str>,
        /// Every request made, the ones that found it away included.
        pub(super) calls: std::sync::atomic::AtomicUsize,
        pub(super) pseudonym_inputs: Mutex<Vec<String>>,
        /// The requests it accepted.
        pub(super) requests: Mutex<Vec<ManagedNotificationRequest>>,
    }

    impl MockManagedNotificationSender {
        pub(super) fn new(enabled: bool, available: bool) -> Self {
            Self {
                enabled,
                available,
                fail_delivery: false,
                away_for: std::sync::atomic::AtomicUsize::new(0),
                link: Mutex::new(
                    "8f1d1f5408e49b72e91fe5f10f6c11075b0fd7806ab9c2f49625a4ec638c2ea9",
                ),
                calls: std::sync::atomic::AtomicUsize::new(0),
                pseudonym_inputs: Mutex::new(Vec::new()),
                requests: Mutex::new(Vec::new()),
            }
        }

        /// Refuses every notification for good.
        pub(super) fn failing() -> Self {
            Self {
                fail_delivery: true,
                ..Self::new(true, true)
            }
        }

        /// Linked and switched on, and away for the next `requests` requests.
        pub(super) fn away_for(requests: usize) -> Self {
            Self {
                away_for: std::sync::atomic::AtomicUsize::new(requests),
                ..Self::new(true, true)
            }
        }

        /// The instance is linked again, to another account.
        pub(super) fn link_again(&self) {
            *self.link.lock().unwrap() =
                "1b0c7d3e5f92a4866bd0e1f7a3c5928d4e6f708192a3b4c5d6e7f8091a2b3c4d";
        }

        /// One request, as the backend answers it.
        fn request(
            &self,
            request: &ManagedNotificationRequest,
        ) -> std::result::Result<(), CloudNotificationError> {
            use std::sync::atomic::Ordering;
            if self.fail_delivery {
                return Err(CloudNotificationError::Delivery);
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            let away = self
                .away_for
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                });
            if away.is_ok() {
                return Err(CloudNotificationError::Unavailable);
            }
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request.clone());
            Ok(())
        }
    }

    #[async_trait]
    impl ManagedNotificationSender for MockManagedNotificationSender {
        fn notifications_enabled(&self) -> bool {
            self.enabled
        }

        fn notifications_available(&self) -> bool {
            self.available
        }

        fn pseudonymize_notification_id(
            &self,
            notification_id: &str,
        ) -> std::result::Result<String, CloudNotificationError> {
            if !self.available {
                return Err(CloudNotificationError::Pseudonymization);
            }
            self.pseudonym_inputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(notification_id.to_string());
            Ok(self.link.lock().unwrap().to_string())
        }

        /// Like the client: three requests at most, one after the other.
        async fn send_managed_notification(
            &self,
            request: &ManagedNotificationRequest,
        ) -> std::result::Result<(), CloudNotificationError> {
            for _ in 0..3 {
                match self.request(request) {
                    Err(CloudNotificationError::Unavailable) => {}
                    answered => return answered,
                }
            }
            Err(CloudNotificationError::Unavailable)
        }

        fn account(&self) -> Option<String> {
            Some(self.link.lock().unwrap().to_string())
        }

        async fn send_managed_notification_to(
            &self,
            account: &str,
            request: &ManagedNotificationRequest,
        ) -> std::result::Result<(), CloudNotificationError> {
            if self.account().as_deref() != Some(account) {
                return Err(CloudNotificationError::LinkReplaced);
            }
            self.send_managed_notification(request).await
        }

        async fn send_managed_notification_once(
            &self,
            _notification_id: &str,
            request: &ManagedNotificationRequest,
        ) -> std::result::Result<(), CloudNotificationError> {
            if request.source_notification_id != *self.link.lock().unwrap() {
                return Err(CloudNotificationError::LinkReplaced);
            }
            self.request(request)
        }
    }

    pub(super) fn service_with_managed_sender(
        db: Arc<DatabaseConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
        cloud: Arc<dyn ManagedNotificationSender>,
    ) -> NotificationService {
        NotificationService {
            routing_service: NotificationRoutingService::new(db.clone()),
            channel_changes: Arc::new(tokio::sync::Mutex::new(())),
            cloud_retries: Arc::default(),
            db,
            encryption_service,
            cloud: Some(cloud),
        }
    }

    pub(super) fn episode_row(metadata: &str) -> notifications::Model {
        notifications::Model {
            id: 7,
            notification_id: "n-7".to_string(),
            title: "Nobody can reach production yet".to_string(),
            message: "m".to_string(),
            notification_type: "warning".to_string(),
            priority: "normal".to_string(),
            metadata: metadata.to_string(),
            created_at: Utc::now(),
            sent_at: None,
            batch_key: "reachability:4".to_string(),
            occurrence_count: 1,
            next_allowed_at: Utc::now(),
            is_read: false,
            read_at: None,
        }
    }

    fn episode_service(db: Arc<DatabaseConnection>) -> NotificationService {
        NotificationService {
            routing_service: NotificationRoutingService::new(db.clone()),
            channel_changes: Arc::new(tokio::sync::Mutex::new(())),
            cloud_retries: Arc::default(),
            db,
            encryption_service: Arc::new(temps_core::EncryptionService::new_from_password(
                "notification-episode-test",
            )),
            cloud: None,
        }
    }

    #[test]
    fn an_episode_is_cleared_only_by_its_marker() {
        assert!(!episode_cleared("{}"));
        assert!(!episode_cleared("not json"));
        assert!(episode_cleared(
            r#"{"episode_cleared_at":"2026-10-25T10:00:00Z","kind":"reachability"}"#
        ));
    }

    #[tokio::test]
    async fn an_open_episode_is_not_sent_again() {
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![episode_row(r#"{"kind":"reachability"}"#)]])
                .into_connection(),
        );
        let service = episode_service(db.clone());
        let sent = service
            .open_episode("reachability:4", create_test_notification())
            .await
            .unwrap();
        assert!(!sent, "a warning that persists must notify once");
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the mock database")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "only the lookup runs: nothing is inserted");
    }

    #[tokio::test]
    async fn closing_an_episode_marks_the_newest_row() {
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![episode_row(r#"{"kind":"reachability"}"#)]])
                .append_query_results([vec![episode_row(
                    r#"{"episode_cleared_at":"2026-10-25T10:00:00Z","kind":"reachability"}"#,
                )]])
                .into_connection(),
        );
        let service = episode_service(db.clone());
        service.close_episode("reachability:4").await.unwrap();
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the mock database")
            .into_transaction_log();
        assert_eq!(log.len(), 2);
        let update = &log[1].statements()[0];
        assert!(update.sql.starts_with("UPDATE"));
        assert!(
            format!("{:?}", update.values).contains("episode_cleared_at"),
            "the marker is written into the row's metadata"
        );
    }

    #[test]
    fn an_undelivered_episode_is_not_open() {
        assert!(episode_open(r#"{"kind":"reachability"}"#));
        assert!(!episode_open(
            r#"{"episode_undelivered_at":"2026-10-25T10:00:00Z"}"#
        ));
        assert!(!episode_open(
            r#"{"episode_cleared_at":"2026-10-25T10:00:00Z"}"#
        ));
    }

    #[tokio::test]
    async fn an_episode_nobody_received_is_sent_again() {
        let undelivered = r#"{"episode_undelivered_at":"2026-10-25T10:00:00Z"}"#;
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                // The previous open reached nobody: not an open episode.
                .append_query_results([vec![episode_row(undelivered)]])
                // send: the throttle lookup, then the inserted row.
                .append_query_results([vec![episode_row(undelivered)]])
                .append_query_results([vec![episode_row("{}")]])
                // No route is enabled: no destination.
                .append_query_results([Vec::<temps_entities::notification_routes::Model>::new()])
                // The row is marked undelivered again.
                .append_query_results([vec![episode_row(undelivered)]])
                .into_connection(),
        );
        let service = episode_service(db.clone());
        let sent = service
            .open_episode("reachability:4", create_test_notification())
            .await
            .unwrap();
        assert!(!sent, "nobody received it, so the episode is not open");
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the mock database")
            .into_transaction_log();
        assert_eq!(log.len(), 6, "{log:?}");
        assert!(log[2].statements()[0].sql.starts_with("INSERT"));
        // log[4] holds back repeats: nothing was tried, so nothing is retried soon.
        assert!(log[4].statements()[0].sql.contains("next_allowed_at"));
        let update = &log[5].statements()[0];
        assert!(update.sql.starts_with("UPDATE"));
        assert!(
            format!("{:?}", update.values).contains("episode_undelivered_at"),
            "the row is left retryable"
        );
    }

    #[tokio::test]
    async fn a_confirmed_send_reports_whether_anyone_received_it() {
        let test_db = test_database_or_skip!();
        let service = |cloud: MockManagedNotificationSender| {
            service_with_managed_sender(
                test_db.db.clone(),
                Arc::new(temps_core::EncryptionService::new_from_password(
                    "confirmed-send-test",
                )),
                Arc::new(cloud),
            )
        };
        let data = |title: &str| NotificationData {
            id: "confirmed-send".into(),
            title: title.into(),
            message: "m".into(),
            notification_type: temps_core::notifications::NotificationType::Warning,
            priority: temps_core::notifications::NotificationPriority::High,
            severity: None,
            timestamp: Utc::now(),
            metadata: Default::default(),
            bypass_throttling: false,
            ..Default::default()
        };
        let failing = service(MockManagedNotificationSender::failing());
        let working = service(MockManagedNotificationSender::new(true, true));
        let (failing, working): (&dyn CoreNotificationService, &dyn CoreNotificationService) =
            (&failing, &working);

        let lost = failing.send_notification_confirmed(data("lost")).await;
        assert!(!lost.expect("send"), "every destination failed");
        let batched = working.send_notification_confirmed(data("lost")).await;
        assert!(
            !batched.expect("send"),
            "throttled behind a send that reached nobody"
        );
        let delivered = working.send_notification_confirmed(data("delivered")).await;
        assert!(delivered.expect("send"));
    }

    /// When the newest notification titled `title` may be repeated, from now.
    async fn repeat_allowed_in(db: &DatabaseConnection, title: &str) -> Duration {
        let row = notifications::Entity::find()
            .filter(notifications::Column::Title.eq(title))
            .order_by_desc(notifications::Column::Id)
            .one(db)
            .await
            .expect("read the notification")
            .expect("the notification was recorded");
        row.next_allowed_at - Utc::now()
    }

    /// A send no destination accepted, or that its caller gave up on, does
    /// not hold back the retry for the hour (or day) an accepted one does.
    #[tokio::test]
    async fn a_send_nobody_accepted_is_retried_within_minutes() {
        let test_db = test_database_or_skip!();
        let service = |cloud: MockManagedNotificationSender| {
            service_with_managed_sender(
                test_db.db.clone(),
                Arc::new(temps_core::EncryptionService::new_from_password(
                    "unaccepted-send-test",
                )),
                Arc::new(cloud),
            )
        };
        let data = |title: &str| NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: title.into(),
            message: "m".into(),
            notification_type: temps_core::notifications::NotificationType::Warning,
            priority: temps_core::notifications::NotificationPriority::Normal,
            timestamp: Utc::now(),
            ..Default::default()
        };
        let failing = service(MockManagedNotificationSender::failing());
        let working = service(MockManagedNotificationSender::new(true, true));
        let unconfigured = service(MockManagedNotificationSender::new(false, false));
        let (failing, working, unconfigured): (
            &dyn CoreNotificationService,
            &dyn CoreNotificationService,
            &dyn CoreNotificationService,
        ) = (&failing, &working, &unconfigured);

        let lost = failing.send_notification_confirmed(data("lost")).await;
        assert!(!lost.expect("send"), "every destination failed");
        let wait = repeat_allowed_in(&test_db.db, "lost").await;
        assert!(
            wait < Duration::minutes(5),
            "retried by the next five-minute run, not in {wait}"
        );

        // The short gap over, the retry goes out, and now that somebody got
        // it repeats wait the whole gap.
        notifications::Entity::update_many()
            .col_expr(
                notifications::Column::NextAllowedAt,
                sea_orm::sea_query::Expr::value(Utc::now() - Duration::seconds(1)),
            )
            .filter(notifications::Column::Title.eq("lost"))
            .exec(test_db.db.as_ref())
            .await
            .expect("let the short gap pass");
        let retried = working.send_notification_confirmed(data("lost")).await;
        assert!(retried.expect("send"), "the retry is not batched");
        assert!(repeat_allowed_in(&test_db.db, "lost").await > Duration::hours(23));

        // With no destination at all nothing was tried: the whole gap, so a
        // server without providers does not record a row every few minutes.
        let nowhere = unconfigured
            .send_notification_confirmed(data("nowhere"))
            .await;
        assert!(!nowhere.expect("send"));
        assert!(repeat_allowed_in(&test_db.db, "nowhere").await > Duration::hours(23));
    }

    /// Notifications routed at different severities never share a throttle
    /// row; ones routed at the same severity do, whether it was set or
    /// derived from the priority.
    #[test]
    fn the_throttle_key_follows_the_routing_severity() {
        let at = |severity: Option<NotificationSeverity>| {
            NotificationService::get_batch_key(&Notification {
                severity,
                ..Notification::new("Resolved: job", "m")
            })
        };
        assert_eq!(
            at(Some(NotificationSeverity::Critical)),
            "Info:Normal:critical:Resolved: job"
        );
        assert_ne!(
            at(Some(NotificationSeverity::Warning)),
            at(Some(NotificationSeverity::Critical))
        );
        assert_eq!(
            at(None),
            at(Some(NotificationSeverity::Warning)),
            "a normal priority is routed as a warning"
        );
    }

    /// Two monitors with the same slug fail and recover under the same
    /// titles. Neither's first failure nor its all-clear counts as a repeat
    /// of the other's, while its own repeats are still batched.
    #[tokio::test]
    async fn monitors_sharing_a_title_do_not_throttle_each_other() {
        let test_db = test_database_or_skip!();
        let service = service_with_managed_sender(
            test_db.db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "monitor-throttle-test",
            )),
            Arc::new(MockManagedNotificationSender::new(true, true)),
        );
        let service: &dyn CoreNotificationService = &service;
        for (title, priority) in [
            (
                "Cron monitor nightly is failing",
                temps_core::notifications::NotificationPriority::Low,
            ),
            (
                "Resolved: Cron monitor nightly is failing",
                temps_core::notifications::NotificationPriority::Normal,
            ),
        ] {
            for (monitor, delivered) in [("1", true), ("2", true), ("1", false), ("2", false)] {
                let sent = service
                    .send_notification_confirmed(NotificationData {
                        title: title.into(),
                        message: "m".into(),
                        notification_type: temps_core::notifications::NotificationType::Info,
                        priority: priority.clone(),
                        severity: Some("info".into()),
                        metadata: [(
                            temps_core::notifications::CRON_MONITOR_ID_KEY.to_string(),
                            monitor.to_string(),
                        )]
                        .into(),
                        bypass_throttling: false,
                        ..Default::default()
                    })
                    .await
                    .expect("send");
                assert_eq!(sent, delivered, "{title}, monitor {monitor}");
            }
        }
    }

    /// A warning all-clear does not hold back a critical one with the same
    /// title within its throttle window, so the critical-only route hears
    /// it; a repeat at the same severity is still batched.
    #[tokio::test]
    async fn a_recovery_is_throttled_only_by_recoveries_of_its_severity() {
        let test_db = test_database_or_skip!();
        let service = service_with_managed_sender(
            test_db.db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "severity-throttle-test",
            )),
            Arc::new(MockManagedNotificationSender::new(true, true)),
        );
        let service: &dyn CoreNotificationService = &service;
        let data = |severity: &str, kind, priority, title: &str| NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: title.into(),
            message: "m".into(),
            notification_type: kind,
            priority,
            severity: Some(severity.into()),
            timestamp: Utc::now(),
            metadata: Default::default(),
            bypass_throttling: false,
            ..Default::default()
        };
        use temps_core::notifications::{NotificationPriority as P, NotificationType as T};
        let failing = "Cron monitor nightly is failing";
        let resolved = "Resolved: Cron monitor nightly is failing";
        for (severity, kind, priority, title, delivered, what) in [
            (
                "warning",
                T::Info,
                P::Normal,
                resolved,
                true,
                "the warning all-clear",
            ),
            (
                "critical",
                T::Error,
                P::Critical,
                failing,
                true,
                "the critical failure",
            ),
            (
                "critical",
                T::Info,
                P::Normal,
                resolved,
                true,
                "the critical all-clear",
            ),
            (
                "critical",
                T::Info,
                P::Normal,
                resolved,
                false,
                "a repeated critical all-clear",
            ),
            (
                "warning",
                T::Info,
                P::Normal,
                resolved,
                false,
                "a repeated warning all-clear",
            ),
        ] {
            let sent = service
                .send_notification_confirmed(data(severity, kind, priority, title))
                .await
                .expect("send");
            assert_eq!(sent, delivered, "{what}");
        }
    }

    #[tokio::test]
    async fn a_cleared_episode_is_not_closed_twice() {
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![episode_row(
                    r#"{"episode_cleared_at":"2026-10-25T10:00:00Z"}"#,
                )]])
                .into_connection(),
        );
        let service = episode_service(db.clone());
        service.close_episode("reachability:4").await.unwrap();
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service released the mock database")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "no update for an episode already closed");
    }

    #[tokio::test]
    async fn repeated_notification_keeps_occurrences_in_text_alternative() {
        for alternative in [Some("Readable body"), None, Some("  \n")] {
            let mut previous = episode_row("{}");
            previous.occurrence_count = 3;
            previous.next_allowed_at = Utc::now() - Duration::seconds(1);
            let db = Arc::new(
                MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([vec![previous]])
                    .append_query_results([vec![episode_row("{}")]])
                    .append_query_results([Vec::<notification_routes::Model>::new()])
                    .append_query_results([vec![episode_row("{}")]])
                    .into_connection(),
            );
            let cloud = Arc::new(MockManagedNotificationSender::new(true, true));
            let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
                "repeated-notification-test",
            ));
            let service = service_with_managed_sender(db, encryption, cloud.clone());
            let mut notification = Notification::new("Repeated alert", "Original body");
            if let Some(body) = alternative {
                notification
                    .metadata
                    .insert("text_body".into(), body.into());
            }
            service.send_notification(notification).await.unwrap();
            let requests = cloud.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let expected = if alternative == Some("Readable body") {
                "Readable body"
            } else {
                "Original body"
            };
            assert_eq!(
                requests[0].message,
                format!(
                    "{expected}\n\nThis issue has occurred 4 times since the last notification."
                )
            );
        }
    }

    #[tokio::test]
    async fn a_send_that_bypasses_throttling_does_not_claim_batched_occurrences() {
        // The previous send of the same kind is still on record, as it is for
        // every second security alert of one rule.
        let mut previous = episode_row("{}");
        previous.occurrence_count = 1;
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![previous]])
                .append_query_results([vec![episode_row("{}")]])
                .append_query_results([Vec::<notification_routes::Model>::new()])
                .append_query_results([vec![episode_row("{}")]])
                .into_connection(),
        );
        let cloud = Arc::new(MockManagedNotificationSender::new(true, true));
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "bypass-occurrence-test",
        ));
        let service = service_with_managed_sender(db, encryption, cloud.clone());
        let mut notification = Notification::new("Administrator created", "Second event");
        notification.bypass_throttling = true;
        service.send_notification(notification).await.unwrap();
        let requests = cloud.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].message, "Second event");
    }

    #[tokio::test]
    async fn webhook_payload_selects_text_and_preserves_ordinary_metadata() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let provider = WebhookProvider {
            url: server.uri(),
            method: "POST".into(),
            headers: Default::default(),
            timeout_secs: 10,
        };
        for alternative in [Some("Readable body"), None, Some(" \n")] {
            let mut notification = Notification::new("Digest", "Original body")
                .with_metadata("project_id", "42")
                .with_metadata("environment", "production")
                .with_metadata("_chart_svg", "<svg/>");
            if let Some(body) = alternative {
                notification
                    .metadata
                    .insert("text_body".into(), body.into());
            }
            provider
                .send_with_client(&reqwest::Client::new(), &notification)
                .await
                .unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        for (request, expected) in
            requests
                .iter()
                .zip(["Readable body", "Original body", "Original body"])
        {
            let payload: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(payload["message"], expected);
            assert_eq!(
                payload["metadata"],
                serde_json::json!({
                    "project_id": "42", "environment": "production"
                })
            );
        }
    }

    #[tokio::test]
    async fn cloud_provider_requires_explicit_opt_in_and_never_duplicates_legacy_rows() {
        for (enabled, available, expected_count) in
            [(false, false, 0), (true, false, 1), (true, true, 1)]
        {
            let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
                "managed-notification-provider-test",
            ));
            let db = Arc::new(
                MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([Vec::<notification_routes::Model>::new()])
                    .into_connection(),
            );
            let cloud = Arc::new(MockManagedNotificationSender::new(enabled, available));
            let service = service_with_managed_sender(db.clone(), encryption, cloud);

            let providers = service
                .get_enabled_providers(&create_test_notification(), &[])
                .await
                .unwrap();
            assert_eq!(providers.len(), expected_count);

            drop(providers);
            drop(service);
            let log = Arc::try_unwrap(db)
                .expect("notification service released the mock database")
                .into_transaction_log();
            // One snapshot transaction that only reads the routes.
            assert_eq!(log.len(), 1, "provider discovery must be read-only");
            let statements: Vec<&str> = log[0]
                .statements()
                .iter()
                .map(|statement| statement.sql.as_str())
                .filter(|sql| !matches!(*sql, "BEGIN" | "COMMIT"))
                .collect();
            assert_eq!(statements.len(), 1, "{statements:?}");
            let sql = statements[0];
            assert!(sql.starts_with("SELECT"));
            assert!(sql.contains("notification_routes"));
            assert!(!sql.contains("INSERT"));
            assert!(!sql.contains("UPDATE"));
        }
    }

    #[tokio::test]
    async fn opted_in_but_unavailable_cloud_provider_is_attempted_and_fails_visibly() {
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "unavailable-cloud-provider-test",
        ));
        let db = Arc::new(
            MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([Vec::<notification_routes::Model>::new()])
                .into_connection(),
        );
        let cloud = Arc::new(MockManagedNotificationSender::new(true, false));
        let service = service_with_managed_sender(db, encryption, cloud);

        let providers = service
            .get_enabled_providers(&create_test_notification(), &[])
            .await
            .unwrap();
        assert_eq!(providers.len(), 1, "opted-in Cloud must not disappear");
        let error = providers[0]
            .send(&create_test_notification())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "Could not create a private identifier for the managed notification"
        );
    }

    #[tokio::test]
    async fn cloud_provider_uses_readable_digest_alternative() {
        let cloud = Arc::new(MockManagedNotificationSender::new(true, true));
        let provider = TempsCloudProvider {
            cloud: cloud.clone(),
            only_account: None,
        };
        let mut notification = create_test_notification();
        notification.message = "<!DOCTYPE html><html><body>Weekly Digest</body></html>".into();
        notification.metadata.insert(
            "text_body".into(),
            "Weekly Digest\n\nDeployments: 3\nhttps://example.test/projects".into(),
        );
        provider.send(&notification).await.unwrap();
        let requests = cloud.requests.lock().unwrap();
        assert_eq!(requests[0].message, notification.metadata["text_body"]);
        assert!(!requests[0].metadata.contains_key("text_body"));
    }

    #[tokio::test]
    async fn cloud_provider_text_alternative_is_redacted_and_bounded() {
        let cloud = Arc::new(MockManagedNotificationSender::new(true, true));
        let provider = TempsCloudProvider {
            cloud: cloud.clone(),
            only_account: None,
        };
        let mut notification = create_test_notification();
        notification.metadata.insert(
            "text_body".into(),
            format!(
                "password=private-value {}",
                "x".repeat(CLOUD_MESSAGE_MAX_CHARS)
            ),
        );
        provider.send(&notification).await.unwrap();
        let requests = cloud.requests.lock().unwrap();
        assert!(requests[0].message.contains("[redacted]"));
        assert!(!requests[0].message.contains("private-value"));
        assert!(requests[0].message.chars().count() <= CLOUD_MESSAGE_MAX_CHARS);
    }

    #[tokio::test]
    async fn cloud_provider_empty_text_alternative_preserves_message() {
        let cloud = Arc::new(MockManagedNotificationSender::new(true, true));
        let provider = TempsCloudProvider {
            cloud: cloud.clone(),
            only_account: None,
        };
        let mut notification = create_test_notification();
        notification
            .metadata
            .insert("text_body".into(), "  \n".into());
        provider.send(&notification).await.unwrap();
        let requests = cloud.requests.lock().unwrap();
        assert_eq!(requests[0].message, notification.message);
    }

    #[tokio::test]
    async fn cloud_provider_redacts_bounds_and_allowlists_payload() {
        let cloud = Arc::new(MockManagedNotificationSender::new(true, true));
        let provider = TempsCloudProvider {
            cloud: cloud.clone(),
            only_account: None,
        };
        let mut notification = create_test_notification();
        notification.id = "local-notification-id".to_string();
        notification.title = format!("password=hunter2 {}", "T".repeat(CLOUD_TITLE_MAX_CHARS));
        notification.message = format!(
            "Bearer upstream-token database=https://user:pass@example.test/db {}",
            "M".repeat(CLOUD_MESSAGE_MAX_CHARS)
        );
        notification.metadata = [
            (
                "environment".to_string(),
                "token=metadata-secret".to_string(),
            ),
            ("event_kind".to_string(), "deployment_failed".to_string()),
            ("resource_type".to_string(), "service".repeat(100)),
            ("project_id".to_string(), "private-project".to_string()),
            ("api_key".to_string(), "must-not-leave".to_string()),
        ]
        .into_iter()
        .collect();

        provider.send(&notification).await.unwrap();

        let pseudonym_inputs = cloud
            .pseudonym_inputs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(pseudonym_inputs.as_slice(), ["local-notification-id"]);
        drop(pseudonym_inputs);
        let requests = cloud
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_ne!(request.source_notification_id, notification.id);
        assert_eq!(request.source_notification_id.len(), 64);
        assert!(request.title.chars().count() <= CLOUD_TITLE_MAX_CHARS);
        assert!(request.message.chars().count() <= CLOUD_MESSAGE_MAX_CHARS);
        assert!(request.title.contains("[redacted]"));
        assert!(request.message.contains("[redacted]"));
        let serialized = serde_json::to_string(request).unwrap();
        for secret in [
            "hunter2",
            "upstream-token",
            "user:pass",
            "metadata-secret",
            "private-project",
            "must-not-leave",
            "local-notification-id",
        ] {
            assert!(!serialized.contains(secret), "payload leaked {secret}");
        }
        assert_eq!(request.metadata.len(), CLOUD_METADATA_MAX_ENTRIES);
        assert!(request.metadata.contains_key("environment"));
        assert!(request.metadata.contains_key("event_kind"));
        assert!(request.metadata.contains_key("resource_type"));
        assert!(request
            .metadata
            .values()
            .all(|value| value.chars().count() <= CLOUD_METADATA_VALUE_MAX_CHARS));
    }

    #[tokio::test]
    async fn cloud_send_failure_exposes_no_upstream_or_internal_detail() {
        let cloud = Arc::new(MockManagedNotificationSender::failing());
        let provider = TempsCloudProvider {
            cloud,
            only_account: None,
        };

        let error = provider
            .send(&create_test_notification())
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(
            error,
            "The managed notification provider could not accept the notification"
        );
        assert!(!error.contains("http"));
        assert!(!error.contains("token"));
    }

    pub(super) fn user_with_email(email: &str) -> users::Model {
        let now = Utc::now();
        users::Model {
            id: 7,
            name: "Lead".to_string(),
            email: email.to_string(),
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

    /// Minimal plaintext SMTP server: accepts every recipient except those
    /// starting with `reject`, which get a permanent 550.
    async fn start_fake_smtp_server() -> u16 {
        start_recording_smtp_server().await.0
    }

    /// [`start_fake_smtp_server`], also recording every accepted recipient
    /// of a delivered message, lowercased. A recipient starting with `stall`
    /// is never answered.
    pub(super) async fn start_recording_smtp_server() -> (u16, Arc<Mutex<Vec<String>>>) {
        start_smtp_server_allowing(usize::MAX).await
    }

    /// [`start_recording_smtp_server`], refusing with a 432 every connection
    /// past `allowed` open at once.
    pub(super) async fn start_smtp_server_allowing(
        allowed: usize,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let log = delivered.clone();
        let open = Arc::new(());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                // This function holds one of the references.
                if Arc::strong_count(&open) > allowed {
                    let _ = stream
                        .write_all(b"432 4.3.2 Concurrent connections limit exceeded\r\n")
                        .await;
                    continue;
                }
                let log = log.clone();
                let connection = open.clone();
                tokio::spawn(async move {
                    let _connection = connection;
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let _ = write.write_all(b"220 fake ESMTP\r\n").await;
                    let mut in_data = false;
                    let mut recipients = Vec::new();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let reply: &[u8] = if in_data {
                            if line == "." {
                                in_data = false;
                                log.lock().unwrap().append(&mut recipients);
                                b"250 queued\r\n"
                            } else {
                                continue;
                            }
                        } else {
                            let upper = line.to_ascii_uppercase();
                            if upper.starts_with("RCPT TO:<STALL") {
                                std::future::pending::<&[u8]>().await
                            } else if upper.starts_with("RCPT TO:<REJECT") {
                                b"550 no such user\r\n"
                            } else if upper.starts_with("RCPT TO:") {
                                recipients.push(
                                    line[8..]
                                        .trim()
                                        .trim_matches(|c| c == '<' || c == '>')
                                        .to_ascii_lowercase(),
                                );
                                b"250 ok\r\n"
                            } else if upper.starts_with("DATA") {
                                in_data = true;
                                b"354 go ahead\r\n"
                            } else if upper.starts_with("QUIT") {
                                let _ = write.write_all(b"221 bye\r\n").await;
                                break;
                            } else {
                                b"250 ok\r\n"
                            }
                        };
                        if write.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (port, delivered)
    }

    pub(super) async fn smtp_test_provider(port: u16, recipients: &[&str]) -> EmailProvider {
        let mut provider = EmailProvider {
            smtp_host: "127.0.0.1".to_string(),
            smtp_port: port,
            username: None,
            password: None,
            from_address: "temps@example.com".to_string(),
            from_name: None,
            to_addresses: recipients.iter().map(|r| r.to_string()).collect(),
            tls_mode: TlsMode::None,
            starttls_required: false,
            accept_invalid_certs: false,
            mailer: None,
            db: Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
        };
        let db = provider.db.clone();
        provider.initialize(db).await.unwrap();
        provider
    }

    fn smtp_provider_config(port: u16) -> serde_json::Value {
        serde_json::json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": port,
            "username": null,
            "password": null,
            "from_address": "temps@example.com",
            "from_name": null,
            "to_addresses": ["alerts@example.com"],
            "tls_mode": "None",
            "starttls_required": false,
            "accept_invalid_certs": false
        })
    }

    fn reset_message() -> EmailMessage {
        EmailMessage {
            to: vec!["admin@example.com".to_string()],
            subject: "Password Reset Request".to_string(),
            body: "Your password reset token is: reset-token".to_string(),
            html_body: None,
            from: None,
            reply_to: None,
        }
    }

    /// The reported case: a member added an email provider pointing at a
    /// server they run, next to the administrator's. A password reset for the
    /// administrator must reach only the provider marked for account emails,
    /// even though the member's is enabled and older.
    #[tokio::test]
    async fn account_email_goes_only_to_the_provider_marked_for_it() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "account-email-provider-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let (member_port, member_received) = start_recording_smtp_server().await;
        let (admin_port, admin_received) = start_recording_smtp_server().await;
        service
            .add_provider(
                "Member SMTP".to_string(),
                "email".to_string(),
                smtp_provider_config(member_port),
                true,
            )
            .await
            .expect("member provider should be created");
        let (admin, _) = service
            .add_provider_for_account_email(
                "Admin SMTP".to_string(),
                "email".to_string(),
                smtp_provider_config(admin_port),
                true,
                true,
                &crate::routing::CatchAllScope::Global,
            )
            .await
            .expect("admin provider should be created");
        assert!(admin.use_for_account_email);

        CoreNotificationService::send_account_email(&service, reset_message())
            .await
            .expect("the marked provider delivers the reset");

        assert_eq!(admin_received.lock().unwrap().len(), 1);
        assert_eq!(
            member_received.lock().unwrap().len(),
            0,
            "an unmarked provider must never receive account email"
        );
    }

    /// With no enabled provider marked, account email is refused with a
    /// typed error before anything is sent, while error-assignment mail
    /// (the transactional path) still uses any enabled email provider.
    #[tokio::test]
    async fn account_email_without_a_marked_provider_is_refused_and_sends_nothing() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "account-email-provider-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let (unmarked_port, unmarked_received) = start_recording_smtp_server().await;
        let (disabled_port, disabled_received) = start_recording_smtp_server().await;
        service
            .add_provider(
                "Unmarked SMTP".to_string(),
                "email".to_string(),
                smtp_provider_config(unmarked_port),
                true,
            )
            .await
            .expect("unmarked provider should be created");
        // Marked, but disabled: a disabled provider sends nothing.
        service
            .add_provider_for_account_email(
                "Disabled SMTP".to_string(),
                "email".to_string(),
                smtp_provider_config(disabled_port),
                false,
                true,
                &crate::routing::CatchAllScope::Global,
            )
            .await
            .expect("disabled provider should be created");

        assert!(
            !CoreNotificationService::is_account_email_configured(&service)
                .await
                .unwrap()
        );
        assert!(
            CoreNotificationService::is_email_provider_configured(&service)
                .await
                .unwrap()
        );
        let error = CoreNotificationService::send_account_email(&service, reset_message())
            .await
            .expect_err("no provider is marked for account emails");
        assert!(
            matches!(error, CoreNotificationError::AccountEmailNotConfigured),
            "{error}"
        );
        assert_eq!(unmarked_received.lock().unwrap().len(), 0);
        assert_eq!(disabled_received.lock().unwrap().len(), 0);

        CoreNotificationService::send_transactional_email(&service, reset_message())
            .await
            .expect("transactional mail still uses an enabled email provider");
        assert_eq!(unmarked_received.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn only_email_providers_can_be_marked_for_account_email() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "account-email-provider-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let slack_config = serde_json::json!({
            "webhook_url": "https://hooks.slack.com/services/T000/B000/XXXX",
            "channel": null
        });

        let error = service
            .add_provider_for_account_email(
                "Slack".to_string(),
                "slack".to_string(),
                slack_config.clone(),
                true,
                true,
                &crate::routing::CatchAllScope::Global,
            )
            .await
            .expect_err("a Slack provider cannot carry account email");
        assert!(
            matches!(
                error,
                NotificationProviderCreateError::InvalidConfig {
                    source: NotificationProviderConfigError::AccountEmailNeedsEmailProvider { .. },
                    ..
                }
            ),
            "{error}"
        );

        let slack = service
            .add_provider("Slack".to_string(), "slack".to_string(), slack_config, true)
            .await
            .expect("slack provider should be created");
        let error = service
            .update_provider(
                slack.id,
                UpdateProviderRequest {
                    use_for_account_email: Some(true),
                    ..Default::default()
                }
                .check_destination()
                .await,
            )
            .await
            .expect_err("a Slack provider cannot be marked");
        assert!(
            matches!(
                error,
                NotificationError::InvalidProviderConfig(
                    NotificationProviderConfigError::AccountEmailNeedsEmailProvider {
                        provider_id: Some(id),
                        ..
                    }
                ) if id == slack.id
            ),
            "{error}"
        );
        assert!(
            !service
                .get_provider(slack.id)
                .await
                .unwrap()
                .unwrap()
                .use_for_account_email
        );

        let email = service
            .add_provider(
                "SMTP".to_string(),
                "email".to_string(),
                smtp_provider_config(25),
                true,
            )
            .await
            .expect("email provider should be created");
        assert!(!email.use_for_account_email, "new providers start unmarked");
        let marked = service
            .update_provider(
                email.id,
                UpdateProviderRequest {
                    use_for_account_email: Some(true),
                    ..Default::default()
                }
                .check_destination()
                .await,
            )
            .await
            .expect("an email provider can be marked")
            .expect("provider exists");
        assert!(marked.use_for_account_email);
    }

    /// A port nothing listens on, so connections are refused.
    pub(super) async fn refused_smtp_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    #[tokio::test]
    async fn test_email_send_succeeds_when_smtp_accepts_every_recipient() {
        let port = start_fake_smtp_server().await;
        let provider = smtp_test_provider(port, &["ops@example.com"]).await;
        let notification = Notification::new("Alert", "Something broke");

        provider.send(&notification).await.unwrap();
        let message = provider.send_test(&notification).await.unwrap();
        assert!(!message.contains("ops@example.com"));
        assert!(
            message.contains(&format!("127.0.0.1:{port}"))
                && message.contains("1 recipient(s)")
                && message.contains("inbox"),
            "test message should state SMTP acceptance, not inbox delivery: {message}"
        );
    }

    #[tokio::test]
    async fn test_email_send_errors_when_smtp_connection_is_refused() {
        let port = refused_smtp_port().await;
        let provider = smtp_test_provider(port, &["ops@example.com"]).await;
        let notification = Notification::new("Alert", "Something broke");

        let error = provider.send(&notification).await.unwrap_err();
        assert!(matches!(
            &error,
            NotificationError::EmailDelivery(EmailDeliveryError::AllRecipientsFailed {
                attempted: 1,
                ..
            })
        ));
        let message = error.to_string();
        assert!(
            message.contains(&format!("127.0.0.1:{port}"))
                && message.contains("TLS mode: none")
                && !message.contains("ops@example.com"),
            "error should identify the endpoint and TLS mode only: {message}"
        );
        let test_error = provider.send_test(&notification).await.unwrap_err();
        assert!(!test_error.to_string().contains("ops@example.com"));
    }

    #[tokio::test]
    async fn test_email_partial_delivery_fails_test_but_not_alert() {
        let port = start_fake_smtp_server().await;
        let provider = smtp_test_provider(port, &["ops@example.com", "reject@example.com"]).await;
        let notification = Notification::new("Alert", "Something broke");

        // A real alert that reached some recipients is delivered (no resend).
        provider.send(&notification).await.unwrap();

        // Report partial delivery without identifying individual recipients.
        let error = provider.send_test(&notification).await.unwrap_err();
        assert!(matches!(
            &error,
            NotificationError::EmailDelivery(EmailDeliveryError::PartialDelivery {
                accepted: 1,
                attempted: 2,
                ..
            })
        ));
        assert!(!error.to_string().contains("reject@example.com"));
        assert!(!error.to_string().contains("ops@example.com"));
    }

    #[tokio::test]
    async fn test_email_send_errors_without_recipients() {
        let port = start_fake_smtp_server().await;
        let provider = smtp_test_provider(port, &[]).await;
        let error = provider
            .send(&Notification::new("Alert", "Something broke"))
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            NotificationError::EmailDelivery(EmailDeliveryError::NoRecipients { .. })
        ));
    }

    #[test]
    fn test_tls_mode_defaults() {
        assert!(matches!(default_tls_mode(), TlsMode::Starttls));
        assert!(default_starttls_required());
        assert!(!default_accept_invalid_certs());
    }

    #[test]
    fn test_batch_key_generation() {
        let notification = create_test_notification();
        let key = NotificationService::get_batch_key(&notification);
        assert_eq!(key, "Info:Normal:warning:Test Notification");
    }

    #[test]
    fn batch_keys_keep_projects_and_sources_apart() {
        let base = create_test_notification();
        let project_a = create_test_notification()
            .with_project(1, Some(10))
            .with_source(crate::types::NotificationSource::Uptime);
        let project_b = create_test_notification()
            .with_project(2, Some(10))
            .with_source(crate::types::NotificationSource::Uptime);
        let other_source = create_test_notification()
            .with_project(1, Some(10))
            .with_source(crate::types::NotificationSource::ErrorTracking);
        let keys: std::collections::HashSet<String> =
            [&base, &project_a, &project_b, &other_source]
                .into_iter()
                .map(NotificationService::get_batch_key)
                .collect();
        assert_eq!(
            keys.len(),
            4,
            "a notification routed elsewhere must not be throttled as a repeat: {keys:?}"
        );
    }

    #[test]
    fn a_title_cannot_spell_another_notifications_scope() {
        let scoped = create_test_notification()
            .with_project(1, None)
            .with_source(crate::types::NotificationSource::Uptime);
        let mut forged = create_test_notification();
        forged.title = format!("{}:project=1:source=uptime", forged.title);
        let mut forged_prefix = create_test_notification();
        forged_prefix.title =
            "scope[project=1,environment=-,source=uptime]:Test Notification".into();
        let keys: std::collections::HashSet<String> = [&scoped, &forged, &forged_prefix]
            .into_iter()
            .map(NotificationService::get_batch_key)
            .collect();
        assert_eq!(keys.len(), 3, "{keys:?}");
        assert_eq!(
            NotificationService::get_batch_key(&scoped),
            "scope[project=1,environment=-,source=uptime]:Info:Normal:warning:Test Notification"
        );
    }

    /// Helper: assert `actual` falls within `expected ± tolerance_secs`.
    /// Accounts for the few microseconds between the test's `Utc::now()`
    /// snapshot and the inner call inside `get_next_allowed_time`.
    fn assert_near(actual: DateTime<Utc>, expected: DateTime<Utc>, tolerance_secs: i64) {
        let diff = (actual - expected).num_seconds().abs();
        assert!(
            diff <= tolerance_secs,
            "actual {} differs from expected {} by {}s (tolerance {}s)",
            actual,
            expected,
            diff,
            tolerance_secs
        );
    }

    #[test]
    fn test_next_allowed_time_base_delay_first_send() {
        // First send (previous_attempts = 0) should equal the base delay.
        let now = Utc::now();

        let low = NotificationService::get_next_allowed_time(&NotificationPriority::Low, 0);
        let normal = NotificationService::get_next_allowed_time(&NotificationPriority::Normal, 0);
        let high = NotificationService::get_next_allowed_time(&NotificationPriority::High, 0);
        let critical =
            NotificationService::get_next_allowed_time(&NotificationPriority::Critical, 0);

        assert_near(low, now + Duration::days(7), 5);
        assert_near(normal, now + Duration::days(1), 5);
        assert_near(high, now + Duration::hours(1), 5);
        assert_near(critical, now + Duration::minutes(15), 5);
    }

    #[test]
    fn test_next_allowed_time_doubles_per_attempt() {
        // Critical: base 15m. After 1 prior attempt -> 30m. After 2 -> 1h. After 3 -> 2h.
        let now = Utc::now();

        let one = NotificationService::get_next_allowed_time(&NotificationPriority::Critical, 1);
        let two = NotificationService::get_next_allowed_time(&NotificationPriority::Critical, 2);
        let three = NotificationService::get_next_allowed_time(&NotificationPriority::Critical, 3);

        assert_near(one, now + Duration::minutes(30), 5);
        assert_near(two, now + Duration::hours(1), 5);
        assert_near(three, now + Duration::hours(2), 5);
    }

    #[test]
    fn test_next_allowed_time_clamped_at_max() {
        // Critical: cap is 24h. Even an absurd attempt count must not exceed it.
        let now = Utc::now();

        let huge =
            NotificationService::get_next_allowed_time(&NotificationPriority::Critical, 1000);

        assert_near(huge, now + Duration::hours(24), 5);
    }

    #[test]
    fn test_email_provider_configuration() {
        // Test that email provider can be configured correctly
        let config = EmailProviderConfig {
            smtp_host: "localhost".to_string(),
            smtp_port: 1025,
            username: "test_user".to_string(),
            password: "test_pass".to_string(),
            from_address: "test@example.com".to_string(),
            from_name: "Test Sender".to_string(),
            to_addresses: vec!["recipient@example.com".to_string()],
        };

        // Verify configuration fields
        assert_eq!(config.smtp_host, "localhost");
        assert_eq!(config.smtp_port, 1025);
        assert_eq!(config.from_address, "test@example.com");
    }

    #[test]
    fn test_slack_provider_configuration() {
        let config = SlackProviderConfig {
            webhook_url: "https://hooks.slack.com/services/TEST".to_string(),
            channel: "#notifications".to_string(),
        };

        assert_eq!(config.webhook_url, "https://hooks.slack.com/services/TEST");
        assert_eq!(config.channel, "#notifications");
    }

    #[test]
    fn test_slack_webhook_validation() {
        // Test that we can validate webhook URLs
        let valid_url = "https://hooks.slack.com/services/TEST";
        let invalid_url = "http://invalid-url.com";

        assert!(valid_url.starts_with("https://hooks.slack.com/"));
        assert!(!invalid_url.starts_with("https://hooks.slack.com/"));
    }

    #[test]
    fn test_email_config_serialization() {
        let config = EmailProviderConfig {
            smtp_host: "smtp.test.com".to_string(),
            smtp_port: 587,
            username: "user".to_string(),
            password: "pass".to_string(),
            from_address: "sender@test.com".to_string(),
            from_name: "Sender".to_string(),
            to_addresses: vec!["recipient@test.com".to_string()],
        };

        let json = serde_json::to_string(&config);
        assert!(json.is_ok());

        let json_str = json.unwrap();
        assert!(json_str.contains("smtp.test.com"));
        assert!(json_str.contains("587"));
        assert!(json_str.contains("sender@test.com"));
    }

    #[test]
    fn test_slack_config_serialization() {
        let config = SlackProviderConfig {
            webhook_url: "https://hooks.slack.com/services/TEST".to_string(),
            channel: "#general".to_string(),
        };

        let json = serde_json::to_string(&config);
        assert!(json.is_ok());

        let json_str = json.unwrap();
        assert!(json_str.contains("https://hooks.slack.com/services/TEST"));
        assert!(json_str.contains("#general"));
    }

    #[test]
    fn test_webhook_provider_configuration() {
        let mut headers = std::collections::HashMap::new();
        headers.insert("Authorization".to_string(), "Bearer test-token".to_string());
        headers.insert("X-Custom-Header".to_string(), "custom-value".to_string());

        let config = WebhookProviderConfig {
            url: "https://example.com/webhook".to_string(),
            method: "POST".to_string(),
            headers,
            timeout_secs: 30,
        };

        assert_eq!(config.url, "https://example.com/webhook");
        assert_eq!(config.method, "POST");
        assert_eq!(config.timeout_secs, 30);
        assert_eq!(config.headers.len(), 2);
        assert_eq!(
            config.headers.get("Authorization"),
            Some(&"Bearer test-token".to_string())
        );
    }

    #[test]
    fn test_webhook_config_serialization() {
        let mut headers = std::collections::HashMap::new();
        headers.insert("Authorization".to_string(), "Bearer test".to_string());

        let config = WebhookProviderConfig {
            url: "https://api.example.com/notifications".to_string(),
            method: "POST".to_string(),
            headers,
            timeout_secs: 60,
        };

        let json = serde_json::to_string(&config);
        assert!(json.is_ok());

        let json_str = json.unwrap();
        assert!(json_str.contains("https://api.example.com/notifications"));
        assert!(json_str.contains("POST"));
        assert!(json_str.contains("Authorization"));
        assert!(json_str.contains("Bearer test"));
    }

    #[test]
    fn test_webhook_config_deserialization_with_defaults() {
        // Test that defaults are applied when fields are missing
        let json = r#"{
            "url": "https://example.com/webhook"
        }"#;

        let config: WebhookProviderConfig =
            serde_json::from_str(json).expect("Failed to deserialize");

        assert_eq!(config.url, "https://example.com/webhook");
        assert_eq!(config.method, "POST"); // default
        assert_eq!(config.timeout_secs, 30); // default
        assert!(config.headers.is_empty()); // default empty
    }

    #[test]
    fn test_webhook_url_validation() {
        // Test valid URLs
        let valid_https = "https://example.com/webhook";
        let valid_http = "http://localhost:8080/webhook";

        assert!(valid_https.starts_with("http://") || valid_https.starts_with("https://"));
        assert!(valid_http.starts_with("http://") || valid_http.starts_with("https://"));

        // Test invalid URLs
        let invalid_url = "ftp://example.com/webhook";
        assert!(!invalid_url.starts_with("http://") && !invalid_url.starts_with("https://"));
    }

    #[test]
    fn test_webhook_method_validation() {
        let valid_methods = ["POST", "PUT", "PATCH", "post", "put", "patch"];
        let invalid_methods = ["GET", "DELETE", "HEAD", "OPTIONS"];

        for method in valid_methods {
            let upper = method.to_uppercase();
            assert!(["POST", "PUT", "PATCH"].contains(&upper.as_str()));
        }

        for method in invalid_methods {
            let upper = method.to_uppercase();
            assert!(!["POST", "PUT", "PATCH"].contains(&upper.as_str()));
        }
    }

    fn cloudflare_provider(to: Vec<&str>) -> CloudflareProvider {
        CloudflareProvider {
            account_id: "acct123".to_string(),
            api_token: "cf-token".to_string(),
            from_address: "welcome@infracf.example.com".to_string(),
            from_name: Some("Temps".to_string()),
            to_addresses: to.into_iter().map(String::from).collect(),
            api_base: None,
        }
    }

    #[test]
    fn test_cloudflare_send_endpoint() {
        let provider = cloudflare_provider(vec!["a@example.com"]);
        assert_eq!(
            provider.send_endpoint(),
            "https://api.cloudflare.com/client/v4/accounts/acct123/email/sending/send"
        );
    }

    #[test]
    fn test_cloudflare_sender_value() {
        // With a display name → structured { email, name } object (Cloudflare's
        // documented format; the RFC `Name <addr>` string is NOT used).
        let with_name = cloudflare_provider(vec!["a@example.com"]);
        assert_eq!(
            with_name.sender_value(),
            serde_json::json!({
                "email": "welcome@infracf.example.com",
                "name": "Temps",
            })
        );

        // Without a name → bare address string.
        let mut without_name = cloudflare_provider(vec!["a@example.com"]);
        without_name.from_name = None;
        assert_eq!(
            without_name.sender_value(),
            serde_json::json!("welcome@infracf.example.com")
        );

        // Whitespace-only name is treated as absent.
        let mut blank_name = cloudflare_provider(vec!["a@example.com"]);
        blank_name.from_name = Some("   ".to_string());
        assert_eq!(
            blank_name.sender_value(),
            serde_json::json!("welcome@infracf.example.com")
        );
    }

    #[test]
    fn test_cloudflare_text_body_includes_metadata() {
        let notification = Notification::new("Deploy failed", "The build crashed")
            .with_metadata("project", "temps")
            .with_metadata("environment", "production");
        let text = CloudflareProvider::render_text_body(&notification);
        assert!(text.starts_with("Deploy failed\n\nThe build crashed"));
        assert!(text.contains("project: temps"));
        assert!(text.contains("environment: production"));
    }

    #[tokio::test]
    async fn test_cloudflare_initialize_validates_required_fields() {
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());

        let mut ok = cloudflare_provider(vec!["a@example.com"]);
        assert!(ok.initialize(db.clone()).await.is_ok());

        let mut no_account = cloudflare_provider(vec!["a@example.com"]);
        no_account.account_id = String::new();
        assert!(no_account.initialize(db.clone()).await.is_err());

        let mut no_token = cloudflare_provider(vec!["a@example.com"]);
        no_token.api_token = String::new();
        assert!(no_token.initialize(db.clone()).await.is_err());

        let mut no_from = cloudflare_provider(vec!["a@example.com"]);
        no_from.from_address = String::new();
        assert!(no_from.initialize(db.clone()).await.is_err());

        let mut no_recipients = cloudflare_provider(vec![]);
        assert!(no_recipients.initialize(db).await.is_err());
    }

    #[test]
    fn test_cloudflare_config_serialization_roundtrip() {
        let provider = cloudflare_provider(vec!["a@example.com", "b@example.com"]);
        let json = serde_json::to_string(&provider).unwrap();
        // The api_base test override must never leak into stored config.
        assert!(!json.contains("api_base"));
        let parsed: CloudflareProvider = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.account_id, "acct123");
        assert_eq!(parsed.to_addresses.len(), 2);
        assert_eq!(parsed.from_name.as_deref(), Some("Temps"));
        assert_eq!(parsed.api_base, None);
    }

    // ---- Integration tests against a local mock HTTP server (wiremock) ----
    // These exercise the real `send` / `health_check` HTTP paths: request
    // method, path, bearer auth, JSON payload shape and response handling.

    #[tokio::test]
    async fn test_cloudflare_send_posts_to_each_recipient_with_auth_and_payload() {
        use wiremock::matchers::{body_partial_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/accounts/acct123/email/sending/send"))
            .and(header("authorization", "Bearer cf-token"))
            .and(body_partial_json(serde_json::json!({
                "from": { "email": "welcome@infracf.example.com", "name": "Temps" },
                "subject": "Deploy failed",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
            })))
            .expect(2) // one POST per recipient
            .mount(&server)
            .await;

        let mut provider = cloudflare_provider(vec!["a@example.com", "b@example.com"]);
        provider.api_base = Some(server.uri());

        let notification = Notification::new("Deploy failed", "The build crashed");
        let result = provider.send(&notification).await;

        assert!(result.is_ok(), "send should succeed: {:?}", result.err());
        // `expect(2)` is verified on drop of the server.
    }

    #[tokio::test]
    async fn test_cloudflare_send_errors_when_all_recipients_fail() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/accounts/acct123/email/sending/send"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "success": false,
                "errors": [{ "message": "Authentication error" }],
            })))
            .mount(&server)
            .await;

        let mut provider = cloudflare_provider(vec!["a@example.com"]);
        provider.api_base = Some(server.uri());

        let notification = Notification::new("Alert", "Something broke");
        let err = provider.send(&notification).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("403") && msg.contains("a@example.com"),
            "error should carry status and recipient: {msg}"
        );
    }

    #[tokio::test]
    async fn test_cloudflare_health_check_true_on_success() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/user/tokens/verify"))
            .and(header("authorization", "Bearer cf-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "result": { "id": "tok123", "status": "active" },
            })))
            .mount(&server)
            .await;

        let mut provider = cloudflare_provider(vec!["a@example.com"]);
        provider.api_base = Some(server.uri());

        assert!(provider.health_check().await.unwrap());
    }

    #[tokio::test]
    async fn test_cloudflare_health_check_false_on_bad_credentials() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/user/tokens/verify"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let mut provider = cloudflare_provider(vec!["a@example.com"]);
        provider.api_base = Some(server.uri());

        assert!(!provider.health_check().await.unwrap());
    }

    #[test]
    fn test_notification_priority_ordering() {
        // For a first send (no prior attempts), Critical should have the shortest
        // wait time and Low the longest.
        let low_time = NotificationService::get_next_allowed_time(&NotificationPriority::Low, 0);
        let normal_time =
            NotificationService::get_next_allowed_time(&NotificationPriority::Normal, 0);
        let high_time = NotificationService::get_next_allowed_time(&NotificationPriority::High, 0);
        let critical_time =
            NotificationService::get_next_allowed_time(&NotificationPriority::Critical, 0);

        assert!(critical_time < high_time);
        assert!(high_time < normal_time);
        assert!(normal_time < low_time);
    }

    #[test]
    fn test_notification_type_colors() {
        // This tests the color mapping logic used in email and slack providers
        let colors = vec![
            (NotificationType::Info, "#0088cc"),
            (NotificationType::Warning, "#ffa500"),
            (NotificationType::Error, "#ff0000"),
            (NotificationType::Alert, "#ff0000"),
        ];

        for (notification_type, expected_color) in colors {
            let color = match notification_type {
                NotificationType::Info => "#0088cc",
                NotificationType::Warning => "#ffa500",
                NotificationType::Error => "#ff0000",
                NotificationType::Alert => "#ff0000",
            };
            assert_eq!(color, expected_color);
        }
    }

    // Notification Preferences Service Tests
    #[test]
    fn test_notification_preferences_defaults() {
        let prefs = NotificationPreferences::default();

        // Channel defaults
        assert!(prefs.email_enabled);
        assert!(prefs.slack_enabled);
        assert!(prefs.batch_similar_notifications);
        assert_eq!(prefs.minimum_severity, "warning");

        // Project health defaults
        assert!(prefs.deployment_failures_enabled);
        assert!(prefs.build_errors_enabled);
        assert!(prefs.runtime_errors_enabled);
        assert_eq!(prefs.error_threshold, 200);
        assert_eq!(prefs.error_time_window, 5);

        // Domain monitoring defaults
        assert!(prefs.ssl_expiration_enabled);
        assert_eq!(prefs.ssl_days_before_expiration, 30);
        assert!(prefs.domain_expiration_enabled);
        assert!(prefs.dns_changes_enabled);

        // Backup monitoring defaults
        assert!(prefs.backup_failures_enabled);
        assert!(prefs.backup_successes_enabled);
        assert!(prefs.s3_connection_issues_enabled);
        assert!(prefs.retention_policy_violations_enabled);

        // Route monitoring defaults
        assert!(prefs.route_downtime_enabled);
        assert!(prefs.load_balancer_issues_enabled);
    }

    #[test]
    fn test_notification_preferences_serialization() {
        let prefs = NotificationPreferences::default();

        // Test serialization
        let json = serde_json::to_string(&prefs);
        assert!(json.is_ok());

        let json_str = json.unwrap();
        assert!(json_str.contains("email_enabled"));
        assert!(json_str.contains("slack_enabled"));

        // Test deserialization
        let deserialized: Result<NotificationPreferences, _> = serde_json::from_str(&json_str);
        assert!(deserialized.is_ok());

        let deserialized_prefs = deserialized.unwrap();
        assert_eq!(prefs.email_enabled, deserialized_prefs.email_enabled);
        assert_eq!(prefs.error_threshold, deserialized_prefs.error_threshold);
    }

    #[tokio::test]
    async fn test_notification_preferences_service_get_defaults() {
        // Start database with migrations
        let test_db = test_database_or_skip!();

        // Create service
        let service = NotificationPreferencesService::new(test_db.connection_arc());

        // Get preferences (should return defaults since none exist)
        let prefs = service
            .get_preferences()
            .await
            .expect("Failed to get preferences");

        // Verify defaults
        assert!(prefs.email_enabled);
        assert!(prefs.slack_enabled);
        assert_eq!(prefs.minimum_severity, "warning");

        // Cleanup
        test_db
            .cleanup_all_tables()
            .await
            .expect("Failed to cleanup");
    }

    #[tokio::test]
    async fn test_notification_preferences_service_update() {
        // Start database with migrations
        let test_db = test_database_or_skip!();

        // Create service
        let service = NotificationPreferencesService::new(test_db.connection_arc());

        // Create custom preferences
        let custom_prefs = NotificationPreferences {
            email_enabled: false,
            slack_enabled: true,
            minimum_severity: "critical".to_string(),
            error_threshold: 500,
            ..Default::default()
        };

        // Update preferences
        let updated = service
            .update_preferences(custom_prefs.clone())
            .await
            .expect("Failed to update preferences");

        // Verify update
        assert!(!updated.email_enabled);
        assert!(updated.slack_enabled);
        assert_eq!(updated.minimum_severity, "critical");
        assert_eq!(updated.error_threshold, 500);

        // Get preferences again to verify persistence
        let retrieved = service
            .get_preferences()
            .await
            .expect("Failed to get preferences");
        assert!(!retrieved.email_enabled);
        assert!(retrieved.slack_enabled);
        assert_eq!(retrieved.minimum_severity, "critical");
        assert_eq!(retrieved.error_threshold, 500);

        // Cleanup
        test_db
            .cleanup_all_tables()
            .await
            .expect("Failed to cleanup");
    }

    #[tokio::test]
    async fn test_notification_preferences_service_update_existing() {
        // Start database with migrations
        let test_db = test_database_or_skip!();

        // Create service
        let service = NotificationPreferencesService::new(test_db.connection_arc());

        // Create initial preferences
        let initial_prefs = NotificationPreferences {
            email_enabled: false,
            ..Default::default()
        };
        service
            .update_preferences(initial_prefs)
            .await
            .expect("Failed to create initial preferences");

        // Update with different values
        let updated_prefs = NotificationPreferences {
            email_enabled: true,
            slack_enabled: true,
            ..Default::default()
        };

        let result = service
            .update_preferences(updated_prefs)
            .await
            .expect("Failed to update preferences");

        // Verify the update
        assert!(result.email_enabled);
        assert!(result.slack_enabled);

        // Cleanup
        test_db
            .cleanup_all_tables()
            .await
            .expect("Failed to cleanup");
    }

    #[tokio::test]
    async fn test_notification_preferences_service_delete() {
        // Start database with migrations
        let test_db = test_database_or_skip!();

        // Create service
        let service = NotificationPreferencesService::new(test_db.connection_arc());

        // Create preferences
        let prefs = NotificationPreferences::default();
        service
            .update_preferences(prefs)
            .await
            .expect("Failed to create preferences");

        // Verify they exist (should not be defaults, should be from database)
        let existing = service
            .get_preferences()
            .await
            .expect("Failed to get preferences");
        assert!(existing.email_enabled); // Verify it's actually stored

        // Delete preferences
        service
            .delete_preferences()
            .await
            .expect("Failed to delete preferences");

        // Get preferences again (should return defaults since deleted)
        let after_delete = service
            .get_preferences()
            .await
            .expect("Failed to get preferences");
        assert!(after_delete.email_enabled); // Should still be true from defaults
        assert!(after_delete.slack_enabled); // Back to the default

        // Cleanup
        test_db
            .cleanup_all_tables()
            .await
            .expect("Failed to cleanup");
    }

    #[test]
    fn test_notification_preferences_backup_successes_default() {
        // Test the default function
        assert!(default_backup_successes_enabled());

        // Test JSON deserialization with missing field
        let json_without_field = r#"{
            "email_enabled": true,
            "slack_enabled": false,
            "batch_similar_notifications": true,
            "minimum_severity": "warning",
            "deployment_failures_enabled": true,
            "build_errors_enabled": true,
            "runtime_errors_enabled": true,
            "error_threshold": 200,
            "error_time_window": 5,
            "ssl_expiration_enabled": true,
            "ssl_days_before_expiration": 30,
            "domain_expiration_enabled": true,
            "dns_changes_enabled": true,
            "backup_failures_enabled": true,
            "s3_connection_issues_enabled": true,
            "retention_policy_violations_enabled": true,
            "route_downtime_enabled": true,
            "load_balancer_issues_enabled": true
        }"#;

        let prefs: NotificationPreferences =
            serde_json::from_str(json_without_field).expect("Failed to deserialize");

        // Should use default value of true
        assert!(prefs.backup_successes_enabled);
    }

    #[tokio::test]
    async fn test_notification_preferences_service_multiple_updates() {
        // Start database with migrations
        let test_db = test_database_or_skip!();

        // Create service
        let service = NotificationPreferencesService::new(test_db.connection_arc());

        // First update
        let prefs1 = NotificationPreferences {
            error_threshold: 100,
            ..Default::default()
        };
        service
            .update_preferences(prefs1)
            .await
            .expect("Failed to update preferences");

        // Second update
        let prefs2 = NotificationPreferences {
            error_threshold: 200,
            ..Default::default()
        };
        service
            .update_preferences(prefs2)
            .await
            .expect("Failed to update preferences");

        // Third update
        let prefs3 = NotificationPreferences {
            error_threshold: 300,
            ..Default::default()
        };
        service
            .update_preferences(prefs3)
            .await
            .expect("Failed to update preferences");

        // Verify final state
        let final_prefs = service
            .get_preferences()
            .await
            .expect("Failed to get preferences");
        assert_eq!(final_prefs.error_threshold, 300);

        // Cleanup
        test_db
            .cleanup_all_tables()
            .await
            .expect("Failed to cleanup");
    }

    // ── SSRF Prevention Tests for WebhookProvider ────────────────────

    fn create_webhook(url: &str) -> WebhookProvider {
        WebhookProvider {
            url: url.to_string(),
            method: "POST".to_string(),
            headers: std::collections::HashMap::new(),
            timeout_secs: 30,
        }
    }

    #[tokio::test]
    async fn test_webhook_ssrf_blocks_private_ip_192_168() {
        let mut webhook = create_webhook("http://192.168.1.1/callback");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(
            result.is_err(),
            "Must block RFC 1918 private IP 192.168.x.x"
        );
    }

    #[tokio::test]
    async fn test_webhook_ssrf_blocks_private_ip_10() {
        let mut webhook = create_webhook("http://10.0.0.1:8080/hook");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(result.is_err(), "Must block RFC 1918 private IP 10.x.x.x");
    }

    #[tokio::test]
    async fn test_webhook_ssrf_blocks_private_ip_172() {
        let mut webhook = create_webhook("http://172.16.0.1/hook");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(result.is_err(), "Must block RFC 1918 private IP 172.16.x.x");
    }

    #[tokio::test]
    async fn test_webhook_ssrf_blocks_localhost() {
        let mut webhook = create_webhook("http://localhost:6379/");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(result.is_err(), "Must block localhost");
    }

    #[tokio::test]
    async fn test_webhook_ssrf_blocks_loopback_ip() {
        let mut webhook = create_webhook("http://127.0.0.1:6379/");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(result.is_err(), "Must block loopback 127.0.0.1");
    }

    #[tokio::test]
    async fn test_webhook_ssrf_blocks_cloud_metadata() {
        let mut webhook = create_webhook("http://169.254.169.254/latest/meta-data/");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(
            result.is_err(),
            "Must block AWS metadata endpoint 169.254.169.254"
        );
    }

    #[tokio::test]
    async fn test_webhook_ssrf_blocks_link_local() {
        let mut webhook = create_webhook("http://169.254.1.1/hook");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(result.is_err(), "Must block link-local 169.254.x.x");
    }

    #[tokio::test]
    async fn test_webhook_ssrf_blocks_non_http_scheme() {
        let mut webhook = create_webhook("ftp://evil.com/payload");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(result.is_err(), "Must block non-HTTP/HTTPS schemes");
    }

    #[tokio::test]
    async fn test_webhook_ssrf_allows_public_https() {
        // Use a public literal so this validation test stays deterministic in
        // offline CI while domain-based targets exercise DNS validation.
        let mut webhook = create_webhook("https://93.184.216.34/webhook");
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(result.is_ok(), "Must allow public HTTPS URLs");
    }

    #[tokio::test]
    async fn test_webhook_invalid_method_rejected() {
        let mut webhook = WebhookProvider {
            url: "https://hooks.example.com/webhook".to_string(),
            method: "DELETE".to_string(),
            headers: std::collections::HashMap::new(),
            timeout_secs: 30,
        };
        let db = Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
        let result = webhook.initialize(db).await;
        assert!(result.is_err(), "Must reject DELETE method");
    }

    // ========== Health-check email rendering ==========

    #[test]
    fn test_health_check_email_renders_branded_html() {
        let html = EmailProvider::render_health_check_email(
            "deploy.example.com",
            "email-smtp.eu-west-1.amazonaws.com",
            587,
            "noreply@example.com",
            "Jan 01, 2026 at 12:00 UTC",
        );

        // Branding: header bar and footer must be present so the message
        // reads as a real Temps email, not a debug ping.
        assert!(html.contains(">Temps<"), "expected Temps brand header");
        assert!(
            html.contains("Sent by Temps"),
            "expected footer attribution"
        );
        assert!(html.contains("Health check"), "expected status badge");
        assert!(
            html.contains("Notification provider is reachable"),
            "expected human-readable title"
        );

        // Connection details must surface the values the operator needs to
        // confirm the provider is set up correctly.
        assert!(
            html.contains("deploy.example.com"),
            "expected instance hostname in body"
        );
        assert!(
            html.contains("email-smtp.eu-west-1.amazonaws.com:587"),
            "expected smtp host:port in body"
        );
        assert!(
            html.contains("noreply@example.com"),
            "expected from-address in body"
        );
        assert!(
            html.contains("Jan 01, 2026 at 12:00 UTC"),
            "expected timestamp in body"
        );
    }

    #[test]
    fn test_health_check_email_has_valid_html_document_shape() {
        let html = EmailProvider::render_health_check_email("a", "b", 1, "c@d.e", "t");
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.trim_end().ends_with("</html>"));
        // Inline-styled <table> layout (email-client compatible) — must not
        // accidentally drift to a flex/grid layout that breaks in Outlook.
        assert!(html.contains("<table"));
        assert!(!html.contains("display: flex"));
        assert!(!html.contains("display: grid"));
    }

    // ── Escape helper unit tests ──────────────────────────────────────

    #[test]
    fn test_html_escape_encodes_all_special_chars() {
        assert_eq!(html_escape("<"), "&lt;");
        assert_eq!(html_escape(">"), "&gt;");
        assert_eq!(html_escape("&"), "&amp;");
        assert_eq!(html_escape("\""), "&quot;");
        assert_eq!(html_escape("'"), "&#x27;");
        assert_eq!(
            html_escape("<script>alert('xss')</script>"),
            "&lt;script&gt;alert(&#x27;xss&#x27;)&lt;/script&gt;"
        );
    }

    #[test]
    fn test_html_escape_passes_safe_chars_through() {
        assert_eq!(html_escape("hello world 123"), "hello world 123");
        assert_eq!(html_escape(""), "");
        // Newlines, tabs, and spaces are not HTML-special — must not be altered.
        assert_eq!(html_escape("line1\nline2\ttab"), "line1\nline2\ttab");
    }

    #[test]
    fn test_slack_escape_encodes_mrkdwn_special_chars() {
        assert_eq!(slack_escape("<"), "&lt;");
        assert_eq!(slack_escape(">"), "&gt;");
        assert_eq!(slack_escape("&"), "&amp;");
        // Full injection sequences must be neutralised.
        assert_eq!(slack_escape("<!channel>"), "&lt;!channel&gt;");
        assert_eq!(
            slack_escape("<https://evil.example|Click here>"),
            "&lt;https://evil.example|Click here&gt;"
        );
        assert_eq!(slack_escape("&amp;"), "&amp;amp;");
        // mrkdwn formatting characters must not let user text forge emphasis or
        // code blocks (e.g. a bolded fake severity, or a `DROP TABLE` code block).
        assert_eq!(slack_escape("*bold*"), "\\*bold\\*");
        assert_eq!(slack_escape("_italic_"), "\\_italic\\_");
        assert_eq!(slack_escape("`code`"), "\\`code\\`");
        assert_eq!(slack_escape("~strike~"), "\\~strike\\~");
    }

    #[test]
    fn test_slack_escape_passes_safe_chars_through() {
        assert_eq!(slack_escape("hello world 123"), "hello world 123");
        assert_eq!(slack_escape(""), "");
    }

    // ── Regression tests: HTML injection via title/metadata ───────────

    #[test]
    fn test_email_title_injection_does_not_break_html_structure() {
        // Simulates an OTel series_label value injected into the alarm title by
        // Phase 3 (per-series dynamic alerting). The value contains a closing tag
        // that would break the <h1> and inject a phishing anchor.
        let notification = Notification {
            id: "sec-test".to_string(),
            title: r#"Metric threshold breached [endpoint=</h1><a href="https://evil.example">Click to resolve</a>]"#.to_string(),
            message: "Normal message".to_string(),
            notification_type: NotificationType::Alert,
            priority: NotificationPriority::Critical,
            severity: None,
            timestamp: Utc::now(),
            metadata: std::collections::HashMap::new(),
            bypass_throttling: false,
            ..Default::default()
        };

        let html = EmailProvider::render_notification_email(&notification);

        // The injected anchor tag must not appear verbatim in the rendered output.
        assert!(
            !html.contains(r#"<a href="https://evil.example">"#),
            "rendered HTML must not contain injected anchor tag"
        );
        // The title content must still appear, but escaped.
        assert!(
            html.contains("&lt;/h1&gt;"),
            "closing h1 in title must be HTML-escaped"
        );
        assert!(
            html.contains("&lt;a href=&quot;https://evil.example&quot;&gt;"),
            "injected anchor in title must be fully HTML-escaped"
        );
    }

    #[test]
    fn test_email_metadata_value_injection_does_not_break_html_structure() {
        // Simulates an OTel attribute value (series_key) injected into the
        // DETAILS table. The value closes the current <td> and injects a script.
        let mut metadata = std::collections::HashMap::new();
        metadata.insert(
            "series_label".to_string(),
            r#"endpoint=</td><script>alert(1)</script>"#.to_string(),
        );

        let notification = Notification {
            id: "sec-test-2".to_string(),
            title: "Metric threshold breached".to_string(),
            message: "Normal message".to_string(),
            notification_type: NotificationType::Alert,
            priority: NotificationPriority::High,
            severity: None,
            timestamp: Utc::now(),
            metadata,
            bypass_throttling: false,
            ..Default::default()
        };

        let html = EmailProvider::render_notification_email(&notification);

        assert!(
            !html.contains("<script>"),
            "rendered HTML must not contain injected script tag"
        );
        assert!(
            html.contains("&lt;/td&gt;"),
            "injected closing td in metadata value must be HTML-escaped"
        );
    }

    #[test]
    fn test_email_renders_action_button_when_action_url_present() {
        // Mirrors what the error-tracking plugin attaches: a deep link to the
        // error group page plus a human-readable label.
        let mut metadata = std::collections::HashMap::new();
        metadata.insert(
            "_action_url".to_string(),
            "https://temps.example/projects/demo/errors/42".to_string(),
        );
        metadata.insert(
            "_action_label".to_string(),
            "View error details".to_string(),
        );

        let notification = Notification {
            id: "action-test".to_string(),
            title: "New error group".to_string(),
            message: "A new error was detected".to_string(),
            notification_type: NotificationType::Alert,
            priority: NotificationPriority::High,
            severity: None,
            timestamp: Utc::now(),
            metadata,
            bypass_throttling: false,
            ..Default::default()
        };

        let html = EmailProvider::render_notification_email(&notification);

        assert!(
            html.contains(r#"href="https://temps.example/projects/demo/errors/42""#),
            "rendered email must link to the action URL: {html}"
        );
        assert!(
            html.contains("View error details"),
            "rendered email must show the action label: {html}"
        );
        // `_`-prefixed keys are reserved channel payloads, not human-facing
        // metadata rows — they must not also appear in the details table.
        assert!(
            !html.contains("_action_url") && !html.contains("_action_label"),
            "reserved metadata keys must not leak into the visible details table: {html}"
        );
    }

    #[test]
    fn test_email_omits_action_button_when_action_url_absent() {
        let notification = Notification::new("New error group", "A new error was detected");

        let html = EmailProvider::render_notification_email(&notification);

        assert!(
            !html.contains("<a href="),
            "no CTA button should render when _action_url is not set: {html}"
        );
    }

    #[test]
    fn test_email_action_button_escapes_html_in_url_and_label() {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert(
            "_action_url".to_string(),
            r#"https://evil.example/"><script>alert(1)</script>"#.to_string(),
        );
        metadata.insert(
            "_action_label".to_string(),
            "<script>alert(1)</script>".to_string(),
        );

        let notification = Notification {
            id: "action-injection-test".to_string(),
            title: "New error group".to_string(),
            message: "A new error was detected".to_string(),
            notification_type: NotificationType::Alert,
            priority: NotificationPriority::High,
            severity: None,
            timestamp: Utc::now(),
            metadata,
            bypass_throttling: false,
            ..Default::default()
        };

        let html = EmailProvider::render_notification_email(&notification);

        assert!(
            !html.contains("<script>"),
            "rendered HTML must not contain an injected script tag: {html}"
        );
        assert!(
            html.contains("&lt;script&gt;"),
            "injected markup in the action URL/label must be HTML-escaped: {html}"
        );
    }

    // ── Regression test: HTML injection via message body (ADR-026 Phase 3) ──
    //
    // Attack path: OTel per-series label (e.g., `env=</td><a href="...">`) is
    // embedded into `alarm.title` by the metric-alert evaluator.  When the alarm
    // resolves, `alarm_service::send_resolved_notification` formats the message as
    //   format!("Alarm '{}' has been resolved.\nOriginal severity: {}", alarm.title, …)
    // and sends it through `render_notification_email`.  The old `contains("</")` heuristic
    // would have passed the entire message through unescaped, injecting arbitrary HTML.
    #[test]
    fn test_email_message_injection_via_resolved_alarm_label_is_escaped() {
        // Mirrors exactly what alarm_service::send_resolved_notification produces when
        // alarm.title embeds an attacker-controlled OTel series_label.
        let injected_title =
            r#"Metric threshold breached [env=</td><a href="https://evil.example">click</a>]"#;
        let message = format!(
            "Alarm '{}' has been resolved.\nOriginal severity: critical",
            injected_title
        );

        let notification = Notification {
            id: "sec-test-msg".to_string(),
            title: "Resolved: Metric threshold breached".to_string(),
            message,
            notification_type: NotificationType::Info,
            priority: NotificationPriority::Normal,
            severity: None,
            timestamp: Utc::now(),
            metadata: std::collections::HashMap::new(),
            bypass_throttling: false,
            ..Default::default()
        };

        let html = EmailProvider::render_notification_email(&notification);

        // The injected anchor must not appear verbatim.
        assert!(
            !html.contains(r#"<a href="https://evil.example">"#),
            "rendered HTML must not contain unescaped injected anchor from message"
        );
        // The closing </td> from the injection must not appear verbatim.
        assert!(
            !html.contains("</td><a"),
            "rendered HTML must not contain unescaped </td> injection from message"
        );
        // The angle-bracket content must be entity-encoded instead.
        assert!(
            html.contains("&lt;/td&gt;"),
            "injected </td> in message must be HTML-escaped to &lt;/td&gt;"
        );
        assert!(
            html.contains("&lt;a href=&quot;https://evil.example&quot;&gt;"),
            "injected anchor in message must be fully HTML-escaped"
        );
        // Newlines must still become <br> so multi-line messages render correctly.
        assert!(
            html.contains("<br>"),
            "newline in message must be converted to <br>"
        );
    }

    #[test]
    fn test_safe_title_renders_identically_without_escaping() {
        // A title with no HTML-special characters must produce the exact same
        // visible text after escaping (byte-for-byte in the rendered document).
        let title = "Metric alert fired for deployment my-app in environment production";
        let notification = Notification {
            id: "safe-test".to_string(),
            title: title.to_string(),
            message: "Normal message".to_string(),
            notification_type: NotificationType::Alert,
            priority: NotificationPriority::High,
            severity: None,
            timestamp: Utc::now(),
            metadata: std::collections::HashMap::new(),
            bypass_throttling: false,
            ..Default::default()
        };

        let html = EmailProvider::render_notification_email(&notification);

        // The title must appear verbatim — no extra escaping of safe characters.
        assert!(
            html.contains(title),
            "safe title must appear unchanged in rendered HTML"
        );
    }

    #[test]
    fn test_slack_channel_mention_injection_is_neutralised() {
        // The Slack mrkdwn `<!channel>` sequence would trigger an @channel
        // notification flood if passed through unescaped.
        let title = "Metric alert [env=<!channel>]";
        let message = "Value exceeded threshold. See <https://evil.example|dashboard>.";

        let escaped_title = slack_escape(title);
        let escaped_message = slack_escape(message);

        assert!(
            !escaped_title.contains("<!channel>"),
            "<!channel> must be neutralised in Slack title"
        );
        assert!(
            escaped_title.contains("&lt;!channel&gt;"),
            "escaped title must contain the HTML-entity form"
        );
        assert!(
            !escaped_message.contains("<https://evil.example|dashboard>"),
            "mrkdwn link must be neutralised in Slack message"
        );
        assert!(
            escaped_message.contains("&lt;https://evil.example|dashboard&gt;"),
            "escaped message must contain the HTML-entity form"
        );
    }

    /// `send`/`health_check` must go through the hardened client: a URL
    /// outside hooks.slack.com (here a loopback mock) is refused before any
    /// request is made, instead of being POSTed by a bare client.
    #[tokio::test]
    async fn test_slack_send_refuses_non_slack_and_loopback_urls() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let provider = SlackProvider {
            webhook_url: server.uri(),
            channel: None,
        };
        let error = provider
            .send(&Notification::new("t", "m"))
            .await
            .expect_err("a non-Slack webhook URL must be refused");
        assert!(error.to_string().contains("hooks.slack.com"), "{error}");
        assert!(!provider.health_check().await.unwrap_or(true));

        let requests = server.received_requests().await.unwrap_or_default();
        assert!(requests.is_empty(), "no request may reach the target");
    }

    #[tokio::test]
    async fn test_slack_http_client_does_not_echo_secret_url() {
        // The Slack webhook URL is the credential: validation errors must
        // show the redacted form, never the path. A loopback literal fails
        // validation without any DNS lookup.
        let error = pinned_webhook_http_client(
            "https://127.0.0.1/services/T000/B000/SECRETTOKEN",
            SLACK_WEBHOOK_DISPLAY,
            HttpLimits::default(),
        )
        .await
        .expect_err("loopback must be refused");
        assert!(!error.to_string().contains("SECRETTOKEN"), "{error}");
        assert!(
            matches!(&error, WebhookDeliveryError::InvalidUrl { url, .. } if url == SLACK_WEBHOOK_DISPLAY),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn test_slack_http_client_rejects_non_slack_host_with_typed_error() {
        let provider = SlackProvider {
            webhook_url: "https://hooks.example.test/services/T000/B000/SECRETTOKEN".to_string(),
            channel: None,
        };
        let error = provider
            .http_client()
            .await
            .expect_err("a host outside hooks.slack.com must be refused");
        assert!(
            matches!(
                error,
                WebhookDeliveryError::NotSlackWebhook {
                    prefix: SLACK_WEBHOOK_PREFIX,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains("SECRETTOKEN"), "{error}");
    }

    #[tokio::test]
    async fn test_slack_send_uses_webhook_default_when_channel_is_absent() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let provider = SlackProvider {
            webhook_url: server.uri(),
            channel: None,
        };
        provider
            .send_with_client(
                &reqwest::Client::new(),
                &Notification::new("Default route", "Use webhook channel"),
            )
            .await
            .expect("Slack delivery should succeed");

        let requests = server
            .received_requests()
            .await
            .expect("request capture should succeed");
        assert_eq!(requests.len(), 1);
        let payload: serde_json::Value =
            serde_json::from_slice(&requests[0].body).expect("Slack payload should be JSON");
        assert!(
            payload.get("channel").is_none(),
            "an absent channel must let Slack use the webhook default"
        );
    }

    #[tokio::test]
    async fn test_slack_send_excludes_action_url_metadata_and_html() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let provider = SlackProvider {
            webhook_url: server.uri(),
            channel: Some("#alerts".to_string()),
        };

        // Mirrors what the error-tracking plugin attaches for the email's CTA
        // button (`_action_url`/`_action_label`) plus a message containing raw
        // HTML/mrkdwn-dangerous characters, to prove neither reaches Slack.
        let notification = Notification::new(
            "Error alert",
            "See <a href=\"https://evil.example\">details</a> for env=<!channel>",
        )
        .with_metadata(
            "_action_url",
            "https://temps.example/projects/demo/errors/42",
        )
        .with_metadata("_action_label", "View error details");

        provider
            .send_with_client(&reqwest::Client::new(), &notification)
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8(requests[0].body.clone()).unwrap();

        assert!(
            !body.contains("\"channel\"") && !body.contains("#alerts"),
            "incoming webhooks must use their Slack-configured channel: {body}"
        );

        assert!(
            !body.contains("_action_url") && !body.contains("temps.example"),
            "reserved _action_url metadata must never be sent to Slack: {body}"
        );
        assert!(
            !body.contains("<a href"),
            "raw HTML anchor tags must never reach Slack unescaped: {body}"
        );
        assert!(
            !body.contains("<!channel>"),
            "raw mrkdwn @channel mention must be neutralised: {body}"
        );
        assert!(
            body.contains("&lt;a href=") && body.contains("&lt;/a&gt;"),
            "HTML tags in the message must be escaped to literal entities: {body}"
        );
        assert!(
            body.contains("&lt;!channel&gt;"),
            "mrkdwn @channel mention must be escaped to literal entities: {body}"
        );
    }

    #[tokio::test]
    async fn test_slack_digest_uses_text_alternative_without_duplicate_field() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let provider = SlackProvider {
            webhook_url: server.uri(),
            channel: None,
        };
        let notification = Notification::new(
            "Weekly Digest",
            "<!DOCTYPE html><html><body>HTML-only marker</body></html>",
        )
        .with_metadata(
            "text_body",
            "Deployments: 3\nhttps://example.test/projects\n<!channel>",
        )
        .with_metadata("project", "demo");
        provider
            .send_with_client(&reqwest::Client::new(), &notification)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        let attachment = &payload["attachments"][0];
        assert_eq!(
            attachment["text"],
            "Deployments: 3\nhttps://example.test/projects\n&lt;!channel&gt;"
        );
        assert_eq!(attachment["fields"].as_array().unwrap().len(), 1);
        assert!(!payload.to_string().contains("HTML-only marker"));
        assert!(!payload.to_string().contains("text_body"));
    }

    #[test]
    fn test_cloudflare_digest_plain_text_does_not_include_html_or_duplicate_body() {
        let notification = Notification::new(
            "Weekly Digest",
            "<!DOCTYPE html><html>HTML-only marker</html>",
        )
        .with_metadata("text_body", "Deployments: 3\nhttps://example.test/projects");
        let text = CloudflareProvider::render_text_body(&notification);
        assert!(text.contains("Deployments: 3\nhttps://example.test/projects"));
        assert!(!text.contains("HTML-only marker"));
        assert!(!text.contains("text_body:"));
        assert_eq!(text.matches("Deployments: 3").count(), 1);
    }

    #[tokio::test]
    async fn test_slack_send_returns_an_error_for_rejected_webhooks() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(410).set_body_string("invalid_token"))
            .mount(&server)
            .await;

        let provider = SlackProvider {
            webhook_url: server.uri(),
            channel: Some("#incidents".to_string()),
        };
        let error = provider
            .send_with_client(
                &reqwest::Client::new(),
                &Notification::new("Critical", "Webhook rejected"),
            )
            .await
            .expect_err("Slack HTTP failures must not be reported as successful deliveries");

        assert!(error.to_string().contains("410 Gone"));
    }

    #[test]
    fn provider_config_masking_covers_each_credential_shape() {
        let mut config = serde_json::json!({
            "password": "smtp-secret",
            "smtp_password": "smtp-secret-alias",
            "webhook_url": "https://hooks.example/secret",
            "api_token": "cloudflare-secret",
            "oauth": {
                "client_secret": "oauth-secret",
                "access_token": "oauth-token",
                "clientSecret": "camel-secret",
                "accessToken": "camel-token",
                "issuer": "https://issuer.example.test"
            },
            "webhookUrl": "https://hooks.example/camel-secret",
            "targets": [
                [
                    {"signing_key": "nested-array-secret", "name": "primary"}
                ]
            ],
            "headers": {
                "Authorization": "Bearer secret",
                "X-Webhook-Secret": "secret"
            },
            "smtp_host": "smtp.example.com"
        });

        NotificationService::mask_provider_config(&mut config);

        assert_eq!(config["password"], "***");
        assert_eq!(config["smtp_password"], "***");
        assert_eq!(config["webhook_url"], "***");
        assert_eq!(config["api_token"], "***");
        assert_eq!(config["oauth"]["client_secret"], "***");
        assert_eq!(config["oauth"]["access_token"], "***");
        assert_eq!(config["oauth"]["clientSecret"], "***");
        assert_eq!(config["oauth"]["accessToken"], "***");
        assert_eq!(config["oauth"]["issuer"], "https://issuer.example.test");
        assert_eq!(config["webhookUrl"], "***");
        assert_eq!(config["targets"][0][0]["signing_key"], "***");
        assert_eq!(config["targets"][0][0]["name"], "primary");
        assert_eq!(config["headers"]["Authorization"], "***");
        assert_eq!(config["headers"]["X-Webhook-Secret"], "***");
        assert_eq!(config["smtp_host"], "smtp.example.com");
    }

    #[test]
    fn provider_config_update_preserves_masked_credentials() {
        let existing = serde_json::json!({
            "password": "smtp-secret",
            "webhook_url": "https://hooks.slack.com/services/secret",
            "url": "https://example.com/webhook/secret",
            "headers": {"Authorization": "Bearer secret"},
            "oauth": {"client_secret": {"primary": "nested-secret"}}
        });
        let mut replacement = serde_json::json!({
            "password": "***",
            "webhook_url": "***",
            "url": "***",
            "headers": {"Authorization": "***"},
            "oauth": {"client_secret": "***"},
            "smtp_host": "smtp.example.com"
        });

        NotificationService::merge_masked_values(&existing, &mut replacement, "")
            .expect("matching masked paths should preserve existing credentials");

        assert_eq!(replacement["password"], "smtp-secret");
        assert_eq!(
            replacement["webhook_url"],
            "https://hooks.slack.com/services/secret"
        );
        assert_eq!(replacement["url"], "https://example.com/webhook/secret");
        assert_eq!(replacement["headers"]["Authorization"], "Bearer secret");
        assert_eq!(
            replacement["oauth"]["client_secret"],
            serde_json::json!({"primary": "nested-secret"})
        );
        assert_eq!(replacement["smtp_host"], "smtp.example.com");
    }

    #[test]
    fn provider_config_update_rejects_renamed_masked_credential() {
        let existing = serde_json::json!({
            "headers": {"Authorization": "Bearer secret"}
        });
        let mut replacement = serde_json::json!({
            "headers": {"X-Authorization": "***"}
        });

        let error = NotificationService::merge_masked_values(&existing, &mut replacement, "")
            .expect_err("a sentinel cannot be moved to a new path");

        assert!(error.to_string().contains("headers.X-Authorization"));
    }

    #[test]
    fn provider_config_update_rejects_masked_values_inside_arrays() {
        let existing = serde_json::json!({
            "targets": [
                {"name": "primary", "access_token": "first-secret"},
                {"name": "secondary", "access_token": "second-secret"}
            ]
        });
        let mut replacement = serde_json::json!({
            "targets": [
                {"name": "secondary", "access_token": "***"},
                {"name": "primary", "access_token": "***"}
            ]
        });

        let error = NotificationService::merge_masked_values(&existing, &mut replacement, "")
            .expect_err("array sentinels are structurally ambiguous after edits");

        assert!(error.to_string().contains("inside array 'targets'"));
    }

    #[test]
    fn a_changed_destination_cannot_keep_masked_credentials() {
        let existing = serde_json::json!({
            "url": "https://hooks.example.com/incident",
            "headers": {"Authorization": "Bearer secret"}
        });
        let moved = serde_json::json!({
            "url": "https://other.example.net/collect",
            "headers": {"Authorization": "***"}
        });

        let error = NotificationService::reject_masked_values_for_changed_destination(
            "webhook", &existing, &moved,
        )
        .expect_err("moving a webhook must not carry its masked credentials along");

        assert!(matches!(
            error,
            NotificationProviderConfigMergeError::DestinationChangedWithMaskedValue {
                ref field,
                ref path
            } if field == "url" && path == "headers.Authorization"
        ));
    }

    #[test]
    fn an_unchanged_or_masked_destination_keeps_masked_credentials() {
        let existing = serde_json::json!({
            "url": "https://hooks.example.com/incident",
            "headers": {"Authorization": "Bearer secret"}
        });
        for url in ["***", "https://hooks.example.com/incident"] {
            let replacement = serde_json::json!({
                "url": url,
                "headers": {"Authorization": "***"}
            });
            NotificationService::reject_masked_values_for_changed_destination(
                "webhook",
                &existing,
                &replacement,
            )
            .unwrap_or_else(|error| panic!("url {url} is not a new destination: {error}"));
        }
    }

    #[test]
    fn a_changed_destination_with_re_entered_credentials_is_accepted() {
        let existing = serde_json::json!({
            "url": "https://hooks.example.com/incident",
            "headers": {"Authorization": "Bearer secret"}
        });
        let moved = serde_json::json!({
            "url": "https://hooks.example.net/incident",
            "headers": {"Authorization": "Bearer new-secret"}
        });

        NotificationService::reject_masked_values_for_changed_destination(
            "webhook", &existing, &moved,
        )
        .expect("nothing is carried over when every credential is sent again");
    }

    #[test]
    fn email_transport_changes_cannot_keep_a_masked_password() {
        let existing = serde_json::json!({
            "smtp_host": "smtp.example.com",
            "smtp_port": 587,
            "tls_mode": "Starttls",
            "starttls_required": true,
            "accept_invalid_certs": false,
            "password": "smtp-secret"
        });
        for (field, value) in [
            ("smtp_host", serde_json::json!("smtp.other.example")),
            ("smtp_port", serde_json::json!(25)),
            ("tls_mode", serde_json::json!("None")),
            ("starttls_required", serde_json::json!(false)),
            ("accept_invalid_certs", serde_json::json!(true)),
        ] {
            let mut replacement = existing.clone();
            replacement["password"] = serde_json::json!("***");
            replacement[field] = value;

            let error = NotificationService::reject_masked_values_for_changed_destination(
                "email",
                &existing,
                &replacement,
            )
            .expect_err("a changed transport must not keep the masked password");
            assert!(error.to_string().contains(field), "{error}");
        }
    }

    #[test]
    fn providers_without_a_redirectable_destination_are_not_restricted() {
        let existing = serde_json::json!({"webhook_url": "https://hooks.slack.com/services/A"});
        let replacement = serde_json::json!({"webhook_url": "***", "channel": "#other"});

        NotificationService::reject_masked_values_for_changed_destination(
            "slack",
            &existing,
            &replacement,
        )
        .expect("slack only accepts its own URL prefix");
    }

    #[tokio::test]
    async fn update_provider_refuses_to_move_a_webhook_with_its_stored_credentials() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-provider-destination-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let provider = service
            .add_provider(
                "Incident webhook".to_string(),
                "webhook".to_string(),
                serde_json::json!({
                    "url": "https://hooks.example.com/incident",
                    "method": "POST",
                    "headers": {"Authorization": "Bearer admin-secret"},
                    "timeout_secs": 30
                }),
                true,
            )
            .await
            .expect("webhook provider should be created");

        let error = service
            .update_provider(
                provider.id,
                UpdateProviderRequest {
                    name: None,
                    config: Some(serde_json::json!({
                        "url": "https://other.example.net/collect",
                        "method": "POST",
                        "headers": {"Authorization": "***"},
                        "timeout_secs": 30
                    })),
                    enabled: None,
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
            )
            .await
            .expect_err("the stored Authorization header must not follow a new URL");
        assert!(
            matches!(error, NotificationError::ConfigMerge(_)),
            "{error:#}"
        );

        let stored = service
            .get_provider(provider.id)
            .await
            .expect("provider should load")
            .expect("provider should still exist");
        let config = service
            .decrypt_provider_config_raw(Some(stored.id), &stored.config)
            .expect("stored config should decrypt");
        assert_eq!(config["url"], "https://hooks.example.com/incident");
        assert_eq!(config["headers"]["Authorization"], "Bearer admin-secret");
    }

    /// ADR-136: password reset links go out through the enabled mail server.
    /// The handler refuses to add or change one while approvals are on; this
    /// is the write, for approvals turned on after the handler looked.
    #[tokio::test]
    async fn a_mail_server_is_not_written_once_approvals_are_on() {
        use sea_orm::ConnectionTrait;
        let test_db = test_database_or_skip!();
        let db = test_db.connection_arc();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-provider-approval-test",
        ));
        let service = Arc::new(NotificationService::new(db.clone(), encryption_service));
        let mail = |host: &str| {
            serde_json::json!({
                "smtp_host": host,
                "smtp_port": 587,
                "username": "mailer",
                "password": "smtp-secret",
                "from_name": null,
                "from_address": "alerts@example.com",
                "to_addresses": ["ops@example.com"],
                "tls_mode": "Starttls",
                "starttls_required": true,
                "accept_invalid_certs": false
            })
        };
        let change =
            |config: Option<serde_json::Value>, enabled: Option<bool>| UpdateProviderRequest {
                name: None,
                config,
                enabled,
                use_for_account_email: None,
            };
        let provider = service
            .add_provider(
                "Mail".to_string(),
                "email".to_string(),
                mail("smtp.example.com"),
                true,
            )
            .await
            .expect("approvals are off");

        // Approvals are being turned on while the write is under way: it
        // waits for that to finish and then sees it.
        let turning_on = db.begin().await.expect("begin");
        turning_on
            .execute_unprepared("UPDATE approval_settings SET enabled = true")
            .await
            .expect("turn approvals on");
        let moving = tokio::spawn({
            let service = service.clone();
            let moved = change(Some(mail("smtp.other.example")), None);
            let id = provider.id;
            async move {
                service
                    .update_provider(id, moved.check_destination().await)
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!moving.is_finished(), "the write did not wait");
        turning_on.commit().await.expect("commit");
        let moved = moving.await.expect("join");
        assert!(
            matches!(moved, Err(NotificationError::Clearance(_))),
            "{moved:?}"
        );

        let added = service
            .add_provider(
                "Another".to_string(),
                "email".to_string(),
                mail("smtp.other.example"),
                false,
            )
            .await;
        assert!(
            matches!(added, Err(NotificationProviderCreateError::Clearance(_))),
            "{added:?}"
        );
        // Turning it off sends nothing anywhere new; turning it on again does.
        service
            .update_provider(
                provider.id,
                change(None, Some(false)).check_destination().await,
            )
            .await
            .expect("a mail server can always be turned off");
        let enabled = service
            .update_provider(
                provider.id,
                change(None, Some(true)).check_destination().await,
            )
            .await;
        assert!(
            matches!(enabled, Err(NotificationError::Clearance(_))),
            "{enabled:?}"
        );
        // Not a mail server: nobody is asked.
        service
            .add_provider(
                "Webhook".to_string(),
                "webhook".to_string(),
                serde_json::json!({
                    "url": "https://hooks.example.com/incident",
                    "method": "POST",
                    "headers": {},
                    "timeout_secs": 30
                }),
                true,
            )
            .await
            .expect("only mail servers are asked about");
    }

    #[tokio::test]
    async fn update_provider_keeps_masked_credentials_when_the_destination_is_unchanged() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-provider-destination-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let provider = service
            .add_provider(
                "Incident email".to_string(),
                "email".to_string(),
                serde_json::json!({
                    "smtp_host": "smtp.example.com",
                    "smtp_port": 587,
                    "username": "mailer",
                    "password": "smtp-secret",
                    "from_name": null,
                    "from_address": "alerts@example.com",
                    "to_addresses": ["ops@example.com"],
                    "tls_mode": "Starttls",
                    "starttls_required": true,
                    "accept_invalid_certs": false
                }),
                true,
            )
            .await
            .expect("email provider should be created");

        service
            .update_provider(
                provider.id,
                UpdateProviderRequest {
                    name: None,
                    config: Some(serde_json::json!({
                        "smtp_host": "smtp.example.com",
                        "smtp_port": 587,
                        "username": "mailer",
                        "password": "***",
                        "from_name": null,
                        "from_address": "alerts@example.com",
                        "to_addresses": ["ops@example.com", "oncall@example.com"],
                        "tls_mode": "Starttls",
                        "starttls_required": true,
                        "accept_invalid_certs": false
                    })),
                    enabled: None,
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
            )
            .await
            .expect("editing recipients must keep working without re-entering the password");

        let stored = service
            .get_provider(provider.id)
            .await
            .expect("provider should load")
            .expect("provider should still exist");
        let config = service
            .decrypt_provider_config_raw(Some(stored.id), &stored.config)
            .expect("stored config should decrypt");
        assert_eq!(config["password"], "smtp-secret");
        assert_eq!(config["to_addresses"][1], "oncall@example.com");
    }

    #[test]
    fn webhook_headers_are_revealed_one_at_a_time() {
        let config = serde_json::json!({
            "url": "https://example.com/webhook",
            "headers": {
                "Authorization": "Bearer secret",
                "X-Webhook-Secret": "second secret"
            }
        });

        assert!(!is_provider_config_field_revealable("webhook", "headers"));
        assert!(is_provider_config_field_revealable(
            "webhook",
            "headers.Authorization"
        ));
        assert!(is_provider_config_field_revealable(
            "custom",
            "oauth.client_secret"
        ));
        assert!(!is_provider_config_field_revealable(
            "custom",
            "oauth.issuer"
        ));
        assert_eq!(
            provider_config_field(&config, "headers.Authorization"),
            Some(&serde_json::json!("Bearer secret"))
        );
        assert_eq!(
            provider_config_field(&config, "headers.X-Webhook-Secret"),
            Some(&serde_json::json!("second secret"))
        );
    }

    #[test]
    fn malformed_provider_configs_are_fail_safe_masked() {
        for malformed in [
            serde_json::json!("Bearer plaintext"),
            serde_json::json!({"headers": "Bearer plaintext"}),
            serde_json::json!({"headers": ["Authorization", "Bearer plaintext"]}),
        ] {
            let mut masked = malformed;
            NotificationService::mask_provider_config(&mut masked);
            assert!(!masked.to_string().contains("plaintext"));
        }
    }

    fn notification_provider_model(
        encryption_service: &temps_core::EncryptionService,
        config: serde_json::Value,
    ) -> notification_providers::Model {
        notification_providers::Model {
            id: 17,
            name: "Custom OAuth".to_string(),
            provider_type: "custom".to_string(),
            config: encryption_service
                .encrypt_string(&config.to_string())
                .unwrap(),
            enabled: true,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            use_for_account_email: false,
        }
    }

    #[tokio::test]
    async fn reveal_provider_config_value_supports_nested_sensitive_fields() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-reveal-test",
        ));
        let provider = notification_provider_model(
            encryption_service.as_ref(),
            serde_json::json!({
                "oauth": {
                    "client_secret": "oauth-secret",
                    "issuer": "https://issuer.example.test"
                }
            }),
        );
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![provider]])
            .into_connection();
        let service = NotificationService::new(Arc::new(db), encryption_service);

        let (_, value) = service
            .reveal_provider_config_value(17, "oauth.client_secret")
            .await
            .unwrap();

        assert_eq!(value, "oauth-secret");
    }

    #[tokio::test]
    async fn reveal_provider_config_value_rejects_non_sensitive_fields() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-reveal-test",
        ));
        let provider = notification_provider_model(
            encryption_service.as_ref(),
            serde_json::json!({"oauth": {"issuer": "https://issuer.example.test"}}),
        );
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![provider]])
            .into_connection();
        let service = NotificationService::new(Arc::new(db), encryption_service);

        let error = service
            .reveal_provider_config_value(17, "oauth.issuer")
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            NotificationProviderRevealError::FieldNotRevealable {
                provider_id: 17,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn reveal_provider_config_value_reports_not_found_and_database_errors() {
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-reveal-test",
        ));
        let not_found_db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<notification_providers::Model>::new()])
            .into_connection();
        let not_found_service =
            NotificationService::new(Arc::new(not_found_db), encryption_service.clone());
        let error = not_found_service
            .reveal_provider_config_value(404, "api_token")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NotificationProviderRevealError::ProviderNotFound { provider_id: 404 }
        ));

        let database_error = sea_orm::DbErr::Custom("database unavailable".to_string());
        let error_db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([database_error])
            .into_connection();
        let error_service = NotificationService::new(Arc::new(error_db), encryption_service);
        let error = error_service
            .reveal_provider_config_value(17, "api_token")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NotificationProviderRevealError::Database {
                provider_id: 17,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn scoped_counts_leave_out_routes_filtered_on_another_project_or_source() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-scoped-destination-count-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let provider = service
            .add_provider(
                "Uptime channel".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/TEST/TEST/scoped",
                    "channel": "#uptime"
                }),
                true,
            )
            .await
            .unwrap();
        let routing = NotificationRoutingService::new(test_db.connection_arc());
        let route = routing
            .list(1, 20)
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|route| route.provider_ids == vec![provider.id])
            .unwrap();
        routing
            .update(
                route.id,
                crate::UpdateNotificationRoute {
                    sources: Some(vec!["uptime".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let database_down = temps_core::notifications::NotificationScope {
            project_id: Some(4),
            environment_id: None,
            source: Some(temps_core::notifications::NotificationSource::Platform),
        };
        let uptime = temps_core::notifications::NotificationScope {
            source: Some(temps_core::notifications::NotificationSource::Uptime),
            ..database_down
        };

        assert_eq!(
            service
                .destination_count(NotificationSeverity::Critical)
                .await
                .unwrap(),
            1,
            "a caller that names no scope still counts the uptime route"
        );
        assert_eq!(
            service
                .scoped_destination_count(NotificationSeverity::Critical, &database_down)
                .await
                .unwrap(),
            0,
            "a platform alarm never reaches an uptime-only route"
        );
        assert!(!service.is_configured_for(&database_down).await.unwrap());
        assert_eq!(
            service
                .scoped_destination_count(NotificationSeverity::Critical, &uptime)
                .await
                .unwrap(),
            1
        );
        assert!(service.is_configured_for(&uptime).await.unwrap());

        test_db.cleanup_all_tables().await.unwrap();
    }

    #[tokio::test]
    async fn destination_count_only_counts_enabled_providers_routed_for_the_severity() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-destination-count-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        assert_eq!(
            service
                .destination_count(NotificationSeverity::Critical)
                .await
                .unwrap(),
            0
        );

        let slack = |hook: &str| {
            serde_json::json!({
                "webhook_url": format!("https://hooks.slack.com/services/TEST/TEST/{hook}"),
                "channel": "#alerts"
            })
        };
        let enabled = service
            .add_provider("Enabled".to_string(), "slack".to_string(), slack("A"), true)
            .await
            .unwrap();
        service
            .add_provider(
                "Disabled".to_string(),
                "slack".to_string(),
                slack("B"),
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            service
                .destination_count(NotificationSeverity::Critical)
                .await
                .unwrap(),
            1,
            "a disabled provider is not a destination"
        );

        // Narrow the enabled provider's only route below critical.
        let routing = NotificationRoutingService::new(test_db.connection_arc());
        let route = routing
            .list(1, 20)
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|route| route.provider_ids == vec![enabled.id])
            .unwrap();
        routing
            .update(
                route.id,
                crate::UpdateNotificationRoute {
                    name: None,
                    enabled: None,
                    min_severity: Some("debug".to_string()),
                    max_severity: Some("warning".to_string()),
                    provider_ids: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            service
                .destination_count(NotificationSeverity::Critical)
                .await
                .unwrap(),
            0,
            "a provider whose routes stop below critical does not receive critical alarms"
        );
        assert!(
            service.is_configured().await.unwrap(),
            "the severity-blind check still reports a destination, which is why the \
             health card must not rely on it for a critical alarm"
        );
        assert_eq!(
            service
                .destination_count(NotificationSeverity::Warning)
                .await
                .unwrap(),
            1
        );

        // A route narrowed to error tracking counts only for notifications of that source.
        routing
            .update(
                route.id,
                crate::UpdateNotificationRoute {
                    sources: Some(vec!["error_tracking".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let alert = Notification::new("Error alert", "An error happened")
            .with_severity(NotificationSeverity::Warning)
            .with_source(crate::types::NotificationSource::ErrorTracking);
        let uptime = Notification::new("Monitor down", "The monitor is down")
            .with_severity(NotificationSeverity::Warning)
            .with_source(crate::types::NotificationSource::Uptime);
        assert_eq!(
            service
                .notification_destination_count(&alert)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            service
                .notification_destination_count(&uptime)
                .await
                .unwrap(),
            0,
            "a route filtered on another source is not a destination of this notification"
        );
    }

    /// A sender whose operator turned a channel off leaves that kind of
    /// provider out, and only that kind: the others its routes select still
    /// receive the notification.
    #[tokio::test]
    async fn excluded_provider_kinds_are_left_out_of_a_notification() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-excluded-kind-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        service
            .add_provider(
                "Team Slack".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/TEST/TEST/TEST",
                    "channel": "#alerts"
                }),
                true,
            )
            .await
            .expect("the Slack provider is added");
        service
            .add_provider(
                "Incident email".to_string(),
                "email".to_string(),
                serde_json::json!({
                    "smtp_host": "smtp.example.com",
                    "smtp_port": 587,
                    "username": "mailer",
                    "password": "smtp-secret",
                    "from_name": null,
                    "from_address": "alerts@example.com",
                    "to_addresses": ["ops@example.com"],
                    "tls_mode": "Starttls",
                    "starttls_required": true,
                    "accept_invalid_certs": false
                }),
                true,
            )
            .await
            .expect("the email provider is added");
        let notification = Notification::new("Deployment failed", "body")
            .with_priority(NotificationPriority::Normal);

        let reached = |excluded: &'static [&'static str]| {
            let service = &service;
            let notification = &notification;
            async move {
                service
                    .get_enabled_providers(notification, excluded)
                    .await
                    .expect("providers resolve")
                    .len()
            }
        };
        assert_eq!(reached(&[]).await, 2, "both routed providers by default");
        assert_eq!(reached(&["slack"]).await, 1, "only Slack is left out");
        assert_eq!(reached(&["email"]).await, 1, "only email is left out");
        assert_eq!(reached(&["webhook"]).await, 2, "no webhook to leave out");
        assert_eq!(reached(&["slack", "email"]).await, 0);
    }

    #[tokio::test]
    async fn add_provider_atomically_creates_a_catch_all_route() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-provider-route-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);

        let provider = service
            .add_provider(
                "Slack team alerts".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/TEST/TEST/TEST",
                    "channel": "#alerts"
                }),
                true,
            )
            .await
            .expect("provider and its catch-all route should be created");
        let disabled_provider = service
            .add_provider(
                "Disabled Slack".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/TEST/TEST/DISABLED",
                    "channel": "#disabled"
                }),
                false,
            )
            .await
            .expect("disabled provider should still receive a catch-all route");

        let routing = NotificationRoutingService::new(test_db.connection_arc());
        let routes = routing
            .list(1, 20)
            .await
            .expect("catch-all route should be readable");
        assert_eq!(routes.total, 2);
        for created_provider in [&provider, &disabled_provider] {
            let route = routes
                .items
                .iter()
                .find(|route| route.provider_ids == vec![created_provider.id])
                .expect("each provider should have its own catch-all route");
            assert_eq!(
                route.name,
                NotificationRoutingService::catch_all_route_name(
                    created_provider.id,
                    &created_provider.name
                )
            );
            assert_eq!(route.min_severity, "debug");
            assert_eq!(route.max_severity, "emergency");
            assert!(
                route.enabled,
                "catch-all routes must be ready for later enabling"
            );
        }

        for severity in [NotificationSeverity::Debug, NotificationSeverity::Emergency] {
            let resolved = routing
                .resolve_provider_models(severity, &RouteQuery::any())
                .await
                .expect("catch-all route should resolve at both severity bounds");
            assert_eq!(resolved.len(), 1);
            assert_eq!(resolved[0].id, provider.id);
        }

        service
            .update_provider(
                disabled_provider.id,
                UpdateProviderRequest {
                    name: None,
                    config: None,
                    enabled: Some(true),
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
            )
            .await
            .expect("disabled provider should be enableable")
            .expect("disabled provider should still exist");
        let resolved = routing
            .resolve_provider_models(NotificationSeverity::Debug, &RouteQuery::any())
            .await
            .expect("the existing catch-all route should activate with its provider");
        assert_eq!(
            resolved
                .into_iter()
                .map(|resolved_provider| resolved_provider.id)
                .collect::<std::collections::HashSet<_>>(),
            std::collections::HashSet::from([provider.id, disabled_provider.id])
        );

        test_db
            .cleanup_all_tables()
            .await
            .expect("notification route test data should clean up");
    }

    fn preferences_refusal(preferences: &NotificationPreferences) -> (&'static str, String) {
        match preferences.validate() {
            Err(NotificationPreferencesError::Validation { field, reason }) => (field, reason),
            other => panic!("{preferences:?} must be refused, got {other:?}"),
        }
    }

    #[test]
    fn default_and_console_preferences_are_valid() {
        assert!(NotificationPreferences::default().validate().is_ok());
        for severity in ["info", "warning", "critical", "Error", "emergency", "debug"] {
            let preferences = NotificationPreferences {
                minimum_severity: severity.to_string(),
                ..Default::default()
            };
            assert!(preferences.validate().is_ok(), "{severity} is a severity");
        }
        for (day, time) in [("monday", "00:00"), ("Friday", "23:59"), ("sun", "09:30")] {
            let preferences = NotificationPreferences {
                digest_send_day: day.to_string(),
                digest_send_time: time.to_string(),
                ..Default::default()
            };
            assert!(preferences.validate().is_ok(), "{day} {time} is valid");
        }
    }

    /// The reported values: each one is refused and the refusal names its
    /// field and what would be accepted.
    #[test]
    fn preferences_that_can_never_work_are_refused() {
        let cases: Vec<(NotificationPreferences, &str, &str)> = vec![
            (
                NotificationPreferences {
                    error_threshold: 0,
                    ..Default::default()
                },
                "error_threshold",
                "at least 1",
            ),
            (
                NotificationPreferences {
                    error_time_window: -1,
                    ..Default::default()
                },
                "error_time_window",
                "at least 1",
            ),
            (
                NotificationPreferences {
                    ssl_days_before_expiration: -30,
                    ..Default::default()
                },
                "ssl_days_before_expiration",
                "at least 1",
            ),
            (
                NotificationPreferences {
                    digest_send_time: "25:61".to_string(),
                    ..Default::default()
                },
                "digest_send_time",
                "HH:MM",
            ),
            (
                NotificationPreferences {
                    digest_send_time: "9:00".to_string(),
                    ..Default::default()
                },
                "digest_send_time",
                "HH:MM",
            ),
            (
                NotificationPreferences {
                    digest_send_time: "".to_string(),
                    ..Default::default()
                },
                "digest_send_time",
                "HH:MM",
            ),
            (
                NotificationPreferences {
                    digest_send_day: "funday".to_string(),
                    ..Default::default()
                },
                "digest_send_day",
                "monday to sunday",
            ),
            (
                NotificationPreferences {
                    minimum_severity: "nonsense".to_string(),
                    ..Default::default()
                },
                "minimum_severity",
                "warning",
            ),
        ];
        for (preferences, expected_field, expected_hint) in cases {
            let (field, reason) = preferences_refusal(&preferences);
            assert_eq!(field, expected_field);
            assert!(
                reason.contains(expected_hint),
                "{field} refusal must say what is allowed, got {reason:?}"
            );
        }
    }

    /// Nothing reaches the database when a value is refused: the mock has no
    /// query results, so any query would fail with a database error instead.
    #[tokio::test]
    async fn update_preferences_refuses_before_touching_the_database() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let service = NotificationPreferencesService::new(Arc::new(db));
        let result = service
            .update_preferences(NotificationPreferences {
                error_threshold: 0,
                ..Default::default()
            })
            .await;
        assert!(
            matches!(
                result,
                Err(NotificationPreferencesError::Validation {
                    field: "error_threshold",
                    ..
                })
            ),
            "got {result:?}"
        );
    }

    #[test]
    fn telegram_config_is_validated() {
        let valid = serde_json::json!({
            "bot_token": "123456789:AAExampleSecretToken",
            "chat_id": "-1001234567890",
            "message_thread_id": 3,
        });
        assert!(validate_provider_config("telegram", &valid).is_ok());

        let bad_chat = serde_json::json!({
            "bot_token": "123456789:AAExampleSecretToken",
            "chat_id": "my group",
        });
        let error = validate_provider_config("telegram", &bad_chat)
            .expect_err("a chat id with spaces cannot be delivered to");
        assert!(error.to_string().contains("chat ID 'my group'"), "{error}");

        let missing_token = serde_json::json!({ "chat_id": "123" });
        let error = validate_provider_config("telegram", &missing_token)
            .expect_err("bot_token is required");
        assert!(error.to_string().contains("bot_token"), "{error}");
    }

    fn email_config(overrides: serde_json::Value) -> serde_json::Value {
        let mut config = serde_json::json!({
            "smtp_host": "smtp.example.com",
            "smtp_port": 587,
            "username": "user",
            "password": "secret",
            "from_address": "alerts@example.com",
            "to_addresses": ["ops@example.com"],
        });
        for (key, value) in overrides.as_object().cloned().unwrap_or_default() {
            config[key] = value;
        }
        config
    }

    fn cloudflare_config(overrides: serde_json::Value) -> serde_json::Value {
        let mut config = serde_json::json!({
            "account_id": "0123456789abcdef",
            "api_token": "token",
            "from_address": "alerts@example.com",
            "to_addresses": ["ops@example.com"],
        });
        for (key, value) in overrides.as_object().cloned().unwrap_or_default() {
            config[key] = value;
        }
        config
    }

    fn invalid_reason(provider_type: &str, config: &serde_json::Value) -> String {
        match validate_provider_config(provider_type, config) {
            Err(NotificationProviderConfigError::Invalid { reason, .. }) => reason,
            other => panic!("{provider_type} config {config} must be refused, got {other:?}"),
        }
    }

    #[test]
    fn email_config_is_validated() {
        assert!(validate_provider_config("email", &email_config(serde_json::json!({}))).is_ok());
        // No credentials (an open relay) and no recipients (delivery falls
        // back to the admins) are both deliverable.
        assert!(validate_provider_config(
            "email",
            &email_config(serde_json::json!({"username": "", "password": "", "to_addresses": []}))
        )
        .is_ok());
        assert!(validate_provider_config(
            "email",
            &email_config(serde_json::json!({"to_addresses": ["Ops Team <ops@example.com>"]}))
        )
        .is_ok());

        for (overrides, expected) in [
            (
                serde_json::json!({"smtp_host": ""}),
                "smtp_host must not be empty",
            ),
            (
                serde_json::json!({"smtp_host": "  "}),
                "smtp_host must not be empty",
            ),
            (
                serde_json::json!({"smtp_host": "smtp://mail.example.com"}),
                "smtp_host",
            ),
            (serde_json::json!({"smtp_port": 0}), "smtp_port"),
            (
                serde_json::json!({"from_address": "no at sign"}),
                "from_address 'no at sign'",
            ),
            (
                serde_json::json!({"from_address": "@@"}),
                "from_address '@@'",
            ),
            (
                serde_json::json!({"to_addresses": ["also bad"]}),
                "to_addresses entry 'also bad'",
            ),
            (
                serde_json::json!({"to_addresses": ["ops@example.com", "x"]}),
                "to_addresses entry 'x'",
            ),
        ] {
            let reason = invalid_reason("email", &email_config(overrides.clone()));
            assert!(
                reason.contains(expected),
                "{overrides} must be refused naming {expected:?}, got {reason:?}"
            );
        }

        let missing_host = serde_json::json!({"smtp_port": 587, "from_address": "a@example.com", "to_addresses": []});
        assert!(invalid_reason("email", &missing_host).contains("smtp_host"));
    }

    #[test]
    fn cloudflare_config_is_validated() {
        assert!(
            validate_provider_config("cloudflare", &cloudflare_config(serde_json::json!({})))
                .is_ok()
        );

        for (overrides, expected) in [
            (
                serde_json::json!({"account_id": ""}),
                "account_id must not be empty",
            ),
            (
                serde_json::json!({"api_token": ""}),
                "api_token must not be empty",
            ),
            (
                serde_json::json!({"from_address": "zzz"}),
                "from_address 'zzz'",
            ),
            (
                serde_json::json!({"to_addresses": []}),
                "at least one valid address",
            ),
            (
                serde_json::json!({"to_addresses": ["nope"]}),
                "to_addresses entry 'nope'",
            ),
        ] {
            let reason = invalid_reason("cloudflare", &cloudflare_config(overrides.clone()));
            assert!(
                reason.contains(expected),
                "{overrides} must be refused naming {expected:?}, got {reason:?}"
            );
        }
    }

    #[test]
    fn unknown_provider_types_are_refused() {
        for provider_type in ["bogus", "custom", "", "Email"] {
            let reason = invalid_reason(provider_type, &serde_json::json!({}));
            assert!(
                reason.contains("not a supported provider type") && reason.contains("webhook"),
                "{provider_type:?} must be refused with the supported types, got {reason:?}"
            );
        }
    }

    #[test]
    fn slack_and_webhook_configs_are_checked_like_delivery_checks_them() {
        let slack = |url: &str| serde_json::json!({"webhook_url": url, "channel": null});
        assert!(validate_provider_config(
            "slack",
            &slack("https://hooks.slack.com/services/T000/B000/XXXX")
        )
        .is_ok());
        let error = validate_provider_config("slack", &slack("https://example.com/not-slack"))
            .expect_err("only Slack's incoming-webhook host can deliver");
        assert!(error.to_string().contains(SLACK_WEBHOOK_PREFIX), "{error}");
        assert!(!error.to_string().contains("not-slack"), "{error}");

        let webhook = |extra: serde_json::Value| {
            let mut config = serde_json::json!({"url": "https://hooks.example.com/n"});
            for (key, value) in extra.as_object().cloned().unwrap_or_default() {
                config[key] = value;
            }
            config
        };
        assert!(validate_provider_config("webhook", &webhook(serde_json::json!({}))).is_ok());
        for timeout in [MIN_WEBHOOK_TIMEOUT_SECS, MAX_WEBHOOK_TIMEOUT_SECS] {
            assert!(validate_provider_config(
                "webhook",
                &webhook(serde_json::json!({"timeout_secs": timeout}))
            )
            .is_ok());
        }
        for timeout in [0, MAX_WEBHOOK_TIMEOUT_SECS + 1, 999_999] {
            let error = validate_provider_config(
                "webhook",
                &webhook(serde_json::json!({"timeout_secs": timeout})),
            )
            .expect_err("the timeout is bounded");
            assert!(error.to_string().contains("between 1 and 120"), "{error}");
        }
        let error =
            validate_provider_config("webhook", &webhook(serde_json::json!({"method": "DELETE"})))
                .expect_err("only POST, PUT and PATCH deliver");
        assert!(error.to_string().contains("DELETE"), "{error}");
        assert!(
            validate_provider_config("webhook", &webhook(serde_json::json!({"method": "patch"})))
                .is_ok(),
            "delivery upper-cases the method"
        );
        for url in [
            "http://127.0.0.1:9/",
            "http://localhost/x",
            "http://10.0.0.5/x",
            "ftp://hooks.example.com/",
        ] {
            let error = validate_provider_config("webhook", &serde_json::json!({"url": url}))
                .expect_err("delivery would refuse this URL");
            assert!(error.to_string().contains("not allowed"), "{url}: {error}");
        }
    }

    #[test]
    fn a_blank_provider_name_is_refused() {
        assert!(validate_provider_name("ops").is_ok());
        for name in ["", " ", "\t\n"] {
            assert!(matches!(
                validate_provider_name(name),
                Err(NotificationProviderConfigError::BlankName)
            ));
        }
    }

    #[tokio::test]
    async fn a_webhook_host_resolving_to_a_blocked_address_is_refused_but_an_unresolved_one_is_not()
    {
        // `localhost` resolves through the hosts file, without a network.
        let error = validate_provider_destination(
            "webhook",
            &serde_json::json!({"url": "https://localhost/hook"}),
        )
        .await
        .expect_err("a name resolving to loopback cannot be delivered to");
        assert!(error.to_string().contains("https://localhost"), "{error}");

        // `.invalid` never resolves (RFC 6761): accepted now, checked again
        // at every delivery.
        validate_provider_destination(
            "webhook",
            &serde_json::json!({"url": "https://unresolvable.invalid/x"}),
        )
        .await
        .expect("a name that does not resolve yet is not refused");
        validate_provider_destination("slack", &serde_json::json!({}))
            .await
            .expect("only webhook URLs are resolved");
    }

    /// A name server that never answers does not keep a provider from being
    /// saved: like a name that does not resolve yet, it is checked again at
    /// every delivery.
    #[test]
    fn a_webhook_host_is_looked_up_for_a_limited_time() {
        // The only blocking thread, where lookups run, is kept busy.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, released) = std::sync::mpsc::channel::<()>();
        runtime.spawn_blocking(move || released.recv());

        let checked = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                validate_provider_destination_within(
                    "webhook",
                    &serde_json::json!({"url": "https://hooks.example.invalid/x"}),
                    std::time::Duration::from_millis(50),
                ),
            )
            .await
        });
        drop(release);

        checked
            .expect("the lookup is given up")
            .expect("a host that could not be looked up in time is not refused");
    }

    /// An update to a host whose lookup found this server is refused before
    /// anything is written, and only for a webhook: another type's update
    /// answers as if it had no `url`.
    #[tokio::test]
    async fn an_update_refuses_a_webhook_host_that_resolves_to_this_server() {
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-update-destination-test",
        ));
        let stored = |provider_type: &str| notification_providers::Model {
            id: 9,
            name: "Hook".to_string(),
            provider_type: provider_type.to_string(),
            config: encryption
                .encrypt_string(r#"{"url": "https://hooks.example.com/x"}"#)
                .unwrap(),
            enabled: true,
            use_for_account_email: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([[stored("webhook")], [stored("slack")]])
            .into_connection();
        let service = NotificationService::new(Arc::new(db), encryption.clone());
        let update_to = |url: &str| UpdateProviderRequest {
            name: None,
            config: Some(serde_json::json!({ "url": url })),
            enabled: None,
            use_for_account_email: None,
        };
        let found_this_server = async || {
            update_to("https://localhost/x")
                .check_destination()
                .await
                .destination
                .expect_err("localhost resolves to this server")
        };
        // Nothing in the URL itself is wrong, as with a public name that
        // points here: only the lookup can refuse it. (`localhost` would be
        // refused by its name.)
        let found_here = CheckedProviderUpdate {
            update: update_to("https://hooks.example.com/x"),
            destination: Err(found_this_server().await),
        };
        let found_here_too = CheckedProviderUpdate {
            update: update_to("https://hooks.example.com/x"),
            destination: Err(found_this_server().await),
        };

        let error = service
            .update_provider(9, found_here)
            .await
            .expect_err("a host resolving to loopback cannot be delivered to");
        assert!(
            matches!(error, NotificationError::InvalidProviderConfig(_)),
            "{error}"
        );
        assert!(error.to_string().contains("https://localhost"), "{error}");

        let error = service
            .update_provider_of_type(
                9,
                "webhook",
                found_here_too,
                &ProviderChangeApproval::EveryProject,
            )
            .await
            .expect_err("the stored provider is a Slack one");
        assert!(
            matches!(error, NotificationError::ProviderTypeMismatch { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn telegram_update_refuses_a_provider_of_another_type() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-telegram-type-guard-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);

        let slack = service
            .add_provider(
                "Team Slack".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/T0/B0/x",
                    "channel": null,
                }),
                true,
            )
            .await
            .expect("a Slack provider should be created");

        let error = service
            .update_provider_of_type(
                slack.id,
                TELEGRAM_PROVIDER_TYPE,
                UpdateProviderRequest {
                    name: Some("Hijacked".to_string()),
                    config: Some(serde_json::json!({
                        "bot_token": "123456789:AAExampleSecretToken",
                        "chat_id": "-1001234567890",
                    })),
                    enabled: None,
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
                &ProviderChangeApproval::EveryProject,
            )
            .await
            .expect_err("a Telegram update must not land on a Slack provider");
        match &error {
            NotificationError::ProviderTypeMismatch {
                provider_id,
                expected,
                actual,
            } => {
                assert_eq!(*provider_id, slack.id);
                assert_eq!(*expected, "telegram");
                assert_eq!(actual, "slack");
            }
            other => panic!("expected a type mismatch, got {other}"),
        }

        // Nothing was written: name, type and Slack config are untouched.
        let unchanged = service.get_provider(slack.id).await.unwrap().unwrap();
        assert_eq!(unchanged.name, "Team Slack");
        assert_eq!(unchanged.provider_type, "slack");
        let stored = service
            .decrypt_provider_config_raw(Some(unchanged.id), &unchanged.config)
            .unwrap();
        assert_eq!(
            stored["webhook_url"],
            "https://hooks.slack.com/services/T0/B0/x"
        );
        assert!(stored.get("bot_token").is_none());

        // An unknown ID is still "no such provider" (404), not a type error.
        let unknown = service
            .update_provider_of_type(
                i32::MAX,
                TELEGRAM_PROVIDER_TYPE,
                UpdateProviderRequest {
                    name: Some("Nobody".to_string()),
                    config: None,
                    enabled: None,
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
                &ProviderChangeApproval::EveryProject,
            )
            .await
            .expect("a missing provider is not an error");
        assert!(unknown.is_none());
    }

    #[tokio::test]
    async fn telegram_provider_lifecycle_validates_and_preserves_masked_token() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-telegram-lifecycle-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);

        // A malformed token is refused before anything is stored.
        let refused = service
            .add_provider(
                "Broken Telegram".to_string(),
                "telegram".to_string(),
                serde_json::json!({ "bot_token": "not-a-token", "chat_id": "123" }),
                true,
            )
            .await
            .expect_err("a malformed bot token must be refused");
        assert!(
            matches!(
                refused,
                NotificationProviderCreateError::InvalidConfig { .. }
            ),
            "{refused}"
        );
        assert!(!refused.to_string().contains("not-a-token"), "{refused}");
        assert!(service.list_providers().await.unwrap().is_empty());

        let provider = service
            .add_provider(
                "Phone alerts".to_string(),
                "telegram".to_string(),
                serde_json::json!({
                    "bot_token": "123456789:AAExampleSecretToken",
                    "chat_id": "-1001234567890",
                    "message_thread_id": null,
                }),
                true,
            )
            .await
            .expect("a valid Telegram provider should be created");
        let masked = service.decrypt_provider_config(&provider.config).unwrap();
        assert_eq!(masked["bot_token"], "***");
        assert_eq!(masked["chat_id"], "-1001234567890");

        // Editing the chat while sending back the masked token keeps the
        // stored token, and the merged result is what gets validated.
        let updated = service
            .update_provider(
                provider.id,
                UpdateProviderRequest {
                    name: None,
                    config: Some(serde_json::json!({
                        "bot_token": "***",
                        "chat_id": "@ops_channel",
                        "message_thread_id": 12,
                    })),
                    enabled: None,
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
            )
            .await
            .expect("an update with the masked token should succeed")
            .expect("provider should exist");
        let stored = service
            .decrypt_provider_config_raw(Some(updated.id), &updated.config)
            .unwrap();
        assert_eq!(stored["bot_token"], "123456789:AAExampleSecretToken");
        assert_eq!(stored["chat_id"], "@ops_channel");
        assert_eq!(stored["message_thread_id"], 12);

        let error = service
            .update_provider(
                provider.id,
                UpdateProviderRequest {
                    name: None,
                    config: Some(serde_json::json!({
                        "bot_token": "***",
                        "chat_id": "not a chat",
                    })),
                    enabled: None,
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
            )
            .await
            .expect_err("an invalid chat id must be refused on update");
        assert!(
            matches!(error, NotificationError::InvalidProviderConfig(_)),
            "{error}"
        );
        let unchanged = service.get_provider(provider.id).await.unwrap().unwrap();
        let stored = service
            .decrypt_provider_config_raw(Some(unchanged.id), &unchanged.config)
            .unwrap();
        assert_eq!(stored["chat_id"], "@ops_channel");
    }

    #[tokio::test]
    async fn provider_rename_and_delete_keep_the_catch_all_route_in_sync() {
        let test_db = test_database_or_skip!();
        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-provider-lifecycle-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let routing = NotificationRoutingService::new(test_db.connection_arc());

        let provider = service
            .add_provider(
                "Slack team alerts".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/TEST/TEST/TEST",
                    "channel": "#alerts"
                }),
                true,
            )
            .await
            .expect("provider and its catch-all route should be created");

        // Renaming the provider must rename its catch-all route to match,
        // not leave the route showing the provider's old name.
        service
            .update_provider(
                provider.id,
                UpdateProviderRequest {
                    name: Some("Slack team alerts (renamed)".to_string()),
                    config: None,
                    enabled: None,
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
            )
            .await
            .expect("provider rename should succeed")
            .expect("renamed provider should still exist");
        let routes_after_rename = routing
            .list(1, 20)
            .await
            .expect("routes should list after rename");
        assert_eq!(routes_after_rename.total, 1);
        assert_eq!(
            routes_after_rename.items[0].name,
            NotificationRoutingService::catch_all_route_name(
                provider.id,
                "Slack team alerts (renamed)"
            ),
            "the catch-all route's name must track the provider rename"
        );

        // An unrelated update (no name change) must not touch the route.
        service
            .update_provider(
                provider.id,
                UpdateProviderRequest {
                    name: None,
                    config: None,
                    enabled: Some(false),
                    use_for_account_email: None,
                }
                .check_destination()
                .await,
            )
            .await
            .expect("disabling the provider should succeed")
            .expect("provider should still exist");
        let routes_after_unrelated_update = routing
            .list(1, 20)
            .await
            .expect("routes should list after an unrelated update");
        assert_eq!(
            routes_after_unrelated_update.items[0].name, routes_after_rename.items[0].name,
            "a config/enabled-only update must not rename the catch-all route"
        );

        // Deleting the provider must remove its catch-all route too — no
        // orphaned, permanently-empty route left behind.
        let deleted = service
            .delete_provider(provider.id)
            .await
            .expect("provider delete should succeed");
        assert!(deleted);
        let routes_after_delete = routing
            .list(1, 20)
            .await
            .expect("routes should list after delete");
        assert_eq!(
            routes_after_delete.total, 0,
            "the catch-all route must be cascade-deleted with its provider"
        );

        test_db
            .cleanup_all_tables()
            .await
            .expect("notification provider lifecycle test data should clean up");
    }

    #[tokio::test]
    async fn add_provider_rolls_back_when_catch_all_route_creation_fails() {
        let test_db = test_database_or_skip!();
        let now = Utc::now();
        temps_entities::notification_routes::ActiveModel {
            name: Set(NotificationRoutingService::catch_all_route_name(
                1,
                "Slack team alerts",
            )),
            enabled: Set(true),
            min_severity: Set("debug".to_string()),
            max_severity: Set("emergency".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(test_db.db.as_ref())
        .await
        .expect("conflicting route should be seeded");

        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-provider-route-rollback-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let error = service
            .add_provider(
                "Slack team alerts".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/TEST/TEST/TEST",
                    "channel": "#alerts"
                }),
                true,
            )
            .await
            .expect_err("route name conflict should fail provider creation");
        assert!(matches!(
            error,
            NotificationProviderCreateError::CatchAllRoute { provider_id: 1, .. }
        ));

        assert_eq!(
            notification_providers::Entity::find()
                .count(test_db.db.as_ref())
                .await
                .expect("provider count should be readable"),
            0,
            "provider insert must roll back when its route cannot be created"
        );

        test_db
            .cleanup_all_tables()
            .await
            .expect("notification rollback test data should clean up");
    }

    #[tokio::test]
    async fn add_provider_rolls_back_provider_and_route_when_assignment_fails() {
        let mut test_db = test_database_or_skip!();
        test_db
            .execute_sql(
                r#"
CREATE FUNCTION reject_notification_route_assignment()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    RAISE EXCEPTION 'forced assignment failure';
END;
$$
"#,
            )
            .await
            .expect("assignment rejection function should create");
        test_db
            .execute_sql(
                r#"
CREATE TRIGGER reject_notification_route_assignment
BEFORE INSERT ON notification_route_providers
FOR EACH ROW EXECUTE FUNCTION reject_notification_route_assignment()
"#,
            )
            .await
            .expect("assignment rejection trigger should create");

        let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-provider-assignment-rollback-test",
        ));
        let service = NotificationService::new(test_db.connection_arc(), encryption_service);
        let error = service
            .add_provider(
                "Slack team alerts".to_string(),
                "slack".to_string(),
                serde_json::json!({
                    "webhook_url": "https://hooks.slack.com/services/TEST/TEST/TEST",
                    "channel": "#alerts"
                }),
                true,
            )
            .await
            .expect_err("assignment failure should abort provider creation");
        assert!(matches!(
            error,
            NotificationProviderCreateError::CatchAllRoute { provider_id: 1, .. }
        ));
        assert_eq!(
            notification_providers::Entity::find()
                .count(test_db.db.as_ref())
                .await
                .expect("provider count should be readable"),
            0
        );
        assert_eq!(
            temps_entities::notification_routes::Entity::find()
                .count(test_db.db.as_ref())
                .await
                .expect("route count should be readable"),
            0,
            "route insert must roll back with its provider when assignment fails"
        );

        test_db.cleanup().await;
    }

    #[test]
    fn human_visible_metadata_hides_underscore_prefixed_keys() {
        let metadata: std::collections::HashMap<String, String> =
            [("_chart_svg".to_string(), "<svg/>".to_string())]
                .into_iter()
                .collect();

        assert!(!is_human_visible_metadata_key("_chart_svg", &metadata));
    }

    #[test]
    fn human_visible_metadata_hides_id_when_name_twin_present() {
        let metadata: std::collections::HashMap<String, String> = [
            ("project_id".to_string(), "19".to_string()),
            ("project_name".to_string(), "my-app".to_string()),
        ]
        .into_iter()
        .collect();

        assert!(!is_human_visible_metadata_key("project_id", &metadata));
        assert!(is_human_visible_metadata_key("project_name", &metadata));
    }

    #[test]
    fn human_visible_metadata_hides_id_when_slug_twin_present() {
        let metadata: std::collections::HashMap<String, String> = [
            ("deployment_id".to_string(), "10".to_string()),
            ("deployment_slug".to_string(), "deploy-10".to_string()),
        ]
        .into_iter()
        .collect();

        assert!(!is_human_visible_metadata_key("deployment_id", &metadata));
        assert!(is_human_visible_metadata_key("deployment_slug", &metadata));
    }

    #[test]
    fn human_visible_metadata_keeps_id_without_readable_twin() {
        // `scan_id` has no name/slug counterpart, so it must stay visible —
        // it's the only identifier a human has for correlating the alert.
        let metadata: std::collections::HashMap<String, String> =
            [("scan_id".to_string(), "42".to_string())]
                .into_iter()
                .collect();

        assert!(is_human_visible_metadata_key("scan_id", &metadata));
    }

    #[test]
    fn metadata_label_title_cases_words() {
        assert_eq!(metadata_label("project_slug"), "Project Slug");
        assert_eq!(metadata_label("branch"), "Branch");
    }

    #[test]
    fn slack_visible_metadata_drops_every_id_key() {
        let notification = Notification {
            id: "test-outage".to_string(),
            title: "Monitor is down".to_string(),
            message: "Monitor 'prod' is down".to_string(),
            notification_type: NotificationType::Error,
            priority: NotificationPriority::High,
            severity: None,
            timestamp: Utc::now(),
            metadata: vec![
                ("monitor_id".to_string(), "22".to_string()),
                ("monitor_name".to_string(), "production Monitor".to_string()),
                ("project_id".to_string(), "19".to_string()),
                ("project_slug".to_string(), "my-app".to_string()),
                ("incident_id".to_string(), "5".to_string()),
                ("_chart_svg".to_string(), "<svg/>".to_string()),
            ]
            .into_iter()
            .collect(),
            bypass_throttling: false,
            ..Default::default()
        };

        let visible_keys: std::collections::HashSet<&str> = notification
            .metadata
            .iter()
            .filter(|(k, _)| is_slack_visible_metadata_key(k, &notification.metadata))
            .map(|(k, _)| k.as_str())
            .collect();

        assert_eq!(
            visible_keys,
            ["monitor_name", "project_slug"].into_iter().collect()
        );
    }

    #[tokio::test]
    async fn test_slack_send_shows_project_slug_instead_of_ids() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let provider = SlackProvider {
            webhook_url: server.uri(),
            channel: None,
        };

        // Same metadata shape an HTTP/expiry check alert sends.
        let notification = Notification::new(
            "Expiry check 'Example endpoint' failed",
            "Certificate 'svc.example.test' expired.",
        )
        .with_metadata("project_id", "2")
        .with_metadata("project_slug", "checkout-api")
        .with_metadata("http_check_id", "72");

        provider
            .send_with_client(&reqwest::Client::new(), &notification)
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        let fields = body["attachments"][0]["fields"].as_array().unwrap();
        assert_eq!(fields.len(), 1, "only the project slug is shown: {body}");
        assert_eq!(fields[0]["title"], "Project Slug");
        assert_eq!(fields[0]["value"], "checkout-api");
    }

    #[test]
    fn human_visible_metadata_omits_ids_with_readable_twins_but_keeps_others() {
        let notification = Notification {
            id: "test-outage".to_string(),
            title: "Monitor is down".to_string(),
            message: "Monitor 'prod' is down".to_string(),
            notification_type: NotificationType::Error,
            priority: NotificationPriority::High,
            severity: None,
            timestamp: Utc::now(),
            metadata: vec![
                ("monitor_id".to_string(), "22".to_string()),
                ("monitor_name".to_string(), "production Monitor".to_string()),
                ("project_id".to_string(), "19".to_string()),
                ("project_slug".to_string(), "my-app".to_string()),
                ("incident_id".to_string(), "5".to_string()),
            ]
            .into_iter()
            .collect(),
            bypass_throttling: false,
            ..Default::default()
        };

        let visible_keys: std::collections::HashSet<&str> = notification
            .metadata
            .iter()
            .filter(|(k, _)| is_human_visible_metadata_key(k, &notification.metadata))
            .map(|(k, _)| k.as_str())
            .collect();

        assert!(!visible_keys.contains("monitor_id"));
        assert!(!visible_keys.contains("project_id"));
        assert!(visible_keys.contains("monitor_name"));
        assert!(visible_keys.contains("project_slug"));
        // No readable twin exists for incident_id, so it must remain visible.
        assert!(visible_keys.contains("incident_id"));
    }
}

#[cfg(test)]
mod typed_error_tests {
    use super::*;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase, MockExecResult};
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    fn encryption() -> Arc<temps_core::EncryptionService> {
        Arc::new(temps_core::EncryptionService::new_from_password(
            "notification-typed-error-test",
        ))
    }

    fn service(db: MockDatabase) -> NotificationService {
        NotificationService::new(Arc::new(db.into_connection()), encryption())
    }

    fn empty_db() -> Arc<DatabaseConnection> {
        Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
    }

    fn provider_row(provider_type: &str, config: &str) -> notification_providers::Model {
        notification_providers::Model {
            id: 7,
            name: "Primary".to_string(),
            provider_type: provider_type.to_string(),
            config: encryption()
                .encrypt_string(config)
                .expect("the test config encrypts"),
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            use_for_account_email: false,
        }
    }

    fn webhook(url: &str, method: &str) -> WebhookProvider {
        WebhookProvider {
            url: url.to_string(),
            method: method.to_string(),
            headers: Default::default(),
            timeout_secs: 5,
        }
    }

    #[tokio::test]
    async fn a_refused_webhook_url_is_reported_by_host_only() {
        let mut provider = webhook(
            "https://user:hunter2@127.0.0.1/hooks/SECRETPATH?token=SECRETQUERY",
            "POST",
        );
        let error = provider
            .initialize(empty_db())
            .await
            .expect_err("loopback must be refused");

        assert!(
            matches!(
                &error,
                NotificationError::Webhook(WebhookDeliveryError::InvalidUrl { url, .. })
                    if url == "https://127.0.0.1"
            ),
            "{error:?}"
        );
        let message = error.to_string();
        for secret in ["hunter2", "SECRETPATH", "SECRETQUERY"] {
            assert!(!message.contains(secret), "{message}");
        }
    }

    #[tokio::test]
    async fn an_invalid_webhook_method_is_named() {
        let mut provider = webhook("https://93.184.216.34/hook", "GET");
        let error = provider
            .initialize(empty_db())
            .await
            .expect_err("GET is not a delivery method");
        assert!(matches!(
            &error,
            NotificationError::InvalidWebhookMethod { method } if method == "GET"
        ));
        assert_eq!(
            error.to_string(),
            "Invalid HTTP method: GET. Must be POST, PUT, or PATCH"
        );
    }

    #[tokio::test]
    async fn a_failed_webhook_request_hides_the_url() {
        // Port 9 on loopback refuses the connection, so reqwest attaches the URL.
        let source = reqwest::Client::new()
            .post("http://127.0.0.1:9/hooks/SECRETPATH")
            .send()
            .await
            .expect_err("nothing listens on the discard port");
        assert!(source.to_string().contains("SECRETPATH"));

        let error = webhook_request_error(
            "Webhook request failed",
            webhook_url_display("http://127.0.0.1:9/hooks/SECRETPATH"),
            HttpLimits::default(),
            source,
        );
        let message = error.to_string();
        assert!(!message.contains("SECRETPATH"), "{message}");
        assert!(
            message.starts_with("Webhook request failed for webhook 'http://127.0.0.1:9'"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn preference_failures_name_the_operation() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection lost".to_string())])
                .into_connection(),
        );
        let error = NotificationPreferencesService::new(db)
            .get_preferences()
            .await
            .expect_err("the query fails");
        assert_eq!(
            error.to_string(),
            "Failed to load notification preferences: Custom Error: connection lost"
        );

        let row = notification_preferences::Model {
            id: 1,
            preferences: "not json".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[row]])
                .into_connection(),
        );
        let error = NotificationPreferencesService::new(db)
            .get_preferences()
            .await
            .expect_err("the stored value is not JSON");
        assert!(matches!(
            error,
            NotificationPreferencesError::Serialization {
                operation: "deserialize",
                ..
            }
        ));
    }

    #[test]
    fn a_non_slack_url_keeps_its_message() {
        assert_eq!(
            NotificationError::InvalidSlackWebhook.to_string(),
            "Invalid Slack webhook URL"
        );
    }

    #[tokio::test]
    async fn a_rejected_cloudflare_send_carries_recipient_and_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&server)
            .await;
        let provider = CloudflareProvider {
            account_id: "account".to_string(),
            api_token: "SECRETTOKEN".to_string(),
            from_address: "alerts@example.com".to_string(),
            from_name: None,
            to_addresses: vec!["ops@example.com".to_string()],
            api_base: Some(server.uri()),
        };

        let error = provider
            .send(&Notification::new("Alert", "Something broke"))
            .await
            .expect_err("every recipient failed");

        assert!(
            matches!(
                &error,
                NotificationError::CloudflareRejected { to, status: 403, body, .. }
                    if to == "ops@example.com" && body == "forbidden"
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains("SECRETTOKEN"));
    }

    #[tokio::test]
    async fn testing_a_missing_provider_names_its_id() {
        let service = service(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<notification_providers::Model>::new()]),
        );
        let error = service
            .test_provider(9)
            .await
            .expect_err("provider 9 does not exist");
        assert!(matches!(
            error,
            NotificationError::ProviderNotFound { provider_id: 9 }
        ));
        assert_eq!(
            error.to_string(),
            "Notification provider with ID 9 not found"
        );
    }

    #[tokio::test]
    async fn a_stored_config_that_does_not_parse_is_not_quoted() {
        let row = provider_row(
            "webhook",
            r#"{"url":12,"secret":"hunter2","method":"hunter2"}"#,
        );
        let service = service(MockDatabase::new(DatabaseBackend::Postgres));
        let error = match service.load_provider(&row).await {
            Err(error) => error,
            Ok(_) => panic!("a numeric URL must not load"),
        };
        assert!(
            matches!(
                &error,
                NotificationError::ConfigParse {
                    provider_id: Some(7),
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }

    #[tokio::test]
    async fn an_unknown_provider_type_names_the_type() {
        let row = provider_row("carrier-pigeon", "{}");
        let service = service(MockDatabase::new(DatabaseBackend::Postgres));
        let error = match service.load_provider(&row).await {
            Err(error) => error,
            Ok(_) => panic!("the type is not supported"),
        };
        assert!(matches!(
            &error,
            NotificationError::UnsupportedProviderType { provider_id: 7, provider_type }
                if provider_type == "carrier-pigeon"
        ));
    }

    #[test]
    fn an_undecryptable_config_is_a_decryption_error() {
        let service = service(MockDatabase::new(DatabaseBackend::Postgres));
        let error = service
            .decrypt_provider_config("not-encrypted")
            .expect_err("the value is not ciphertext");
        assert!(matches!(
            error,
            NotificationError::ConfigDecryption {
                provider_id: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn database_failures_name_the_operation_and_provider() {
        let failing = || {
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection lost".to_string())])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                }])
        };

        let listed = service(failing())
            .list_providers()
            .await
            .expect_err("the query fails");
        assert_eq!(
            listed.to_string(),
            "Failed to list notification providers: Custom Error: connection lost"
        );

        let deleted = service(failing())
            .delete_provider(7)
            .await
            .expect_err("the query fails");
        assert!(matches!(
            deleted,
            NotificationError::ProviderDatabase { provider_id: 7, .. }
        ));
    }
}
