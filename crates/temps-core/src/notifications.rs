// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailMessage {
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html_body: Option<String>,
    pub from: Option<String>,
    pub reply_to: Option<String>,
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

    /// One attempt at an alert whose sender stored it and sends it again, with
    /// the same [`NotificationData::id`], until it is received. An attempt
    /// repeats nothing: once a destination accepted the alert, every later one
    /// answers [`AlertOutcome::Delivered`] without sending, also after a
    /// restart, and a repeat is neither throttled by the alert's own earlier
    /// attempt nor counted as another occurrence.
    ///
    /// Default impl sends it as an ordinary notification, to every route.
    async fn deliver_alert(
        &self,
        alert: AlertDelivery<'_>,
    ) -> Result<AlertOutcome, NotificationError> {
        self.send_notification_excluding(alert.notification, alert.excluded_provider_kinds)
            .await
            .map(|()| AlertOutcome::Delivered {
                destinations: Vec::new(),
            })
    }

    /// The Temps Cloud account alerts are delivered to now, for
    /// [`AlertDelivery::cloud_account`]. `None` while the instance is not
    /// linked to one.
    fn cloud_account(&self) -> Option<String> {
        None
    }

    /// [`send_notification`](Self::send_notification) without the providers
    /// of the kinds in `excluded_provider_kinds` (a provider's type, such as
    /// `"email"` or `"slack"`), for a sender whose operator turned those
    /// channels off. Every other destination the routes select still gets
    /// it. With no kind excluded this is `send_notification`.
    ///
    /// Default impl refuses to leave a kind out: a service that cannot tell
    /// its providers apart must not send to a channel that was turned off.
    async fn send_notification_excluding(
        &self,
        notification: NotificationData,
        excluded_provider_kinds: &[&str],
    ) -> Result<(), NotificationError> {
        if excluded_provider_kinds.is_empty() {
            return self.send_notification(notification).await;
        }
        Err(NotificationError::ServiceUnavailable(format!(
            "This notification service cannot leave out the {} provider(s), so '{}' was not sent",
            excluded_provider_kinds.join(", "),
            notification.title
        )))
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

    /// Tell the addresses in `message.to`, and nobody else, about a change to
    /// an account. `Ok(false)` when nothing can send email.
    ///
    /// For a message that carries no secret: unlike
    /// [`send_transactional_email`](Self::send_transactional_email), whose
    /// links sign somebody in, it may go through any provider that sends
    /// email, also one that is not an SMTP server.
    ///
    /// Default impl sends it as transactional email.
    async fn send_account_notice(&self, message: EmailMessage) -> Result<bool, NotificationError> {
        if !self.is_email_provider_configured().await? {
            return Ok(false);
        }
        self.send_transactional_email(message).await.map(|()| true)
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

    /// Send an account-security email (password reset, email verification)
    /// to the exact recipients in `message.to`.
    ///
    /// Same delivery rules as
    /// [`send_transactional_email`](Self::send_transactional_email), but only
    /// through the email providers an instance administrator marked for
    /// account emails. Whoever controls the provider can read the message,
    /// and a reset link in it is the account, so there is no fallback to any
    /// other provider: with none marked this returns
    /// [`NotificationError::AccountEmailNotConfigured`] and sends nothing.
    ///
    /// Default impl sends nothing, for the same reason.
    async fn send_account_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Err(NotificationError::AccountEmailNotConfigured)
    }

    /// Whether [`send_account_email`](Self::send_account_email) has a
    /// provider to deliver through: an enabled email provider an
    /// administrator marked for account emails.
    ///
    /// Default impl returns false, so callers do not offer password reset or
    /// email verification without one.
    async fn is_account_email_configured(&self) -> Result<bool, NotificationError> {
        Ok(false)
    }

    /// How many destinations a notification at `severity` (e.g. `"critical"`)
    /// about `scope` would reach *right now*: enabled providers on an enabled
    /// route whose severity range covers it and whose project and source
    /// filters accept `scope`, plus Temps Cloud when it delivers.
    ///
    /// This describes current configuration only; it says nothing about
    /// whether any earlier notification was delivered. `None` means this
    /// service cannot tell, which callers must not present as "zero".
    async fn destination_count(
        &self,
        _severity: &str,
        _scope: &NotificationScope,
    ) -> Result<Option<usize>, NotificationError> {
        Ok(None)
    }

    /// [`destination_count`](Self::destination_count) for several
    /// notifications at once, each a severity and what it is about, answered
    /// in the order given. An implementation that reads routes answers them
    /// all from one read, so the answers agree with each other and the cost
    /// does not grow with the number of cases.
    ///
    /// Default impl asks [`destination_count`](Self::destination_count) once
    /// per case.
    async fn destination_counts(
        &self,
        cases: &[(String, NotificationScope)],
    ) -> Result<Vec<Option<usize>>, NotificationError> {
        let mut counts = Vec::with_capacity(cases.len());
        for (severity, scope) in cases {
            counts.push(self.destination_count(severity, scope).await?);
        }
        Ok(counts)
    }

    /// Whether some notification about `scope`, at any severity, would reach
    /// a destination: [`is_configured`](Self::is_configured) narrowed by the
    /// routes' project and source filters.
    ///
    /// Default impl answers [`is_configured`](Self::is_configured), for a
    /// service without route filters.
    async fn is_configured_for(
        &self,
        _scope: &NotificationScope,
    ) -> Result<bool, NotificationError> {
        self.is_configured().await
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

/// One attempt at an alert; see [`NotificationService::deliver_alert`].
#[derive(Debug, Clone)]
pub struct AlertDelivery<'a> {
    pub notification: NotificationData,
    /// Provider types left out.
    pub excluded_provider_kinds: &'a [&'a str],
    /// Send it only to these destinations, as an earlier
    /// [`AlertOutcome::Delivered`] named them, whatever severity their routes
    /// are for now. One that was disabled or deleted since is left out, and so
    /// is one no route sends this alert's project, environment and source to
    /// any more: it may belong to somebody else by now.
    pub only_destinations: Option<&'a [String]>,
    /// The Temps Cloud account that was linked when what this tells happened,
    /// as [`NotificationService::cloud_account`] named it, `None` when none
    /// was. An account linked since does not get it.
    pub cloud_account: Option<&'a str>,
    /// Whether an [`AlertOutcome::Throttled`] attempt already counted it as
    /// another occurrence of what it repeats.
    pub counted: bool,
}

/// What came of one attempt at an alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertOutcome {
    /// Some destination accepted it, now or in an earlier attempt.
    Delivered {
        /// Those that accepted it. Empty when the service cannot tell.
        destinations: Vec<String>,
    },
    /// No enabled destination is selected for it: nothing was tried.
    NoDestination,
    /// Every destination tried refused it or did not answer.
    Undelivered {
        /// Why, without a destination's address or any secret.
        reason: String,
        /// Every one of them refused it in a way that sending it again does
        /// not change, such as for a credential it does not accept.
        for_good: bool,
    },
    /// Held back as a repeat of a similar one, and counted as another
    /// occurrence of it.
    Throttled {
        until: DateTime<Utc>,
        /// Whether a destination accepted the similar one. One still being
        /// sent may yet reach nobody.
        accepted: bool,
    },
}

/// The metadata key naming the cron monitor a notification is about, set on
/// its failures and their recoveries. Two monitors can share a title (the same
/// slug in two projects), so repeats are only counted within one monitor.
pub const CRON_MONITOR_ID_KEY: &str = "cron_monitor_id";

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
    /// Project the notification is about; `None` for instance-wide ones.
    /// Routes filtered by project match on it.
    pub project_id: Option<i32>,
    /// Environment the notification is about, within `project_id`.
    pub environment_id: Option<i32>,
    /// What raised the notification. Routes filtered by source match on it;
    /// `None` reaches only routes without a source filter.
    pub source: Option<NotificationSource>,
    /// Further sources of a notification that combines several, such as one
    /// recovery for a container's lifecycle and metric alarms. A route
    /// filtered by source receives it when it accepts any of them.
    pub extra_sources: Vec<NotificationSource>,
}

/// The project, environment and source a notification carries, which routes
/// filtered on them match exactly: `None` is "this notification has none",
/// never "unknown".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NotificationScope {
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub source: Option<NotificationSource>,
}

/// What raised a notification, for routes that forward only some kinds.
///
/// A closed set: a new sender picks the closest existing kind, or adds one
/// here and to the `notification_routes.sources` CHECK constraint.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum NotificationSource {
    /// Uptime monitors: outages, degradations and recoveries.
    Uptime,
    /// Scheduled HTTP checks.
    HttpCheck,
    /// Cron jobs and cron check-in monitors.
    CronMonitor,
    /// Error tracking alert rules.
    ErrorTracking,
    /// Metric thresholds: containers, databases, app metrics, experiments.
    MetricAlert,
    /// Deployments and the containers they run.
    Deployment,
    /// The platform itself: TLS, disk, proxy, DNS, nodes, backups.
    Platform,
}

impl NotificationSource {
    pub const ALL: [NotificationSource; 7] = [
        Self::Uptime,
        Self::HttpCheck,
        Self::CronMonitor,
        Self::ErrorTracking,
        Self::MetricAlert,
        Self::Deployment,
        Self::Platform,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Uptime => "uptime",
            Self::HttpCheck => "http_check",
            Self::CronMonitor => "cron_monitor",
            Self::ErrorTracking => "error_tracking",
            Self::MetricAlert => "metric_alert",
            Self::Deployment => "deployment",
            Self::Platform => "platform",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Self::ALL
            .into_iter()
            .find(|source| source.as_str().eq_ignore_ascii_case(value))
    }
}

impl std::fmt::Display for NotificationSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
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
            project_id: None,
            environment_id: None,
            source: None,
            extra_sources: Vec::new(),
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

    /// No enabled email provider is marked for account emails, so password
    /// reset and email verification mail is not sent.
    #[error(
        "No email provider is set for account emails (password reset, email verification): \
         an administrator must turn on \"Use for account emails\" on an enabled email provider \
         in {ACCOUNT_EMAIL_SETUP_PATH}"
    )]
    AccountEmailNotConfigured,
}

/// Console page where an administrator picks the provider for account emails.
pub const ACCOUNT_EMAIL_SETUP_PATH: &str = "/settings/notifications";

pub type DynNotificationService = Arc<dyn NotificationService>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn notification_sources_round_trip_through_their_names() {
        for source in NotificationSource::ALL {
            assert_eq!(NotificationSource::parse(source.as_str()), Some(source));
            assert_eq!(
                serde_json::to_value(source).expect("source should serialize"),
                serde_json::Value::String(source.as_str().to_string())
            );
        }
        assert_eq!(
            NotificationSource::parse(" Error_Tracking "),
            Some(NotificationSource::ErrorTracking)
        );
        assert_eq!(NotificationSource::parse("backup"), None);
    }

    /// A service that only knows how to send to everybody.
    #[derive(Default)]
    struct SendsToEverybody(Mutex<Vec<String>>);

    #[async_trait]
    impl NotificationService for SendsToEverybody {
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_notification(
            &self,
            notification: NotificationData,
        ) -> Result<(), NotificationError> {
            self.0.lock().expect("sent lock").push(notification.title);
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }

    fn notification(title: &str) -> NotificationData {
        NotificationData {
            id: "notification-1".to_string(),
            title: title.to_string(),
            message: String::new(),
            notification_type: NotificationType::Warning,
            priority: NotificationPriority::Normal,
            severity: None,
            timestamp: Utc::now(),
            metadata: Default::default(),
            bypass_throttling: false,
            project_id: None,
            environment_id: None,
            source: None,
            extra_sources: Vec::new(),
        }
    }

    /// A service that cannot leave a provider kind out must not send to it
    /// anyway: the operator turned that channel off.
    #[tokio::test]
    async fn a_service_that_cannot_exclude_a_provider_kind_sends_nothing() {
        let service = SendsToEverybody::default();

        service
            .send_notification_excluding(notification("everybody"), &[])
            .await
            .expect("nothing excluded is an ordinary send");
        let refused = service
            .send_notification_excluding(notification("without slack"), &["slack"])
            .await
            .expect_err("the default cannot exclude");

        assert!(
            matches!(&refused, NotificationError::ServiceUnavailable(reason)
                if reason.contains("slack") && reason.contains("without slack")),
            "{refused}"
        );
        assert_eq!(*service.0.lock().expect("sent lock"), ["everybody"]);
    }
}
