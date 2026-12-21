// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Prefix of a destination key meaning every destination a notification at
/// that severity reaches (`severity:critical`).
pub const SEVERITY_DESTINATION: &str = "severity:";

/// The destination key for every destination of `severity`.
pub fn severity_destination(severity: &str) -> String {
    format!("{SEVERITY_DESTINATION}{severity}")
}

/// Orders severity names least severe first; unknown ones last.
fn severity_rank(severity: &str) -> u8 {
    match severity {
        "debug" => 0,
        "info" => 1,
        "warning" => 2,
        "error" => 3,
        "critical" => 4,
        "emergency" => 5,
        _ => 6,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailMessage {
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html_body: Option<String>,
    pub from: Option<String>,
    pub reply_to: Option<String>,
}

/// What became of a [`NotificationService::send_notification_tracked`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackedDelivery {
    /// These destinations accepted it (never empty). Each is a key
    /// [`NotificationService::send_notification_to`] takes.
    Accepted(Vec<String>),
    /// Held back by the backoff of an earlier notification, which allows
    /// the next one at `until`.
    Throttled { until: DateTime<Utc> },
    /// No destination accepted it: none is configured, or every one refused.
    Undelivered,
}

#[async_trait]
pub trait NotificationService: Send + Sync {
    async fn send_email(&self, message: EmailMessage) -> Result<(), NotificationError>;
    async fn send_notification(
        &self,
        notification: NotificationData,
    ) -> Result<(), NotificationError>;
    async fn is_configured(&self) -> Result<bool, NotificationError>;

    /// [`send_notification`](Self::send_notification) for a caller that
    /// sends again until somebody received it: `Ok(false)` when this call
    /// reached no destination, because none accepted it or it was
    /// throttled. A throttled one counts as not received, since the send it
    /// was folded into may itself have reached nobody.
    ///
    /// Default impl reports every successful send as received.
    async fn send_notification_confirmed(
        &self,
        notification: NotificationData,
    ) -> Result<bool, NotificationError> {
        self.send_notification(notification).await.map(|()| true)
    }

    /// Send `notification` once to every destination that a notification at
    /// any of `severities` would reach, and to no other, so a destination on
    /// a route covering several of them hears it once. Its own `severity`
    /// only decides how it renders. Used for a recovery that must reach
    /// every route its failure was announced on (an alarm raised from
    /// `warning` to `critical` while open) without itself reading as a
    /// critical event.
    ///
    /// Default impl, for a service that cannot resolve destinations: one
    /// send per severity, carrying that severity, which may repeat at a
    /// destination but misses none.
    async fn send_notification_routed_at(
        &self,
        notification: NotificationData,
        severities: &[String],
    ) -> Result<(), NotificationError> {
        if severities.is_empty() {
            return self.send_notification(notification).await;
        }
        for severity in severities {
            self.send_notification(NotificationData {
                severity: Some(severity.clone()),
                ..notification.clone()
            })
            .await?;
        }
        Ok(())
    }

    /// [`send_notification`](Self::send_notification) for a caller that
    /// sends again until somebody accepted it, and that later follows up (a
    /// recovery) with exactly the destinations that did: see
    /// [`TrackedDelivery`].
    ///
    /// A send nobody accepted leaves nothing behind that would throttle the
    /// next attempt. `counted` says an earlier attempt for the same
    /// occurrence was throttled, and so is already in the backoff's count:
    /// it is not counted twice.
    ///
    /// Default impl, for a service that cannot tell destinations apart:
    /// a delivered notification names every destination of its severity
    /// ([`severity_destination`]).
    async fn send_notification_tracked(
        &self,
        notification: NotificationData,
        _counted: bool,
    ) -> Result<TrackedDelivery, NotificationError> {
        let severity = notification.routing_severity().to_string();
        Ok(if self.send_notification_confirmed(notification).await? {
            TrackedDelivery::Accepted(vec![severity_destination(&severity)])
        } else {
            TrackedDelivery::Undelivered
        })
    }

    /// Send `notification` once to each of `destinations`, as named by
    /// [`send_notification_tracked`](Self::send_notification_tracked), and to
    /// no other. A destination since removed or disabled is skipped. It is
    /// throttled and counted under `batch_key` rather than its title, so a
    /// caller sending one per incident (a recovery keyed by its alarm) is
    /// neither held back nor counted against an earlier incident's.
    ///
    /// Default impl, for a service that cannot tell destinations apart: it
    /// routes at the severities named by [`severity_destination`] keys, and
    /// sends as [`send_notification`](Self::send_notification) when there are
    /// none.
    async fn send_notification_to(
        &self,
        notification: NotificationData,
        destinations: &[String],
        _batch_key: &str,
    ) -> Result<(), NotificationError> {
        let mut severities: Vec<String> = destinations
            .iter()
            .filter_map(|destination| destination.strip_prefix(SEVERITY_DESTINATION))
            .map(str::to_string)
            .collect();
        severities.sort_by_key(|severity| severity_rank(severity));
        severities.dedup();
        if severities.is_empty() {
            return self.send_notification(notification).await;
        }
        self.send_notification_routed_at(notification, &severities)
            .await
    }

    /// Send a one-to-one transactional email to the exact recipients in
    /// `message.to`.
    ///
    /// Unlike [`send_email`], which routes through the alerting pipeline
    /// (fan-out to every enabled provider — Slack/webhook/email — and
    /// delivery to the admin alert list, with batching/throttling), this
    /// path is for per-user mail like password resets and email
    /// verification. It MUST:
    ///   - use email providers only (never Slack/webhook),
    ///   - deliver to `message.to` (the requesting user), not the
    ///     configured alert recipients or admins,
    ///   - bypass notification throttling.
    ///
    /// The `from`/`from_name` come from the email provider's own config
    /// unless `message.from` overrides them.
    ///
    /// Default impl errors as unavailable so a misconfigured service fails
    /// loudly rather than silently leaking a reset link to an alert channel.
    async fn send_transactional_email(
        &self,
        _message: EmailMessage,
    ) -> Result<(), NotificationError> {
        Err(NotificationError::ServiceUnavailable(
            "Transactional email is not supported by this notification service".to_string(),
        ))
    }

    /// Whether an enabled **email** provider exists specifically.
    ///
    /// [`is_configured`] returns true if *any* notification provider is
    /// enabled (including a Slack-only setup), which is the wrong gate for
    /// features that genuinely require email delivery (password reset,
    /// verification). Default impl conservatively returns
    /// false so callers don't advertise email-only features without a real
    /// email provider.
    async fn is_email_provider_configured(&self) -> Result<bool, NotificationError> {
        Ok(false)
    }

    /// How many destinations a notification at `severity` (e.g. `"critical"`)
    /// would reach *right now*: enabled providers on an enabled route whose
    /// severity range covers it, plus Temps Cloud when it delivers.
    ///
    /// This describes current configuration only; it says nothing about
    /// whether any earlier notification was delivered. `None` means this
    /// service cannot tell, which callers must not present as "zero".
    async fn destination_count(&self, _severity: &str) -> Result<Option<usize>, NotificationError> {
        Ok(None)
    }

    /// Send `notification` under `batch_key` once per episode: when no
    /// episode under that key is open. Returns whether it was sent. An
    /// episode stays open until [`close_episode`](Self::close_episode), so
    /// a condition that persists across many deploys notifies once
    /// (ADR 068 D5: `reachability:<environment_id>`).
    ///
    /// Default impl sends nothing: a service that cannot remember episodes
    /// must not send one per call.
    async fn open_episode(
        &self,
        _batch_key: &str,
        _notification: NotificationData,
    ) -> Result<bool, NotificationError> {
        Ok(false)
    }

    /// The condition behind `batch_key` cleared: the next
    /// [`open_episode`](Self::open_episode) sends again.
    async fn close_episode(&self, _batch_key: &str) -> Result<(), NotificationError> {
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationData {
    pub id: String,
    pub title: String,
    pub message: String,
    pub notification_type: NotificationType,
    pub priority: NotificationPriority,
    pub severity: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub metadata: std::collections::HashMap<String, String>,
    pub bypass_throttling: bool,
}

impl NotificationData {
    /// The severity routes see: its own, or the one its priority implies.
    pub fn routing_severity(&self) -> &str {
        match (&self.severity, &self.priority) {
            (Some(severity), _) => severity,
            (None, NotificationPriority::Low) => "info",
            (None, NotificationPriority::Normal) => "warning",
            (None, NotificationPriority::High) => "error",
            (None, NotificationPriority::Critical) => "critical",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NotificationType {
    Info,
    Warning,
    Error,
    Alert,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NotificationPriority {
    Low,
    Normal,
    High,
    Critical,
}

impl Default for NotificationData {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            title: String::new(),
            message: String::new(),
            notification_type: NotificationType::Info,
            priority: NotificationPriority::Normal,
            severity: None,
            timestamp: chrono::Utc::now(),
            metadata: std::collections::HashMap::new(),
            bypass_throttling: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentFailureData {
    pub service_name: String,
    pub deployment_id: String,
    pub error_message: String,
    pub environment: String,
    pub commit_sha: String,
    pub branch: String,
    pub pipeline_id: Option<String>,
    pub committer_email: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildErrorData {
    pub service_name: String,
    pub build_id: String,
    pub error_message: String,
    pub stage: String,
    pub commit_sha: String,
    pub branch: String,
    pub pipeline_id: Option<String>,
    pub committer_email: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeErrorData {
    pub service_name: String,
    pub error_message: String,
    pub error_type: String,
    pub stack_trace: Option<String>,
    pub container_id: Option<String>,
    pub pod_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SslExpirationData {
    pub domain: String,
    pub days_until_expiry: i32,
    pub issuer: Option<String>,
    pub current_certificate_id: Option<String>,
    pub expiry_date: chrono::DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DnsChangeData {
    pub domain: String,
    pub change_type: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub record_type: String,
    pub detected_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct BackupFailureData {
    pub schedule_id: i32,
    pub schedule_name: String,
    pub backup_type: String,
    pub error: String,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct S3ConnectionIssueData {
    pub service_name: String,
    pub error_message: String,
    pub operation_type: String,
    pub bucket_name: Option<String>,
    pub region: Option<String>,
    pub retry_count: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceDowntimeData {
    pub service_name: String,
    pub duration_seconds: i64,
    pub last_healthy_at: chrono::DateTime<Utc>,
    pub error_message: Option<String>,
    pub affected_endpoints: Vec<String>,
    pub container_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadBalancerIssueData {
    pub service_name: String,
    pub issue_type: String,
    pub error_message: String,
    pub affected_backends: Vec<String>,
    pub health_check_failures: Option<i32>,
    pub last_healthy_at: Option<chrono::DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupSuccessData {
    pub schedule_id: Option<i32>,
    pub schedule_name: Option<String>,
    pub backup_id: String,
    pub backup_type: String,
    pub size_bytes: i32,
    pub s3_location: String,
    pub timestamp: DateTime<Utc>,
    pub external_services: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentDownData {
    pub deployment_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub project_name: String,
    pub environment_name: String,
    pub error_message: String,
    pub detected_at: DateTime<Utc>,
    pub host: String,
    pub port: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronInvocationErrorData {
    pub project_id: i32,
    pub environment_id: i32,
    pub cron_job_id: i32,
    pub cron_job_name: String,
    pub error_message: String,
    pub timestamp: DateTime<Utc>,
    pub schedule: String,
    pub last_successful_run: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotFailureData {
    pub url: String,
    pub error_message: String,
    pub screenshot_service_url: String,
    pub response_status: Option<u16>,
    pub timestamp: DateTime<Utc>,
    pub project_id: Option<i32>,
    pub deployment_id: Option<i32>,
}

#[derive(Debug, thiserror::Error)]
pub enum NotificationError {
    #[error("Failed to send notification: {0}")]
    SendError(String),

    #[error("Invalid recipient: {0}")]
    InvalidRecipient(String),

    #[error("Service unavailable: {0}")]
    ServiceUnavailable(String),

    #[error("Rate limit exceeded")]
    RateLimitExceeded,

    #[error("Configuration error: {0}")]
    ConfigurationError(String),

    #[error("Internal error: {0}")]
    InternalError(String),
}

pub type DynNotificationService = Arc<dyn NotificationService>;
