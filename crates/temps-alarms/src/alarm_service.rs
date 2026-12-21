// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Alarm service for creating, resolving, and querying alarms
//!
//! Alarms are scoped to project/environment/deployment and represent
//! actionable events: container restarts, outages, high resource usage,
//! deployment failures, etc.

use axum::http::StatusCode;
use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, Order, PaginatorTrait, QueryFilter, QueryOrder, Set, Statement,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use temps_core::jobs::{AlarmFiredJob, AlarmResolvedJob};
use temps_core::notifications::{
    NotificationData, NotificationPriority, NotificationService, NotificationType, TrackedDelivery,
};
use temps_core::problemdetails::{self, Problem};
use temps_core::{Job, JobQueue};
use temps_entities::alarms;
use thiserror::Error;
use tracing::{error, info, warn};

mod auto_resolve;
mod summary;
#[cfg(test)]
mod test_support;

pub use auto_resolve::{
    ClearedCondition, MonitorAlarmResolution, CONTAINER_LIFECYCLE_ALARM_TYPES,
    CONTAINER_RESOURCE_ALARM_TYPES, MAX_REMOVED_CONTAINER_ALARMS_PER_SWEEP,
};
pub use summary::{AlarmAgeBuckets, AlarmSummary};

/// Alarm types that the system can fire
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AlarmType {
    ContainerRestart,
    ContainerOomKilled,
    /// Container exited or died for a reason other than OOM (non-zero exit code,
    /// killed by signal, Docker reported error, etc.).
    ContainerCrash,
    HighResponseTime,
    Outage,
    HighCpu,
    HighMemory,
    DeploymentFailed,
    HealthCheckFailed,
    /// A postgres/redis/mongodb metric crossed the configured threshold.
    DatabaseMetricThreshold,
    /// A container cpu/memory metric crossed the configured threshold.
    ContainerMetricThreshold,
    /// An OTLP app metric crossed the configured threshold.
    DeploymentMetricThreshold,
    /// A node cpu/disk/memory metric crossed the configured threshold.
    NodeMetricThreshold,
    /// OTLP ingest requests were rejected by the per-project rate limiter or
    /// storage quota, and the count crossed the configured threshold. The
    /// metric points are written as `otel.rate_limited_requests` /
    /// `otel.quota_exceeded_requests` on `SourceKind::Node` (node_id 0).
    OtelRateLimited,
    /// A monitored external service (database, cache, object storage) failed
    /// its health check.
    ExternalServiceDown,
    /// A scheduled or manual backup reached a terminal `failed` state. Closed
    /// once a later backup of the same thing completes.
    BackupFailed,
    /// Automatic TLS certificate renewal failed and the cert needs manual
    /// attention before it expires.
    TlsRenewalFailed,
    /// A TLS certificate is approaching expiry and renewal has not
    /// succeeded yet.
    TlsCertExpiring,
    /// A git provider connection (GitHub/GitLab/Gitea) failed its health
    /// check (auth failure, rate limit, API unreachable).
    GitProviderConnectionDown,
    /// An error-tracking rule's threshold was crossed for a project.
    ErrorTrackingThreshold,
    /// A vulnerability scan found high/critical severity findings.
    VulnerabilityFound,
    /// Host or container disk usage crossed the configured threshold.
    DiskSpaceLow,
    /// A worker/agent node stopped responding to heartbeats.
    NodeOffline,
    /// An offline node outlasted the failover grace period and its workloads
    /// are being redeployed to healthy nodes. Separate from `NodeOffline` so
    /// the two share no cooldown bucket — this one fires minutes after it.
    NodeFailover,
    /// A worker/agent node's CPU/memory/disk usage crossed the configured
    /// threshold.
    NodeResourcePressure,
    /// A Traefik-discovered route that was certificate-authorized is now being
    /// served by a different container than the one the authorization was
    /// granted against. This is a HIGH-severity security event: a takeover
    /// that previously moved plaintext HTTP traffic now moves HTTPS traffic
    /// terminated with a real, publicly-trusted certificate (ADR-041 §2a).
    TraefikContainerDrift,
    /// A scheduled cron invocation failed: the endpoint answered with a
    /// non-2xx status or could not be reached.
    CronJobFailed,
    RuntimeProbeFailed,
    RuntimeMonitoringLost,
    /// A node's internal DNS resolver is not running, its tasks died, or it
    /// stopped reporting (ADR-095). Scoped to the node (`metadata.node_id`).
    DnsResolverDown,
    /// A worker's resolver has not synced the zone from the control plane
    /// recently, or keeps failing to (ADR-095).
    DnsSyncStale,
    /// A node's resolver answered SERVFAIL, or NXDOMAIN for names that
    /// should exist, more than usual (ADR-095).
    DnsQueryFailures,
    /// A worker's internal edge proxy cannot listen on its bridge address,
    /// where every `<env>.<project>.temps.local` name points: the names
    /// resolve and every call to them fails (ADR-095).
    DnsInternalProxyDown,
    /// Deployed containers cannot reach this Temps instance at the address
    /// they are given (`TEMPS_API_URL`): the address points at the container
    /// itself, or a connection tried from inside a container's network does
    /// not open. Instance-wide: no project owns it.
    ControlPlaneUnreachable,
    /// A managed service's container held another overlay address than the
    /// one its records and stored address named. The records were moved to
    /// it; until then the service's name sent traffic to whatever held the
    /// old address, possibly another service.
    ServiceAddressDrift,
    /// An address of an environment that visitors could reach is no longer
    /// reachable (DNS, a tunnel, a certificate, the route in front of Temps).
    /// The app may well be answering: that is the uptime monitor's `Outage`.
    /// One per environment until every such address is reachable again.
    AddressUnreachable,
    /// One sandbox's requests through the credential proxy were refused
    /// often in a short window: it is probing for services it was not
    /// granted, or its grants no longer cover what it does (ADR-130 §5).
    VaultAccessDenied,
    /// An upstream answered 401 or 403 to many requests carrying a vault
    /// credential in a short window: the stored credential was most likely
    /// revoked or rotated at the provider (ADR-130 §5).
    VaultCredentialRejected,
}

impl AlarmType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ContainerRestart => "container_restart",
            Self::ContainerOomKilled => "container_oom_killed",
            Self::ContainerCrash => "container_crash",
            Self::HighResponseTime => "high_response_time",
            Self::Outage => "outage",
            Self::HighCpu => "high_cpu",
            Self::HighMemory => "high_memory",
            Self::DeploymentFailed => "deployment_failed",
            Self::HealthCheckFailed => "health_check_failed",
            Self::DatabaseMetricThreshold => "database_metric_threshold",
            Self::ContainerMetricThreshold => "container_metric_threshold",
            Self::DeploymentMetricThreshold => "deployment_metric_threshold",
            Self::NodeMetricThreshold => "node_metric_threshold",
            Self::OtelRateLimited => "otel_rate_limited",
            Self::ExternalServiceDown => "external_service_down",
            Self::BackupFailed => "backup_failed",
            Self::TlsRenewalFailed => "tls_renewal_failed",
            Self::TlsCertExpiring => "tls_cert_expiring",
            Self::GitProviderConnectionDown => "git_provider_connection_down",
            Self::ErrorTrackingThreshold => "error_tracking_threshold",
            Self::VulnerabilityFound => "vulnerability_found",
            Self::DiskSpaceLow => "disk_space_low",
            Self::NodeOffline => "node_offline",
            Self::NodeFailover => "node_failover",
            Self::NodeResourcePressure => "node_resource_pressure",
            Self::TraefikContainerDrift => "traefik_container_drift",
            Self::CronJobFailed => "cron_job_failed",
            Self::RuntimeProbeFailed => "runtime_probe_failed",
            Self::RuntimeMonitoringLost => "runtime_monitoring_lost",
            Self::DnsResolverDown => "dns_resolver_down",
            Self::DnsSyncStale => "dns_sync_stale",
            Self::DnsQueryFailures => "dns_query_failures",
            Self::DnsInternalProxyDown => "dns_internal_proxy_down",
            Self::ControlPlaneUnreachable => "control_plane_unreachable",
            Self::ServiceAddressDrift => "service_address_drift",
            Self::AddressUnreachable => "address_unreachable",
            Self::VaultAccessDenied => "vault_access_denied",
            Self::VaultCredentialRejected => "vault_credential_rejected",
        }
    }

    /// Alarms about one node, identified by `metadata.node_id`: each node
    /// gets its own cooldown bucket.
    pub fn is_node_scoped(&self) -> bool {
        matches!(
            self,
            Self::NodeOffline
                | Self::NodeFailover
                | Self::NodeResourcePressure
                | Self::DnsResolverDown
                | Self::DnsSyncStale
                | Self::DnsQueryFailures
                | Self::DnsInternalProxyDown
        )
    }

    pub fn parse_alarm_type(s: &str) -> Option<Self> {
        match s {
            "container_restart" => Some(Self::ContainerRestart),
            "container_oom_killed" => Some(Self::ContainerOomKilled),
            "container_crash" => Some(Self::ContainerCrash),
            "high_response_time" => Some(Self::HighResponseTime),
            "outage" => Some(Self::Outage),
            "high_cpu" => Some(Self::HighCpu),
            "high_memory" => Some(Self::HighMemory),
            "deployment_failed" => Some(Self::DeploymentFailed),
            "health_check_failed" => Some(Self::HealthCheckFailed),
            "database_metric_threshold" => Some(Self::DatabaseMetricThreshold),
            "container_metric_threshold" => Some(Self::ContainerMetricThreshold),
            "deployment_metric_threshold" => Some(Self::DeploymentMetricThreshold),
            "node_metric_threshold" => Some(Self::NodeMetricThreshold),
            "otel_rate_limited" => Some(Self::OtelRateLimited),
            "external_service_down" => Some(Self::ExternalServiceDown),
            "backup_failed" => Some(Self::BackupFailed),
            "tls_renewal_failed" => Some(Self::TlsRenewalFailed),
            "tls_cert_expiring" => Some(Self::TlsCertExpiring),
            "git_provider_connection_down" => Some(Self::GitProviderConnectionDown),
            "error_tracking_threshold" => Some(Self::ErrorTrackingThreshold),
            "vulnerability_found" => Some(Self::VulnerabilityFound),
            "disk_space_low" => Some(Self::DiskSpaceLow),
            "node_offline" => Some(Self::NodeOffline),
            "node_failover" => Some(Self::NodeFailover),
            "node_resource_pressure" => Some(Self::NodeResourcePressure),
            "traefik_container_drift" => Some(Self::TraefikContainerDrift),
            "cron_job_failed" => Some(Self::CronJobFailed),
            "runtime_probe_failed" => Some(Self::RuntimeProbeFailed),
            "runtime_monitoring_lost" => Some(Self::RuntimeMonitoringLost),
            "dns_resolver_down" => Some(Self::DnsResolverDown),
            "dns_sync_stale" => Some(Self::DnsSyncStale),
            "dns_query_failures" => Some(Self::DnsQueryFailures),
            "dns_internal_proxy_down" => Some(Self::DnsInternalProxyDown),
            "control_plane_unreachable" => Some(Self::ControlPlaneUnreachable),
            "service_address_drift" => Some(Self::ServiceAddressDrift),
            "address_unreachable" => Some(Self::AddressUnreachable),
            "vault_access_denied" => Some(Self::VaultAccessDenied),
            "vault_credential_rejected" => Some(Self::VaultCredentialRejected),
            _ => None,
        }
    }
}

/// Alarm severity levels
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlarmSeverity {
    Info,
    Warning,
    Critical,
}

impl AlarmSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }

    pub fn to_notification_priority(&self) -> NotificationPriority {
        match self {
            Self::Info => NotificationPriority::Low,
            Self::Warning => NotificationPriority::High,
            Self::Critical => NotificationPriority::Critical,
        }
    }

    pub fn to_notification_type(&self) -> NotificationType {
        match self {
            Self::Info => NotificationType::Info,
            Self::Warning => NotificationType::Warning,
            Self::Critical => NotificationType::Error,
        }
    }
}

/// Alarm status
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlarmStatus {
    Firing,
    Acknowledged,
    Resolved,
}

impl AlarmStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Firing => "firing",
            Self::Acknowledged => "acknowledged",
            Self::Resolved => "resolved",
        }
    }
}

/// Request to fire a new alarm.
///
/// `environment_id` and `deployment_id` are optional because service-scoped
/// (database) alarms — fired by `AlertEvaluator` for rules with a `service_id`
/// and no `deployment_id` — have no environment or deployment to point at.
/// Container, outage, and deployment-scoped alarms always provide `Some(...)`.
#[derive(Debug, Clone)]
pub struct FireAlarmRequest {
    /// `None` for host/control-plane-wide alarms with no associated project
    /// (disk space, node offline/resource pressure).
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub container_id: Option<i32>,
    /// External service that triggered this alarm, for service-scoped
    /// (database metric) alarms. `None` for container/outage/deployment alarms.
    pub service_id: Option<i32>,
    pub alarm_type: AlarmType,
    pub severity: AlarmSeverity,
    pub title: String,
    pub message: String,
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Error)]
pub enum AlarmError {
    #[error("Alarm {alarm_id} not found in project {project_id:?}")]
    NotFound {
        alarm_id: i32,
        project_id: Option<i32>,
    },

    #[error("Database error while {operation}: {reason}")]
    Database { operation: String, reason: String },

    #[error("Notification error for alarm {alarm_id}: {reason}")]
    Notification { alarm_id: i32, reason: String },

    #[error("Queue error for alarm {alarm_id}: {reason}")]
    Queue { alarm_id: i32, reason: String },

    #[error("Invalid bulk alarm request for project {project_id:?}: {reason}")]
    InvalidBulkRequest {
        project_id: Option<i32>,
        reason: String,
    },
}

impl From<sea_orm::DbErr> for AlarmError {
    fn from(error: sea_orm::DbErr) -> Self {
        AlarmError::Database {
            operation: "alarm query".to_string(),
            reason: error.to_string(),
        }
    }
}

impl From<AlarmError> for Problem {
    fn from(error: AlarmError) -> Self {
        match error {
            AlarmError::NotFound { .. } => problemdetails::new(StatusCode::NOT_FOUND)
                .with_title("Alarm Not Found")
                .with_detail(error.to_string()),

            AlarmError::Database { .. } => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Database Error")
                .with_detail(error.to_string()),

            AlarmError::Notification { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Notification Error")
                    .with_detail(error.to_string())
            }

            AlarmError::Queue { .. } => problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                .with_title("Queue Error")
                .with_detail(error.to_string()),

            AlarmError::InvalidBulkRequest { .. } => problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Bulk Alarm Request")
                .with_detail(error.to_string()),
        }
    }
}

/// Alarm service handles creating, resolving, and querying alarms.
/// Uses the existing NotificationService for alerting and JobQueue for event propagation.
/// Filter expression scoping an alarms query to a project (`Some`) or to
/// host/control-plane-wide "system" alarms with no project (`None`).
fn project_id_filter(project_id: Option<i32>) -> sea_orm::sea_query::SimpleExpr {
    match project_id {
        Some(id) => alarms::Column::ProjectId.eq(id),
        None => alarms::Column::ProjectId.is_null(),
    }
}

/// Which alert rule an alarm belongs to, read from the alarm's `metadata`.
///
/// Rule-driven evaluators (`AlertEvaluator` for `monitoring_alert_rules`, the
/// OTel `MetricAlertEvaluator` for OTel metric rules) share one alarm type per
/// signal and leave `deployment_id`/`container_id`/`service_id` empty, so
/// "same project + same alarm type" is not "same alert". Every alarm they fire
/// already records the rule that raised it as `metadata.rule_id`; that is the
/// identity the cooldown and silence checks scope to, so one rule's recent or
/// silenced alarm can no longer suppress a different rule's (issue #1426).
///
/// Two further optional keys disambiguate where a bare rule id is not enough:
/// `source` (the OTel evaluator's `otel_metric_alert` / `otel_metric_anomaly`
/// marker; absent for `monitoring_alert_rules`, whose ids live in a different
/// table) and `series_key` (a dynamic rule's per-series alarms, which share one
/// `rule_id` and must be silenced independently).
#[derive(Debug, Clone, PartialEq)]
struct AlarmRuleIdentity {
    rule_id: i64,
    source: Option<String>,
    series_key: Option<serde_json::Value>,
}

impl AlarmRuleIdentity {
    /// `None` when `metadata` carries no `rule_id` (container, outage, backup,
    /// TLS... alarms), which keeps their pre-existing type + scope bucket.
    fn from_metadata(metadata: Option<&serde_json::Value>) -> Option<Self> {
        let metadata = metadata?;
        let rule_id = metadata.get("rule_id")?.as_i64()?;
        let source = metadata
            .get("source")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let series_key = metadata.get("series_key").filter(|v| !v.is_null()).cloned();
        Some(Self {
            rule_id,
            source,
            series_key,
        })
    }
}

/// Restrict an alarms query to alarms raised by the same rule as `identity`,
/// or -- when the firing request is not rule-driven (`None`) -- to alarms that
/// are not rule-driven either, so a rule's alarm never suppresses a rule-less
/// one that merely shares its type and scope.
fn rule_identity_condition(identity: Option<&AlarmRuleIdentity>) -> Condition {
    use sea_orm::sea_query::extension::postgres::PgExpr;
    use sea_orm::sea_query::ExprTrait;

    // `metadata ->> 'key'` / `metadata -> 'key'`, with the key bound as a
    // parameter like every other value in the query.
    let metadata = || alarms::Column::Metadata.into_expr();

    let condition = Condition::all();
    let Some(identity) = identity else {
        return condition.add(metadata().cast_json_field("rule_id").is_null());
    };
    let condition = condition.add(
        metadata()
            .cast_json_field("rule_id")
            .eq(identity.rule_id.to_string()),
    );
    let condition = match &identity.source {
        Some(source) => condition.add(metadata().cast_json_field("source").eq(source.as_str())),
        None => condition.add(metadata().cast_json_field("source").is_null()),
    };
    match &identity.series_key {
        Some(series_key) => condition.add(
            metadata()
                .get_json_field("series_key")
                .eq(series_key.clone()),
        ),
        // A static rule has no series. An absent key is SQL NULL for `->`, but a
        // stored JSON `null` comes back as jsonb `'null'`, so match both or an
        // alarm written with an explicit `"series_key": null` would never
        // match its own cooldown.
        None => condition.add(
            Condition::any()
                .add(metadata().get_json_field("series_key").is_null())
                .add(
                    metadata()
                        .get_json_field("series_key")
                        .eq(serde_json::Value::Null),
                ),
        ),
    }
}

/// Restrict an alarms query to the alarms of one node.
fn alarm_for_node(node_id: i64) -> sea_orm::sea_query::SimpleExpr {
    sea_orm::sea_query::Expr::cust_with_values("metadata->>'node_id' = $1", [node_id.to_string()])
}

/// Condition matching the optional list filters of [`AlarmFilters`]. Shared
/// by listing and bulk updates so "everything matching these filters" means
/// exactly what the list view shows.
fn alarm_filters_condition(filters: &AlarmFilters) -> Condition {
    let mut condition = Condition::all();
    if let Some(environment_id) = filters.environment_id {
        condition = condition.add(alarms::Column::EnvironmentId.eq(environment_id));
    }
    if let Some(deployment_id) = filters.deployment_id {
        condition = condition.add(alarms::Column::DeploymentId.eq(deployment_id));
    }
    if let Some(alarm_type) = &filters.alarm_type {
        condition = condition.add(alarms::Column::AlarmType.eq(alarm_type.as_str()));
    }
    if let Some(status) = &filters.status {
        condition = condition.add(alarms::Column::Status.eq(status.as_str()));
    }
    if let Some(severity) = &filters.severity {
        condition = condition.add(alarms::Column::Severity.eq(severity.as_str()));
    }
    if let Some(fired_after) = filters.fired_after {
        condition = condition.add(alarms::Column::FiredAt.gte(fired_after));
    }
    if let Some(fired_before) = filters.fired_before {
        condition = condition.add(alarms::Column::FiredAt.lt(fired_before));
    }
    condition
}

/// Maximum alarms changed by one bulk request. Selecting "all matching" on a
/// long-running noisy alarm can match thousands of rows; each resolved alarm
/// also emits an `AlarmResolved` job, so a request is bounded and reports
/// how many matching alarms remain for the caller to continue.
pub const MAX_BULK_ALARM_UPDATE: u64 = 1000;

/// Lifecycle transition applied by [`AlarmService::bulk_update_alarms`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkAlarmAction {
    /// Firing → acknowledged. Already acknowledged/resolved alarms are skipped.
    Acknowledge,
    /// Firing or acknowledged → resolved. Already resolved alarms are skipped.
    Resolve,
}

impl BulkAlarmAction {
    fn eligible_statuses(self) -> &'static [&'static str] {
        match self {
            Self::Acknowledge => &["firing"],
            Self::Resolve => &["firing", "acknowledged"],
        }
    }
}

/// Which alarms a bulk request targets.
#[derive(Debug)]
pub enum BulkAlarmSelector {
    /// Explicit alarm IDs (e.g. the rows selected in the console).
    Ids(Vec<i32>),
    /// Every alarm matching the list filters.
    Matching(AlarmFilters),
}

/// Result of a bulk alarm update.
#[derive(Debug, Default)]
pub struct BulkAlarmOutcome {
    /// Alarms that transitioned, oldest first.
    pub updated_ids: Vec<i32>,
    /// Requested alarms left unchanged because they were already in (or past)
    /// the target state. Always 0 for [`BulkAlarmSelector::Matching`].
    pub skipped: u64,
    /// Matching, still-eligible alarms not processed because the request hit
    /// [`MAX_BULK_ALARM_UPDATE`]. Always 0 for [`BulkAlarmSelector::Ids`].
    pub remaining: u64,
}

/// Alarm metadata key listing every destination that accepted one of the
/// alarm's failure notifications (a JSON array of
/// [`TrackedDelivery::Accepted`] keys, such as `["provider:3","cloud"]`).
/// [`AlarmService::fire_alarm_unannounced`] stores it empty and
/// [`AlarmService::announce_alarm`] adds to it. The alarm's recovery goes to
/// exactly those destinations, so a provider that refused the failure, or
/// was added after it, gets no all-clear; it is not sent when the list is
/// empty. A `severity:<name>` entry stands for every destination of that
/// severity, for an alarm opened before it tracked destinations. The
/// leading underscore keeps it out of rendered notifications.
pub const ANNOUNCED_DESTINATIONS: &str = "_announced_destinations";

/// Alarm metadata key present while an open alarm still owes a failure
/// notification at its severity: an object, `{}` before the first attempt.
/// It lives on the alarm so the debt survives a restart and ends with the
/// alarm: one resolved by hand owes nothing, and is not raised again.
pub const ANNOUNCEMENT_DUE: &str = "_announcement_due";

/// The value under [`ANNOUNCEMENT_DUE`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AnnouncementDue {
    /// Attempts no destination accepted.
    #[serde(default)]
    attempts: u32,
    /// Whether the notification backoff already counted this failure.
    #[serde(default)]
    counted: bool,
    /// When to try again; at once when absent.
    #[serde(default)]
    retry_at: Option<chrono::DateTime<Utc>>,
}

impl AnnouncementDue {
    /// The next attempt after one no destination accepted: at once the first
    /// time, then 30 seconds later, doubling up to an hour, so an install
    /// with no destination configured is not asked on every sweep.
    fn after_undelivered(&self, now: chrono::DateTime<Utc>) -> Self {
        let delay = match self.attempts {
            0 => Duration::zero(),
            n => Duration::seconds((30_i64 << (n - 1).min(7)).min(3600)),
        };
        Self {
            attempts: self.attempts.saturating_add(1),
            counted: self.counted,
            retry_at: Some(now + delay),
        }
    }

    /// The next attempt after one the backoff held back until `until`.
    fn after_throttled(&self, until: chrono::DateTime<Utc>) -> Self {
        Self {
            attempts: self.attempts,
            counted: true,
            retry_at: Some(until),
        }
    }
}

impl AlarmSeverity {
    /// The severity an alarm row stores, `None` for one this server cannot read.
    pub fn parse(severity: &str) -> Option<Self> {
        match severity {
            "info" => Some(Self::Info),
            "warning" => Some(Self::Warning),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// The failure notification `alarm` still owes, if any. An unreadable value
/// is owed at once rather than never.
fn announcement_due(alarm: &alarms::Model) -> Option<AnnouncementDue> {
    alarm
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(ANNOUNCEMENT_DUE))
        .map(|due| serde_json::from_value(due.clone()).unwrap_or_default())
}

/// The destinations `alarm` records under [`ANNOUNCED_DESTINATIONS`], sorted
/// and without repeats, or `None` for an alarm that does not track them.
fn announced_destinations(alarm: &alarms::Model) -> Option<Vec<String>> {
    let recorded = alarm
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(ANNOUNCED_DESTINATIONS))?;
    let mut announced: Vec<String> = recorded
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_string)
        .collect();
    announced.sort();
    announced.dedup();
    Some(announced)
}

/// How [`AlarmService`] delivers a fired alarm's individual notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Notify {
    /// No individual notification (the caller sends a digest, or announces
    /// the alarm later).
    Silent,
    /// One notification; a `Critical` one bypasses the backoff.
    Individual,
}

pub struct AlarmService {
    db: Arc<DatabaseConnection>,
    notification_service: Arc<dyn NotificationService>,
    job_queue: Arc<dyn JobQueue>,
    /// Minimum time between firing identical alarms (same type + deployment + container)
    cooldown: Duration,
}

impl AlarmService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        notification_service: Arc<dyn NotificationService>,
        job_queue: Arc<dyn JobQueue>,
    ) -> Self {
        Self {
            db,
            notification_service,
            job_queue,
            cooldown: Duration::minutes(5),
        }
    }

    pub fn with_cooldown(mut self, cooldown: Duration) -> Self {
        self.cooldown = cooldown;
        self
    }

    /// Fire a new alarm. Checks cooldown to avoid spam.
    /// Returns the alarm ID if created, None if suppressed by cooldown.
    ///
    /// Sends the alarm's individual notification (Slack/email/webhook). To persist
    /// an alarm row + emit `Job::AlarmFired` WITHOUT the individual notification
    /// (e.g. when a caller sends one combined digest instead), use
    /// [`Self::fire_alarm_silent`].
    pub async fn fire_alarm(&self, request: FireAlarmRequest) -> Result<Option<i32>, AlarmError> {
        self.fire_alarm_internal(request, Notify::Individual).await
    }

    /// Fire a new alarm that owes its individual notification: it is stored
    /// and announced to job consumers like [`Self::fire_alarm`], and the
    /// caller sends the notification with [`Self::announce_alarm`] once its
    /// own transaction is committed, again on each sweep until one is
    /// accepted.
    pub async fn fire_alarm_unannounced(
        &self,
        mut request: FireAlarmRequest,
    ) -> Result<Option<i32>, AlarmError> {
        let mut metadata = match request.metadata.take() {
            Some(serde_json::Value::Object(metadata)) => metadata,
            _ => serde_json::Map::new(),
        };
        metadata.insert(ANNOUNCED_DESTINATIONS.into(), serde_json::json!([]));
        metadata.insert(ANNOUNCEMENT_DUE.into(), serde_json::json!({}));
        request.metadata = Some(metadata.into());
        self.fire_alarm_internal(request, Notify::Silent).await
    }

    /// Send the failure notification alarm `alarm_id` owes (see
    /// [`ANNOUNCEMENT_DUE`]), as `request` renders it, and record the
    /// destinations that accepted it. Does nothing when it owes none, is not
    /// due yet, or is no longer open; one silenced meanwhile owes none.
    ///
    /// The notification keeps the backoff at every severity: a flapping
    /// source must not page the same route on each relapse inside its
    /// window. While no destination accepts it, because it is throttled,
    /// refused or could not be sent, the alarm keeps owing it.
    ///
    /// Call it with no transaction open. It holds none either: delivery
    /// waits on other servers, and needs connections of its own from a pool
    /// that may be small. The alarm can thus be resolved during the send; the
    /// write that records the destinations re-checks that it is open, and
    /// when it is not, the all-clear follows to the destinations just paged.
    pub async fn announce_alarm(
        &self,
        alarm_id: i32,
        request: &FireAlarmRequest,
    ) -> Result<(), AlarmError> {
        let severity = request.severity.as_str();
        let alarm = alarms::Entity::find_by_id(alarm_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("load alarm {alarm_id} to announce it"),
                reason: e.to_string(),
            })?;
        let Some(alarm) = alarm else {
            return Ok(());
        };
        let Some(due) = announcement_due(&alarm) else {
            return Ok(());
        };
        let now = Utc::now();
        if alarm.status == AlarmStatus::Resolved.as_str()
            || alarm.severity != severity
            || due.retry_at.is_some_and(|retry_at| retry_at > now)
        {
            return Ok(());
        }
        if alarm.silenced_until.is_some_and(|until| until > now) {
            info!(
                alarm_id,
                severity, "Alarm silenced before it was announced; not announced"
            );
            return self.set_announcement_due(alarm_id, severity, None).await;
        }

        let notification = self.alarm_notification(request, false).await;
        let next = match self
            .notification_service
            .send_notification_tracked(notification, due.counted)
            .await
        {
            Ok(TrackedDelivery::Accepted(destinations)) => {
                info!(alarm_id, severity, ?destinations, "Alarm announced");
                return self
                    .record_announcement(alarm_id, severity, &destinations)
                    .await;
            }
            Ok(TrackedDelivery::Throttled { until }) => due.after_throttled(until),
            Ok(TrackedDelivery::Undelivered) => due.after_undelivered(Utc::now()),
            Err(e) => {
                error!(alarm_id, severity, error = %e, "Failed to send alarm notification");
                due.after_undelivered(Utc::now())
            }
        };
        warn!(alarm_id, severity, attempts = next.attempts, retry_at = ?next.retry_at, "No destination accepted the alarm notification; it will be sent again");
        self.set_announcement_due(alarm_id, severity, Some(&next))
            .await
    }

    /// Replace what alarm `alarm_id` owes, or clear it. Leaves an alarm
    /// closed, or raised to another severity, in the meantime alone.
    async fn set_announcement_due(
        &self,
        alarm_id: i32,
        severity: &str,
        due: Option<&AnnouncementDue>,
    ) -> Result<(), AlarmError> {
        let (metadata, value) = match due {
            Some(due) => (
                format!("jsonb_set(metadata,'{{{ANNOUNCEMENT_DUE}}}',$3::jsonb)"),
                Some(serde_json::json!(due)),
            ),
            None => (format!("metadata-'{ANNOUNCEMENT_DUE}'"), None),
        };
        let mut values: Vec<sea_orm::Value> = vec![alarm_id.into(), severity.into()];
        values.extend(value.map(Into::into));
        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("UPDATE alarms SET metadata={metadata} WHERE id=$1 AND severity=$2 AND status IN ('firing','acknowledged') AND metadata->'{ANNOUNCEMENT_DUE}' IS NOT NULL"),
                values,
            ))
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("update the announcement alarm {alarm_id} owes"),
                reason: e.to_string(),
            })?;
        Ok(())
    }

    /// Record that `destinations` accepted alarm `alarm_id`'s failure
    /// notification at `severity`, so it owes none and its recovery reaches
    /// them. An alarm resolved while it was being sent has already sent its
    /// recovery, without them: theirs is sent here.
    async fn record_announcement(
        &self,
        alarm_id: i32,
        severity: &str,
        destinations: &[String],
    ) -> Result<(), AlarmError> {
        // Retried: the page is out, and forgetting who got it would cost
        // them the all-clear.
        let recorded = temps_core::retry::RetryConfig::new(3)
            .retry(|| async {
                self.db
                    .query_one(Statement::from_sql_and_values(
                        DatabaseBackend::Postgres,
                        format!("UPDATE alarms SET metadata=jsonb_set(CASE WHEN severity=$2 THEN COALESCE(metadata,'{{}}'::jsonb)-'{ANNOUNCEMENT_DUE}' ELSE COALESCE(metadata,'{{}}'::jsonb) END,'{{{ANNOUNCED_DESTINATIONS}}}',COALESCE(metadata->'{ANNOUNCED_DESTINATIONS}','[]'::jsonb)||$3::jsonb) WHERE id=$1 AND status IN ('firing','acknowledged') RETURNING id"),
                        [
                            alarm_id.into(),
                            severity.into(),
                            serde_json::json!(destinations).into(),
                        ],
                    ))
                    .await
            })
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("record who accepted the announcement of alarm {alarm_id}"),
                reason: e.to_string(),
            })?;
        if recorded.is_some() {
            return Ok(());
        }
        let alarm = alarms::Entity::find_by_id(alarm_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("load alarm {alarm_id}, closed while it was announced"),
                reason: e.to_string(),
            })?;
        if let Some(alarm) = alarm {
            info!(alarm_id, "Alarm closed while it was announced; sending its recovery to the destinations just paged");
            let key = format!("alarm:{alarm_id}:resolved:late");
            self.send_recovery(&alarm, None, Some((destinations, &key)))
                .await;
        }
        Ok(())
    }

    /// Fire a new alarm WITHOUT sending its individual notification, but otherwise
    /// identical to [`Self::fire_alarm`] (same cooldown check, same alarm-row
    /// insert, same `Job::AlarmFired` emission — job consumers like dashboards and
    /// webhooks still react per-alarm). Used when the caller suppresses the N
    /// per-alarm notifications in favour of a single combined digest
    /// ([`Self::send_digest_notification`]).
    pub async fn fire_alarm_silent(
        &self,
        request: FireAlarmRequest,
    ) -> Result<Option<i32>, AlarmError> {
        self.fire_alarm_internal(request, Notify::Silent).await
    }

    /// Shared fire path for [`Self::fire_alarm`], [`Self::fire_alarm_unannounced`]
    /// and [`Self::fire_alarm_silent`]. `notify` gates ONLY the human-facing
    /// individual notification and whether a critical one bypasses the backoff;
    /// the cooldown check, alarm-row insert, and `Job::AlarmFired` emission
    /// happen identically in every case.
    async fn fire_alarm_internal(
        &self,
        request: FireAlarmRequest,
        notify: Notify,
    ) -> Result<Option<i32>, AlarmError> {
        // Check cooldown: is there a recent firing alarm of the same type for the same deployment+container?
        if self.is_in_cooldown(&request).await? {
            info!(
                "Alarm suppressed by cooldown: type={}, deployment={:?}, container={:?}",
                request.alarm_type.as_str(),
                request.deployment_id,
                request.container_id
            );
            return Ok(None);
        }

        let now = Utc::now();

        let alarm = alarms::ActiveModel {
            project_id: Set(request.project_id),
            environment_id: Set(request.environment_id),
            deployment_id: Set(request.deployment_id),
            container_id: Set(request.container_id),
            service_id: Set(request.service_id),
            alarm_type: Set(request.alarm_type.as_str().to_string()),
            severity: Set(request.severity.as_str().to_string()),
            status: Set(AlarmStatus::Firing.as_str().to_string()),
            title: Set(request.title.clone()),
            message: Set(Some(request.message.clone())),
            metadata: Set(request.metadata.clone()),
            fired_at: Set(now),
            ..Default::default()
        };

        let result = alarm
            .insert(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!(
                    "insert alarm type={} for deployment {:?}",
                    request.alarm_type.as_str(),
                    request.deployment_id
                ),
                reason: e.to_string(),
            })?;

        let alarm_id = result.id;

        info!(
            "Alarm fired: id={}, type={}, severity={}, project={:?}, env={:?}, deployment={:?}",
            alarm_id,
            request.alarm_type.as_str(),
            request.severity.as_str(),
            request.project_id,
            request.environment_id,
            request.deployment_id,
        );

        // Send the individual notification via the existing notification system,
        // unless the caller suppressed it (e.g. to send one combined digest).
        if notify == Notify::Individual {
            let bypass_backoff = request.severity == AlarmSeverity::Critical;
            self.send_alarm_notification(&request, alarm_id, bypass_backoff)
                .await;
        }

        // Emit job to queue so webhooks, dashboard, etc. can react
        let job = Job::AlarmFired(AlarmFiredJob {
            alarm_id,
            project_id: request.project_id,
            environment_id: request.environment_id,
            deployment_id: request.deployment_id,
            alarm_type: request.alarm_type.as_str().to_string(),
            severity: request.severity.as_str().to_string(),
            title: request.title,
        });

        if let Err(e) = self.job_queue.send(job).await {
            error!(
                "Failed to emit AlarmFired job for alarm {}: {}",
                alarm_id, e
            );
        }

        Ok(Some(alarm_id))
    }

    /// Validate the live assignment and coordinator in the insertion itself;
    /// a queued notification cannot create an alarm for a retired workload.
    pub async fn fire_runtime_alarm(
        &self,
        request: FireAlarmRequest,
        assignment_id: uuid::Uuid,
        event_id: uuid::Uuid,
        coordinator: uuid::Uuid,
        term: i64,
    ) -> Result<Option<i32>, AlarmError> {
        if !matches!(
            request.alarm_type,
            AlarmType::RuntimeProbeFailed | AlarmType::RuntimeMonitoringLost
        ) {
            return Ok(None);
        }
        let row=self.db.query_one(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "INSERT INTO alarms(project_id,environment_id,deployment_id,container_id,alarm_type,severity,status,title,message,metadata,fired_at) SELECT r.project_id,r.environment_id,r.deployment_id,a.container_record_id,$1,$2,'firing',$3,$4,$5,clock_timestamp() FROM runtime_health_assignments a JOIN runtime_health_revisions r ON r.id=a.revision_id JOIN environments e ON e.id=r.environment_id JOIN deployments d ON d.id=r.deployment_id JOIN deployment_containers c ON c.id=a.container_record_id JOIN projects p ON p.id=r.project_id JOIN runtime_health_alarm_outbox o ON o.assignment_id=a.id AND o.id=$7 LEFT JOIN runtime_health_environments h ON h.environment_id=e.id WHERE a.id=$6 AND a.retired_at IS NULL AND o.delivered_at IS NULL AND e.current_deployment_id=r.deployment_id AND d.state IN ('completed','deployed') AND c.deleted_at IS NULL AND c.node_id IS NOT DISTINCT FROM a.node_id AND NOT p.is_deleted AND NOT e.sleeping AND COALESCE(h.enabled,TRUE) AND NOT COALESCE(h.paused,FALSE) AND (($1='runtime_probe_failed' AND a.alarm_state='unhealthy' AND o.event_type='fire_probe') OR ($1='runtime_monitoring_lost' AND a.monitoring_lost AND o.event_type='fire_lost')) AND EXISTS(SELECT 1 FROM runtime_health_coordinator WHERE owner=$8 AND term=$9 AND expires_at>clock_timestamp()) AND NOT EXISTS(SELECT 1 FROM alarms existing WHERE existing.alarm_type=$1 AND existing.status IN ('firing','acknowledged') AND existing.metadata->>'runtime_health_assignment'=$10) ON CONFLICT DO NOTHING RETURNING id",
            vec![request.alarm_type.as_str().into(),request.severity.as_str().into(),request.title.clone().into(),request.message.clone().into(),request.metadata.clone().into(),assignment_id.into(),event_id.into(),coordinator.into(),term.into(),assignment_id.to_string().into()])).await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let alarm_id: i32 = row.try_get("", "id")?;
        info!(alarm_id,assignment_id=%assignment_id,alarm_type=request.alarm_type.as_str(),"Runtime health alarm fired");
        let bypass_backoff = request.severity == AlarmSeverity::Critical;
        self.send_alarm_notification(&request, alarm_id, bypass_backoff)
            .await;
        if let Err(error) = self
            .job_queue
            .send(Job::AlarmFired(AlarmFiredJob {
                alarm_id,
                project_id: request.project_id,
                environment_id: request.environment_id,
                deployment_id: request.deployment_id,
                alarm_type: request.alarm_type.as_str().into(),
                severity: request.severity.as_str().into(),
                title: request.title,
            }))
            .await
        {
            error!(alarm_id,%error,"Failed to emit runtime AlarmFired event");
        }
        Ok(Some(alarm_id))
    }

    /// Resolve by immutable assignment identity even after container deletion
    /// has cleared the alarm's nullable container FK.
    pub async fn resolve_runtime_assignment(
        &self,
        assignment_id: &str,
        alarm_type: AlarmType,
    ) -> Result<(), AlarmError> {
        if !matches!(
            alarm_type,
            AlarmType::RuntimeProbeFailed | AlarmType::RuntimeMonitoringLost
        ) {
            return Ok(());
        }
        use sea_orm::FromQueryResult;
        let rows=alarms::Model::find_by_statement(Statement::from_sql_and_values(DatabaseBackend::Postgres,
            "UPDATE alarms SET status='resolved',resolved_at=clock_timestamp() WHERE id IN (SELECT ar.id FROM alarms ar WHERE ar.alarm_type=$1 AND ar.status IN ('firing','acknowledged') AND ar.metadata->>'runtime_health_assignment'=$2 AND NOT EXISTS(SELECT 1 FROM runtime_health_assignments a JOIN runtime_health_revisions r ON r.id=a.revision_id JOIN environments e ON e.id=r.environment_id LEFT JOIN runtime_health_environments h ON h.environment_id=e.id WHERE a.id::text=$2 AND a.retired_at IS NULL AND e.current_deployment_id=r.deployment_id AND NOT e.sleeping AND COALESCE(h.enabled,TRUE) AND NOT COALESCE(h.paused,FALSE) AND (($1='runtime_probe_failed' AND a.alarm_state='unhealthy') OR ($1='runtime_monitoring_lost' AND a.monitoring_lost))) ORDER BY ar.id LIMIT 100) RETURNING *",
            vec![alarm_type.as_str().into(),assignment_id.into()])).all(self.db.as_ref()).await?;
        for alarm in rows {
            if let Err(error) = self
                .job_queue
                .send(Job::AlarmResolved(AlarmResolvedJob {
                    alarm_id: alarm.id,
                    project_id: alarm.project_id,
                    environment_id: alarm.environment_id,
                    deployment_id: alarm.deployment_id,
                    alarm_type: alarm.alarm_type.clone(),
                    title: alarm.title.clone(),
                }))
                .await
            {
                error!(alarm_id=alarm.id,%error,"Failed to emit runtime AlarmResolved event");
            }
            self.send_resolved_notification(&alarm, None).await;
        }
        Ok(())
    }

    /// Resolve an alarm by ID. `project_id: None` scopes to host/control-plane-wide
    /// (system) alarms rather than a specific project.
    pub async fn resolve_alarm(
        &self,
        alarm_id: i32,
        project_id: Option<i32>,
    ) -> Result<(), AlarmError> {
        if let Some(alarm) = self.close_alarm(alarm_id, project_id).await? {
            self.notify_alarm_closed(&alarm).await;
        }
        Ok(())
    }

    /// [`Self::resolve_alarm`] without its recovery notification, for a
    /// caller holding a transaction: it sends that with
    /// [`Self::notify_alarm_closed`] once the transaction ended. Returns the
    /// alarm, or `None` when it was already resolved.
    pub async fn close_alarm(
        &self,
        alarm_id: i32,
        project_id: Option<i32>,
    ) -> Result<Option<alarms::Model>, AlarmError> {
        use sea_orm::sea_query::Expr;

        let alarm = alarms::Entity::find_by_id(alarm_id)
            .filter(project_id_filter(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(AlarmError::NotFound {
                alarm_id,
                project_id,
            })?;

        if alarm.status == AlarmStatus::Resolved.as_str() {
            return Ok(None);
        }

        // Decided by the write: a sweep or another operator may resolve it
        // after the read above, and only one of them announces it.
        let now = Utc::now();
        let resolved = alarms::Entity::update_many()
            .col_expr(
                alarms::Column::Status,
                Expr::value(AlarmStatus::Resolved.as_str()),
            )
            .col_expr(alarms::Column::ResolvedAt, Expr::value(Some(now)))
            .col_expr(alarms::Column::UpdatedAt, Expr::value(now))
            .filter(alarms::Column::Id.eq(alarm_id))
            .filter(alarms::Column::Status.ne(AlarmStatus::Resolved.as_str()))
            .exec_with_returning(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("resolve alarm {}", alarm_id),
                reason: e.to_string(),
            })?;
        // The row as the write left it: a page recorded after the read above
        // added a destination its recovery must reach.
        let Some(alarm) = resolved.into_iter().next() else {
            return Ok(None);
        };

        info!("Alarm resolved: id={}, type={}", alarm_id, alarm.alarm_type);

        // Emit resolved job
        let job = Job::AlarmResolved(AlarmResolvedJob {
            alarm_id,
            project_id: alarm.project_id,
            environment_id: alarm.environment_id,
            deployment_id: alarm.deployment_id,
            alarm_type: alarm.alarm_type.clone(),
            title: alarm.title.clone(),
        });

        if let Err(e) = self.job_queue.send(job).await {
            error!(
                "Failed to emit AlarmResolved job for alarm {}: {}",
                alarm_id, e
            );
        }

        Ok(Some(alarm))
    }

    /// Send the recovery of an alarm [`Self::close_alarm`] closed. Failures
    /// are logged, not propagated.
    pub async fn notify_alarm_closed(&self, alarm: &alarms::Model) {
        self.send_resolved_notification(alarm, None).await;
    }

    /// Resolve all firing alarms of a given type for a deployment.
    ///
    /// Uses a single batch `UPDATE … WHERE id IN (…)` inside a transaction
    /// instead of N individual `resolve_alarm` calls, which avoids both the
    /// N+1 query problem and the partial-failure risk (some resolved, some not).
    ///
    /// Post-update, a single `AlarmResolved` job and resolved notification are
    /// emitted for each alarm to maintain integration compatibility.
    pub async fn resolve_alarms_by_type(
        &self,
        project_id: i32,
        deployment_id: i32,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        use sea_orm::TransactionTrait;

        // Fetch the IDs and titles of all firing alarms for this type in one query.
        let firing_alarms = alarms::Entity::find()
            .filter(alarms::Column::ProjectId.eq(project_id))
            .filter(alarms::Column::DeploymentId.eq(deployment_id))
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.eq(AlarmStatus::Firing.as_str()))
            .all(self.db.as_ref())
            .await?;

        if firing_alarms.is_empty() {
            return Ok(Vec::new());
        }

        let ids: Vec<i32> = firing_alarms.iter().map(|a| a.id).collect();
        let now = Utc::now();

        // Batch-update all matching alarms to resolved in a single transaction.
        let txn = self.db.begin().await.map_err(|e| AlarmError::Database {
            operation: format!(
                "begin transaction for resolve_alarms_by_type type={} deployment={}",
                alarm_type.as_str(),
                deployment_id
            ),
            reason: e.to_string(),
        })?;

        // Build IN clause from the IDs we already fetched — no string injection
        // risk since all values are i32 (not user-controlled strings).
        let id_list = ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");

        let update_sql = format!(
            "UPDATE alarms SET status = 'resolved', resolved_at = '{now}' \
             WHERE id IN ({id_list}) AND status = 'firing'",
            now = now.to_rfc3339(),
            id_list = id_list,
        );

        txn.execute(Statement::from_string(
            DatabaseBackend::Postgres,
            update_sql,
        ))
        .await
        .map_err(|e| AlarmError::Database {
            operation: format!(
                "batch resolve alarms type={} deployment={}",
                alarm_type.as_str(),
                deployment_id
            ),
            reason: e.to_string(),
        })?;

        txn.commit().await.map_err(|e| AlarmError::Database {
            operation: format!(
                "commit resolve_alarms_by_type type={} deployment={}",
                alarm_type.as_str(),
                deployment_id
            ),
            reason: e.to_string(),
        })?;

        info!(
            "Resolved {} alarm(s) of type={} for deployment={}",
            ids.len(),
            alarm_type.as_str(),
            deployment_id
        );

        // Emit resolved jobs and notifications for each alarm (non-fatal on failure).
        for alarm in &firing_alarms {
            let job = Job::AlarmResolved(AlarmResolvedJob {
                alarm_id: alarm.id,
                project_id: alarm.project_id,
                environment_id: alarm.environment_id,
                deployment_id: alarm.deployment_id,
                alarm_type: alarm.alarm_type.clone(),
                title: alarm.title.clone(),
            });

            if let Err(e) = self.job_queue.send(job).await {
                error!(
                    "Failed to emit AlarmResolved job for alarm {}: {}",
                    alarm.id, e
                );
            }

            self.send_resolved_notification(alarm, None).await;
        }

        Ok(ids)
    }

    /// Resolve all firing alarms of `alarm_type` matching the given scope.
    /// Unlike [`Self::resolve_alarms_by_type`] (deployment-only, requires a
    /// concrete `deployment_id`), this accepts the same
    /// (project, environment, deployment, container, service) scope shape as
    /// [`FireAlarmRequest`], so it also works for service-scoped alarms
    /// (external service health, TLS, git provider connections) that have no
    /// deployment at all.
    pub async fn resolve_alarms_by_scope(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        container_id: Option<i32>,
        service_id: Option<i32>,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        let mut query = alarms::Entity::find()
            .filter(project_id_filter(project_id))
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.eq(AlarmStatus::Firing.as_str()));

        query = match environment_id {
            Some(id) => query.filter(alarms::Column::EnvironmentId.eq(id)),
            None => query.filter(alarms::Column::EnvironmentId.is_null()),
        };
        query = match deployment_id {
            Some(id) => query.filter(alarms::Column::DeploymentId.eq(id)),
            None => query.filter(alarms::Column::DeploymentId.is_null()),
        };
        query = match container_id {
            Some(id) => query.filter(alarms::Column::ContainerId.eq(id)),
            None => query.filter(alarms::Column::ContainerId.is_null()),
        };
        query = match service_id {
            Some(id) => query.filter(alarms::Column::ServiceId.eq(id)),
            None => query.filter(alarms::Column::ServiceId.is_null()),
        };

        let firing_alarms = query.all(self.db.as_ref()).await?;
        self.resolve_firing_alarms(firing_alarms, alarm_type).await
    }

    /// Resolve the open (firing or acknowledged) alarms of `alarm_type` about
    /// one environment, whichever deployment they name: for conditions a
    /// later successful deployment of the environment ends, such as a failed
    /// failover recovery. Returns the IDs this call closed.
    pub async fn resolve_environment_alarms(
        &self,
        project_id: i32,
        environment_id: i32,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        let open_alarms = alarms::Entity::find()
            .filter(alarms::Column::ProjectId.eq(project_id))
            .filter(alarms::Column::EnvironmentId.eq(environment_id))
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .all(self.db.as_ref())
            .await?;
        self.resolve_firing_alarms(open_alarms, alarm_type).await
    }

    fn open_project_alarms(alarm_type: AlarmType) -> sea_orm::Select<alarms::Entity> {
        alarms::Entity::find()
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .filter(alarms::Column::EnvironmentId.is_null())
            .filter(alarms::Column::DeploymentId.is_null())
            .filter(alarms::Column::ContainerId.is_null())
            .filter(alarms::Column::ServiceId.is_null())
    }

    /// Check one exact scope, including system alarms with no project. An
    /// acknowledgement leaves the alarm open until it is resolved.
    pub async fn has_open_project_alarm(
        &self,
        project_id: Option<i32>,
        alarm_type: AlarmType,
    ) -> Result<bool, AlarmError> {
        use sea_orm::{QuerySelect, SelectColumns};
        let id: Option<i32> = Self::open_project_alarms(alarm_type)
            .filter(project_id_filter(project_id))
            .select_only()
            .select_column(alarms::Column::Id)
            .into_tuple()
            .one(self.db.as_ref())
            .await?;
        Ok(id.is_some())
    }

    /// Resolve the open (firing or acknowledged) alarms of `alarm_type` raised
    /// about a project as a whole (no environment, deployment, container or
    /// service): an operator acknowledging such an alarm does not stop it
    /// closing once its condition ends. Only alarms fired at or before
    /// `fired_before` close, so a resolution carried out late cannot close a
    /// newer occurrence raised after its condition ended. Returns the IDs this
    /// call closed.
    pub async fn resolve_open_project_alarms(
        &self,
        project_id: Option<i32>,
        alarm_type: AlarmType,
        fired_before: chrono::DateTime<Utc>,
    ) -> Result<Vec<i32>, AlarmError> {
        let open_alarms = Self::open_project_alarms(alarm_type)
            .filter(project_id_filter(project_id))
            .filter(alarms::Column::FiredAt.lte(fired_before))
            .all(self.db.as_ref())
            .await?;
        self.resolve_firing_alarms(open_alarms, alarm_type).await
    }

    /// The projects with an open (firing or acknowledged) project-wide alarm
    /// of `alarm_type`, at most `limit` of them, so an in-memory alerter
    /// that restarted knows which alarms it raised are still open.
    pub async fn open_project_alarm_scopes(
        &self,
        alarm_type: AlarmType,
        limit: u64,
    ) -> Result<Vec<Option<i32>>, AlarmError> {
        use sea_orm::{QuerySelect, SelectColumns};
        let projects: Vec<Option<i32>> = Self::open_project_alarms(alarm_type)
            .select_only()
            .select_column(alarms::Column::ProjectId)
            .distinct()
            .limit(limit)
            .into_tuple()
            .all(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("list open {} alarm projects", alarm_type.as_str()),
                reason: e.to_string(),
            })?;
        Ok(projects)
    }

    /// Whether a firing or acknowledged alarm of `alarm_type` is open about
    /// one environment, whichever deployment it names: so a condition that
    /// lasts is raised once, not again after a restart or a retry.
    pub async fn has_open_environment_alarm(
        &self,
        project_id: i32,
        environment_id: i32,
        alarm_type: AlarmType,
    ) -> Result<bool, AlarmError> {
        use sea_orm::PaginatorTrait;
        let open = alarms::Entity::find()
            .filter(alarms::Column::ProjectId.eq(project_id))
            .filter(alarms::Column::EnvironmentId.eq(environment_id))
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .count(self.db.as_ref())
            .await?;
        Ok(open > 0)
    }

    /// Resolve the open (firing or acknowledged) alarms of `alarm_type`
    /// about one environment, only while that environment is gone
    /// ([`environment_gone_condition`]): for a condition only a later look
    /// at the environment ends, which a deleted one never gets. Whether it
    /// is gone is decided by the update itself, so a deletion handled late,
    /// after the environment was restored, closes nothing and tells nobody
    /// of a recovery. Returns the IDs this call closed.
    pub async fn resolve_alarms_of_environment_if_gone(
        &self,
        project_id: i32,
        environment_id: i32,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        let open_alarms = alarms::Entity::find()
            .filter(alarms::Column::ProjectId.eq(project_id))
            .filter(alarms::Column::EnvironmentId.eq(environment_id))
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .all(self.db.as_ref())
            .await?;
        self.resolve_firing_alarms_where(
            open_alarms,
            alarm_type,
            Some(environment_gone_condition()),
        )
        .await
    }

    /// Resolve every open (firing or acknowledged) alarm of `alarm_type`
    /// whose environment is gone ([`environment_gone_condition`]). Only for
    /// a type that is always raised about an environment: an alarm of it
    /// that names none had its environment's row deleted under it.
    ///
    /// Read and closed [`GONE_ENVIRONMENT_BATCH`] alarms at a time, in
    /// order of their IDs, however many there are. Whether the environment
    /// is gone is checked again by each update. Returns the IDs this call
    /// closed.
    pub async fn resolve_alarms_of_gone_environments(
        &self,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        use sea_orm::{QueryOrder, QuerySelect};
        let gone = environment_gone_condition();
        let mut closed = Vec::new();
        let mut after = 0;
        loop {
            let batch = alarms::Entity::find()
                .filter(alarms::Column::Id.gt(after))
                .filter(sea_orm::sea_query::Expr::cust(gone.sql.clone()))
                .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
                .filter(alarms::Column::Status.is_in([
                    AlarmStatus::Firing.as_str(),
                    AlarmStatus::Acknowledged.as_str(),
                ]))
                .order_by_asc(alarms::Column::Id)
                .limit(GONE_ENVIRONMENT_BATCH)
                .all(self.db.as_ref())
                .await?;
            let read = batch.len() as u64;
            let Some(last) = batch.last().map(|alarm| alarm.id) else {
                break;
            };
            after = last;
            closed.extend(
                self.resolve_firing_alarms_where(
                    batch,
                    alarm_type,
                    Some(environment_gone_condition()),
                )
                .await?,
            );
            if read < GONE_ENVIRONMENT_BATCH {
                break;
            }
        }
        Ok(closed)
    }

    /// Resolve every open (firing or acknowledged) alarm of `alarm_type`
    /// about service `service_id`, whichever project it was scoped to: the
    /// project a service's alarms are scoped to can change while one is open
    /// (a link removed or added), and an acknowledgement does not end the
    /// condition. Also matches the alarms of a deleted service, whose
    /// `service_id` the foreign key cleared, by the `metadata.service_id`
    /// they were raised with. Returns the IDs this call closed.
    pub async fn resolve_service_alarms(
        &self,
        service_id: i32,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        let open = self.open_service_alarms(service_id, alarm_type).await?;
        self.resolve_firing_alarms(open, alarm_type).await
    }

    /// [`Self::resolve_service_alarms`] for a recovery a health check
    /// observed: closes them only while the service row is still the one the
    /// check read (`observed`: its lifecycle status, failure count and
    /// `updated_at`), checked in the update itself. A check that read the
    /// service before it changed closes nothing: its node lost (marked
    /// `unavailable` before that outage's alarm is raised), even if a restore
    /// has put the status and count back since, because both writes move
    /// `updated_at`. Returns the IDs this call closed.
    pub async fn resolve_service_alarms_observed(
        &self,
        service_id: i32,
        alarm_type: AlarmType,
        observed: ObservedService<'_>,
    ) -> Result<Vec<i32>, AlarmError> {
        let open = self.open_service_alarms(service_id, alarm_type).await?;
        let condition = AlarmCondition {
            sql: "EXISTS (SELECT 1 FROM external_services \
                  WHERE external_services.id = $1 \
                  AND external_services.status = $2 \
                  AND external_services.consecutive_health_failures = $3 \
                  AND external_services.updated_at = $4)"
                .to_string(),
            values: vec![
                service_id.into(),
                observed.status.into(),
                observed.failures.into(),
                observed.updated_at.into(),
            ],
        };
        self.resolve_firing_alarms_where(open, alarm_type, Some(condition))
            .await
    }

    /// The open (firing or acknowledged) alarms of `alarm_type` about
    /// service `service_id`, whichever project they were scoped to, including
    /// those of a deleted service matched by the `metadata.service_id` they
    /// were raised with.
    async fn open_service_alarms(
        &self,
        service_id: i32,
        alarm_type: AlarmType,
    ) -> Result<Vec<alarms::Model>, AlarmError> {
        Ok(alarms::Entity::find()
            .filter(
                Condition::any()
                    .add(alarms::Column::ServiceId.eq(service_id))
                    .add(
                        Condition::all()
                            .add(alarms::Column::ServiceId.is_null())
                            .add(sea_orm::sea_query::Expr::cust_with_values(
                                "metadata->>'service_id' = $1",
                                [service_id.to_string()],
                            )),
                    ),
            )
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .all(self.db.as_ref())
            .await?)
    }

    /// Record `service_id` in the metadata of its open alarms of
    /// `alarm_type` that do not carry it yet, before the service is deleted:
    /// the foreign key clears `service_id` on deletion, and the metadata is
    /// then the only way to tell the alarm belonged to a deleted service
    /// (see [`Self::resolve_alarms_of_deleted_services`]). Harmless when the
    /// deletion then fails: it only states which service the alarm is about.
    pub async fn record_service_in_alarms(
        &self,
        service_id: i32,
        alarm_type: AlarmType,
    ) -> Result<u64, AlarmError> {
        let result = self
            .db
            .execute(sea_orm::Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE alarms \
                 SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{service_id}', \
                     to_jsonb($1::integer)) \
                 WHERE service_id = $1 AND alarm_type = $2 \
                   AND status IN ('firing', 'acknowledged') \
                   AND metadata->>'service_id' IS NULL",
                [service_id.into(), alarm_type.as_str().into()],
            ))
            .await?;
        Ok(result.rows_affected())
    }

    /// Resolve every open (firing or acknowledged) alarm of `alarm_type`
    /// whose service was deleted: the foreign key cleared its `service_id`,
    /// and the service its metadata names no longer exists. An alarm with
    /// neither (one written before alarms recorded their service) is left
    /// alone: it cannot be told apart from one about a live service.
    /// Returns the IDs this call closed.
    pub async fn resolve_alarms_of_deleted_services(
        &self,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        let open = alarms::Entity::find()
            .filter(alarms::Column::ServiceId.is_null())
            .filter(sea_orm::sea_query::Expr::cust(
                "metadata->>'service_id' IS NOT NULL AND NOT EXISTS (SELECT 1 FROM \
                 external_services WHERE external_services.id::text = \
                 alarms.metadata->>'service_id')",
            ))
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .all(self.db.as_ref())
            .await?;
        self.resolve_firing_alarms(open, alarm_type).await
    }

    /// The open (firing or acknowledged) alarms of `alarm_type` about a
    /// running service that has been probed healthy since the alarm fired and
    /// counts no failures: the alarm outlived its condition. The usual
    /// recovery closes an alarm when a healthy probe follows the failures
    /// that raised it; this finds one raised after its service's failure
    /// count was reset under it (a lost node coming back while the check
    /// that counted the third failure was still raising it), which no later
    /// probe would see as a recovery. `healthy_statuses` are the
    /// `health_status` values that mean the service answers. Close them with
    /// [`Self::resolve_alarms_if_service_recovered`], which checks again.
    pub async fn open_alarms_of_recovered_services(
        &self,
        alarm_type: AlarmType,
        healthy_statuses: &[&str],
    ) -> Result<Vec<alarms::Model>, AlarmError> {
        if healthy_statuses.is_empty() {
            return Ok(Vec::new());
        }
        let condition = recovered_service_condition(healthy_statuses);
        Ok(alarms::Entity::find()
            .filter(sea_orm::sea_query::Expr::cust_with_values(
                condition.sql,
                condition.values,
            ))
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .all(self.db.as_ref())
            .await?)
    }

    /// Resolve those of `open` (from
    /// [`Self::open_alarms_of_recovered_services`]) whose service is still
    /// recovered when they are closed: the condition is checked again in the
    /// update itself, so a failure stored since they were read (an on-demand
    /// check) or the service's node lost again keeps the alarm open. Returns
    /// the IDs this call closed.
    pub async fn resolve_alarms_if_service_recovered(
        &self,
        open: Vec<alarms::Model>,
        alarm_type: AlarmType,
        healthy_statuses: &[&str],
    ) -> Result<Vec<i32>, AlarmError> {
        if healthy_statuses.is_empty() {
            return Ok(Vec::new());
        }
        self.resolve_firing_alarms_where(
            open,
            alarm_type,
            Some(recovered_service_condition(healthy_statuses)),
        )
        .await
    }

    /// The open (firing or acknowledged) alarm of `alarm_type` that belongs to
    /// no project, when there is one: for instance-wide conditions a monitor
    /// raises once and reads back, not on every pass.
    pub async fn open_system_alarm(
        &self,
        alarm_type: AlarmType,
    ) -> Result<Option<alarms::Model>, AlarmError> {
        use sea_orm::QueryOrder;
        Ok(alarms::Entity::find()
            .filter(alarms::Column::ProjectId.is_null())
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .order_by_desc(alarms::Column::FiredAt)
            .one(self.db.as_ref())
            .await?)
    }

    /// Resolve the open alarms of `alarm_type` that belong to no project,
    /// acknowledged ones included: left open, one would stand in for the
    /// next occurrence of the condition.
    pub async fn resolve_system_alarms(
        &self,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        let open = alarms::Entity::find()
            .filter(alarms::Column::ProjectId.is_null())
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .all(self.db.as_ref())
            .await?;
        self.resolve_firing_alarms(open, alarm_type).await
    }

    /// Every open (firing or acknowledged) alarm of `alarm_type` that belongs
    /// to no project, for a monitor that raises one per node and metric and
    /// closes each when its own condition ends.
    pub async fn open_system_alarms(
        &self,
        alarm_type: AlarmType,
    ) -> Result<Vec<alarms::Model>, AlarmError> {
        Ok(alarms::Entity::find()
            .filter(alarms::Column::ProjectId.is_null())
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .all(self.db.as_ref())
            .await?)
    }

    /// Every open (firing or acknowledged) alarm of `alarm_type` that names a
    /// node in `metadata.node_id`, whichever project it belongs to: a node's
    /// outage raises alarms for the node itself and, for a failover that
    /// cannot move an environment, for that environment.
    pub async fn open_node_alarms(
        &self,
        alarm_type: AlarmType,
    ) -> Result<Vec<alarms::Model>, AlarmError> {
        Ok(alarms::Entity::find()
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .filter(sea_orm::sea_query::Expr::cust(
                "metadata->>'node_id' IS NOT NULL",
            ))
            .all(self.db.as_ref())
            .await?)
    }

    /// Resolve `alarms`, read with [`Self::open_system_alarms`] or
    /// [`Self::open_node_alarms`] for the same `alarm_type`. Returns the ones this call closed: one that was closed
    /// meanwhile sends no second recovery notification.
    pub async fn resolve_open_alarms(
        &self,
        alarms: Vec<alarms::Model>,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        self.resolve_firing_alarms(alarms, alarm_type).await
    }

    /// Whether a firing or acknowledged alarm of `alarm_type` is open for
    /// `node_id`, so a monitor raises a condition once, not every pass.
    pub async fn has_open_node_alarm(
        &self,
        node_id: i32,
        alarm_type: AlarmType,
    ) -> Result<bool, AlarmError> {
        use sea_orm::PaginatorTrait;
        let open = alarms::Entity::find()
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .filter(alarm_for_node(i64::from(node_id)))
            .count(self.db.as_ref())
            .await?;
        Ok(open > 0)
    }

    /// Resolve one node's open alarms of `alarm_type`, leaving other nodes' alone.
    /// Acknowledged ones count: left open, one would outlive the outage it was about
    /// and stand in for the node's next one. Node alarms carry the node as
    /// `metadata.node_id`, alarms fired before this method existed included.
    pub async fn resolve_node_alarms(
        &self,
        node_id: i32,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        let open_alarms = alarms::Entity::find()
            .filter(alarms::Column::AlarmType.eq(alarm_type.as_str()))
            .filter(alarms::Column::Status.is_in([
                AlarmStatus::Firing.as_str(),
                AlarmStatus::Acknowledged.as_str(),
            ]))
            .filter(alarm_for_node(i64::from(node_id)))
            .all(self.db.as_ref())
            .await?;
        self.resolve_firing_alarms(open_alarms, alarm_type).await
    }

    /// Resolve `firing_alarms`, returning the ones this call closed. An alarm
    /// someone else closed since it was read is left out, so two callers that
    /// find the same recovery send one recovery notification, not two.
    async fn resolve_firing_alarms(
        &self,
        firing_alarms: Vec<alarms::Model>,
        alarm_type: AlarmType,
    ) -> Result<Vec<i32>, AlarmError> {
        self.resolve_firing_alarms_where(firing_alarms, alarm_type, None)
            .await
    }

    /// [`Self::resolve_firing_alarms`], closing only the alarms that also
    /// match `condition` (SQL over the `alarms` row) when they are updated.
    async fn resolve_firing_alarms_where(
        &self,
        firing_alarms: Vec<alarms::Model>,
        alarm_type: AlarmType,
        condition: Option<AlarmCondition>,
    ) -> Result<Vec<i32>, AlarmError> {
        if firing_alarms.is_empty() {
            return Ok(Vec::new());
        }

        let now = Utc::now();
        let id_list = firing_alarms
            .iter()
            .map(|alarm| alarm.id.to_string())
            .collect::<Vec<_>>()
            .join(", ");

        let (condition_sql, condition_values) = condition
            .map(|condition| (format!(" AND {}", condition.sql), condition.values))
            .unwrap_or_default();
        let update_sql = format!(
            "UPDATE alarms SET status = 'resolved', resolved_at = '{now}' \
             WHERE id IN ({id_list}) AND status IN ('firing', 'acknowledged'){condition_sql} \
             RETURNING id",
            now = now.to_rfc3339(),
            id_list = id_list,
        );

        let database_error = |e: sea_orm::DbErr| AlarmError::Database {
            operation: format!(
                "batch resolve alarms ({id_list}) type={}",
                alarm_type.as_str()
            ),
            reason: e.to_string(),
        };
        let closed = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                update_sql,
                condition_values,
            ))
            .await
            .map_err(database_error)?
            .iter()
            .map(|row| row.try_get::<i32>("", "id"))
            .collect::<Result<std::collections::HashSet<i32>, _>>()
            .map_err(database_error)?;

        let resolved: Vec<&alarms::Model> = firing_alarms
            .iter()
            .filter(|alarm| closed.contains(&alarm.id))
            .collect();

        info!(
            "Resolved {} alarm(s) of type={}",
            resolved.len(),
            alarm_type.as_str(),
        );

        for alarm in &resolved {
            let job = Job::AlarmResolved(AlarmResolvedJob {
                alarm_id: alarm.id,
                project_id: alarm.project_id,
                environment_id: alarm.environment_id,
                deployment_id: alarm.deployment_id,
                alarm_type: alarm.alarm_type.clone(),
                title: alarm.title.clone(),
            });

            if let Err(e) = self.job_queue.send(job).await {
                error!(
                    "Failed to emit AlarmResolved job for alarm {}: {}",
                    alarm.id, e
                );
            }

            self.send_resolved_notification(alarm, None).await;
        }

        Ok(resolved.into_iter().map(|alarm| alarm.id).collect())
    }

    /// Acknowledge an alarm (mark it as seen but not resolved)
    /// `project_id: None` scopes to host/control-plane-wide (system) alarms
    /// rather than a specific project.
    pub async fn acknowledge_alarm(
        &self,
        alarm_id: i32,
        project_id: Option<i32>,
        user_id: i32,
    ) -> Result<(), AlarmError> {
        use sea_orm::sea_query::Expr;

        let alarm = alarms::Entity::find_by_id(alarm_id)
            .filter(project_id_filter(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(AlarmError::NotFound {
                alarm_id,
                project_id,
            })?;

        if alarm.status != AlarmStatus::Firing.as_str() {
            return Ok(());
        }

        // Decided by the write: an alarm resolved after the read above must
        // not be reopened as acknowledged.
        let now = Utc::now();
        let acknowledged = alarms::Entity::update_many()
            .col_expr(
                alarms::Column::Status,
                Expr::value(AlarmStatus::Acknowledged.as_str()),
            )
            .col_expr(alarms::Column::AcknowledgedAt, Expr::value(Some(now)))
            .col_expr(alarms::Column::AcknowledgedBy, Expr::value(Some(user_id)))
            .col_expr(alarms::Column::UpdatedAt, Expr::value(now))
            .filter(alarms::Column::Id.eq(alarm_id))
            .filter(alarms::Column::Status.eq(AlarmStatus::Firing.as_str()))
            .exec_with_returning(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("acknowledge alarm {}", alarm_id),
                reason: e.to_string(),
            })?;
        if acknowledged.is_empty() {
            return Ok(());
        }

        info!("Alarm acknowledged: id={}, by user {}", alarm_id, user_id);

        Ok(())
    }

    /// Acknowledge or resolve many alarms in one request.
    ///
    /// `project_id: None` scopes to host/control-plane-wide (system) alarms.
    /// Explicit IDs outside that scope are rejected rather than silently
    /// ignored, so a caller cannot touch another project's alarms and always
    /// learns when its selection was stale. Alarms already in (or past) the
    /// target state are skipped, matching the single-alarm endpoints.
    ///
    /// The transition is one guarded `UPDATE … RETURNING` (the status filter
    /// is re-checked by the statement itself), so concurrent single-alarm
    /// actions cannot double-transition a row.
    /// Resolving emits an `AlarmResolved` job per alarm for integrations, but
    /// does not send a per-alarm recovery notification: an operator clearing
    /// a backlog is not a recovery, and hundreds of "resolved" messages would
    /// flood every notification channel.
    pub async fn bulk_update_alarms(
        &self,
        project_id: Option<i32>,
        selector: BulkAlarmSelector,
        action: BulkAlarmAction,
        user_id: i32,
    ) -> Result<BulkAlarmOutcome, AlarmError> {
        use sea_orm::{sea_query::Expr, QuerySelect};
        use std::collections::HashSet;

        let eligible = action.eligible_statuses();
        // Every read that may fail the request happens before the write: once
        // the UPDATE commits, an error would skip the resolution jobs and the
        // caller's audit record, and a retry could not restore them because
        // the alarms are no longer eligible.
        let (target_ids, requested, matching_before) = match &selector {
            BulkAlarmSelector::Ids(ids) => {
                let mut ids = ids.clone();
                ids.sort_unstable();
                ids.dedup();
                if ids.is_empty() {
                    return Err(AlarmError::InvalidBulkRequest {
                        project_id,
                        reason: "alarm_ids must contain at least one alarm".to_string(),
                    });
                }
                if ids.len() as u64 > MAX_BULK_ALARM_UPDATE {
                    return Err(AlarmError::InvalidBulkRequest {
                        project_id,
                        reason: format!(
                            "{} alarm_ids requested; at most {MAX_BULK_ALARM_UPDATE} per request",
                            ids.len()
                        ),
                    });
                }
                let in_scope: HashSet<i32> = alarms::Entity::find()
                    .select_only()
                    .column(alarms::Column::Id)
                    .filter(project_id_filter(project_id))
                    .filter(alarms::Column::Id.is_in(ids.clone()))
                    .into_tuple()
                    .all(self.db.as_ref())
                    .await
                    .map_err(|e| AlarmError::Database {
                        operation: format!("load {} alarm(s) for bulk update", ids.len()),
                        reason: e.to_string(),
                    })?
                    .into_iter()
                    .collect();
                if let Some(&missing) = ids.iter().find(|id| !in_scope.contains(id)) {
                    return Err(AlarmError::NotFound {
                        alarm_id: missing,
                        project_id,
                    });
                }
                let requested = ids.len() as u64;
                (ids, requested, 0)
            }
            BulkAlarmSelector::Matching(filters) => {
                let matching = alarms::Entity::find()
                    .filter(project_id_filter(project_id))
                    .filter(alarm_filters_condition(filters))
                    .filter(alarms::Column::Status.is_in(eligible.iter().copied()))
                    .count(self.db.as_ref())
                    .await
                    .map_err(|e| AlarmError::Database {
                        operation: "count alarms matching bulk update filter".to_string(),
                        reason: e.to_string(),
                    })?;
                let ids: Vec<i32> = alarms::Entity::find()
                    .select_only()
                    .column(alarms::Column::Id)
                    .filter(project_id_filter(project_id))
                    .filter(alarm_filters_condition(filters))
                    .filter(alarms::Column::Status.is_in(eligible.iter().copied()))
                    .order_by(alarms::Column::FiredAt, Order::Asc)
                    .order_by(alarms::Column::Id, Order::Asc)
                    .limit(MAX_BULK_ALARM_UPDATE)
                    .into_tuple()
                    .all(self.db.as_ref())
                    .await
                    .map_err(|e| AlarmError::Database {
                        operation: "select matching alarms for bulk update".to_string(),
                        reason: e.to_string(),
                    })?;
                (ids, 0, matching)
            }
        };

        if target_ids.is_empty() {
            return Ok(BulkAlarmOutcome::default());
        }

        let now = Utc::now();
        let mut update = alarms::Entity::update_many()
            .col_expr(alarms::Column::UpdatedAt, Expr::value(now))
            .filter(project_id_filter(project_id))
            .filter(alarms::Column::Id.is_in(target_ids.clone()))
            .filter(alarms::Column::Status.is_in(eligible.iter().copied()));
        // The selection read no locks: an alarm whose severity (or any other
        // filtered column) changed since must no longer match.
        if let BulkAlarmSelector::Matching(filters) = &selector {
            update = update.filter(alarm_filters_condition(filters));
        }
        update = match action {
            BulkAlarmAction::Acknowledge => update
                .col_expr(
                    alarms::Column::Status,
                    Expr::value(AlarmStatus::Acknowledged.as_str()),
                )
                .col_expr(alarms::Column::AcknowledgedAt, Expr::value(Some(now)))
                .col_expr(alarms::Column::AcknowledgedBy, Expr::value(Some(user_id))),
            BulkAlarmAction::Resolve => update
                .col_expr(
                    alarms::Column::Status,
                    Expr::value(AlarmStatus::Resolved.as_str()),
                )
                .col_expr(alarms::Column::ResolvedAt, Expr::value(Some(now))),
        };

        let mut updated = update
            .exec_with_returning(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("bulk {action:?} of {} alarm(s)", target_ids.len()),
                reason: e.to_string(),
            })?;
        updated.sort_by_key(|alarm| alarm.id);

        // Advisory: callers loop until it reaches zero, and every round
        // re-selects from the live table. Counted after the update so an
        // alarm that became eligible mid-request is still reported. The
        // write has committed by now, so a failed count must not fail the
        // request (that would skip the resolution jobs and the audit
        // record); fall back to the estimate from the pre-update count.
        let remaining = match &selector {
            BulkAlarmSelector::Ids(_) => 0,
            BulkAlarmSelector::Matching(filters) => match alarms::Entity::find()
                .filter(project_id_filter(project_id))
                .filter(alarm_filters_condition(filters))
                .filter(alarms::Column::Status.is_in(eligible.iter().copied()))
                .count(self.db.as_ref())
                .await
            {
                Ok(remaining) => remaining,
                Err(e) => {
                    let estimate = matching_before.saturating_sub(updated.len() as u64);
                    warn!(
                        project_id = ?project_id,
                        estimate,
                        error = %e,
                        "Failed to count alarms remaining after bulk update; reporting the pre-update estimate"
                    );
                    estimate
                }
            },
        };

        info!(
            project_id = ?project_id,
            user_id,
            action = ?action,
            updated = updated.len(),
            remaining,
            "Bulk alarm update applied"
        );

        if action == BulkAlarmAction::Resolve {
            for alarm in &updated {
                let job = Job::AlarmResolved(AlarmResolvedJob {
                    alarm_id: alarm.id,
                    project_id: alarm.project_id,
                    environment_id: alarm.environment_id,
                    deployment_id: alarm.deployment_id,
                    alarm_type: alarm.alarm_type.clone(),
                    title: alarm.title.clone(),
                });
                if let Err(e) = self.job_queue.send(job).await {
                    error!(
                        "Failed to emit AlarmResolved job for bulk-resolved alarm {}: {}",
                        alarm.id, e
                    );
                }
            }
        }

        Ok(BulkAlarmOutcome {
            skipped: requested.saturating_sub(updated.len() as u64),
            updated_ids: updated.into_iter().map(|alarm| alarm.id).collect(),
            remaining,
        })
    }

    /// Mute an alarm's **scope**: while it holds, a new breach of the same
    /// (project, alarm_type, deployment, container, service, alert rule)
    /// scope raises no new alarm and sends no notification. It lasts until
    /// `Utc::now() + duration`, or until this alarm is resolved, whichever
    /// comes first. Unlike acknowledge/resolve this is not a terminal
    /// lifecycle transition: `status` is left as-is, and the mute simply
    /// expires on its own once `silenced_until` passes. Silencing an
    /// already-resolved alarm is a no-op — there's nothing left to mute.
    ///
    /// Because muting re-fires is the silence's only effect, there is no
    /// "this instance only" silence: to deal with one alarm (or a stale
    /// backlog) without muting future ones, resolve it
    /// ([`Self::bulk_update_alarms`] with an age filter for a backlog).
    /// Acknowledging marks an alarm as seen but leaves it open.
    pub async fn silence_alarm(
        &self,
        alarm_id: i32,
        project_id: Option<i32>,
        duration: Duration,
    ) -> Result<(), AlarmError> {
        let alarm = alarms::Entity::find_by_id(alarm_id)
            .filter(project_id_filter(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(AlarmError::NotFound {
                alarm_id,
                project_id,
            })?;

        if alarm.status == AlarmStatus::Resolved.as_str() {
            return Ok(());
        }

        let silenced_until = Utc::now() + duration;
        let mut active: alarms::ActiveModel = alarm.into();
        active.silenced_until = Set(Some(silenced_until));
        active
            .update(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("silence alarm {}", alarm_id),
                reason: e.to_string(),
            })?;

        info!(
            "Alarm silenced: id={}, until={}",
            alarm_id,
            silenced_until.to_rfc3339()
        );

        Ok(())
    }

    /// Lift an alarm's silence before it expires, so the next breach of the
    /// same rule notifies again. Idempotent: an alarm that is not silenced (or
    /// whose silence already lapsed) is left untouched.
    pub async fn unsilence_alarm(
        &self,
        alarm_id: i32,
        project_id: Option<i32>,
    ) -> Result<(), AlarmError> {
        let alarm = alarms::Entity::find_by_id(alarm_id)
            .filter(project_id_filter(project_id))
            .one(self.db.as_ref())
            .await?
            .ok_or(AlarmError::NotFound {
                alarm_id,
                project_id,
            })?;

        if alarm.silenced_until.is_none() {
            return Ok(());
        }

        let mut active: alarms::ActiveModel = alarm.into();
        active.silenced_until = Set(None);
        active
            .update(self.db.as_ref())
            .await
            .map_err(|e| AlarmError::Database {
                operation: format!("unsilence alarm {}", alarm_id),
                reason: e.to_string(),
            })?;

        info!("Alarm unsilenced: id={}", alarm_id);

        Ok(())
    }

    /// List alarms for a project with optional filters. `project_id: None`
    /// lists host/control-plane-wide (system) alarms instead.
    pub async fn list_alarms(
        &self,
        project_id: Option<i32>,
        filters: AlarmFilters,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<alarms::Model>, u64), AlarmError> {
        let page_size = page_size.clamp(1, temps_core::pagination::MAX_PAGE_SIZE);

        let query = alarms::Entity::find()
            .filter(project_id_filter(project_id))
            .filter(alarm_filters_condition(&filters));

        let paginator = query
            .order_by(alarms::Column::FiredAt, Order::Desc)
            .paginate(self.db.as_ref(), page_size);

        let total = paginator.num_items().await?;
        let items = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        Ok((items, total))
    }

    /// Check if the same alarm already fired within the cooldown, or is still
    /// muted by an operator-set silence.
    ///
    /// "The same alarm" is project + alarm type + deployment + container +
    /// service and, for alarms raised by an alert rule, the rule itself (see
    /// [`AlarmRuleIdentity`]). Without the rule, every rule of a project shared
    /// one bucket, so a recent or silenced alarm of rule A swallowed rule B's
    /// first breach.
    ///
    /// When `deployment_id` or `container_id` is `None` (service-scoped alarms
    /// have no deployment; deployment-scoped alarms have no specific
    /// container), the filter explicitly requires `IS NULL` so alarms scoped
    /// at one level don't suppress alarms scoped at a different level.
    ///
    /// A silence only holds while the silenced alarm is still open: once it is
    /// resolved the operator's "mute this" has nothing left to mute, and a new
    /// breach must raise a new alarm even though `silenced_until` is still in
    /// the future. The cooldown window is unaffected: a just-resolved alarm
    /// still absorbs a flapping re-fire for `cooldown`.
    async fn is_in_cooldown(&self, request: &FireAlarmRequest) -> Result<bool, AlarmError> {
        let now = Utc::now();
        let cutoff = now - self.cooldown;

        let identity = AlarmRuleIdentity::from_metadata(request.metadata.as_ref());

        let mut query = alarms::Entity::find()
            .filter(project_id_filter(request.project_id))
            .filter(alarms::Column::AlarmType.eq(request.alarm_type.as_str()))
            .filter(rule_identity_condition(identity.as_ref()))
            .filter(
                Condition::any()
                    .add(alarms::Column::FiredAt.gte(cutoff))
                    // A still-active silence also suppresses a re-fire, no
                    // matter how long ago the silenced alarm originally fired
                    // — that's the whole point of silencing something for a
                    // chosen duration rather than just its normal cooldown.
                    // Only while the alarm is unresolved, though.
                    .add(
                        Condition::all()
                            .add(alarms::Column::SilencedUntil.gt(now))
                            .add(alarms::Column::Status.ne(AlarmStatus::Resolved.as_str())),
                    ),
            );

        // Node alarms have no project or deployment scope either. Each node gets
        // its own bucket, or a second node going down inside the cooldown would
        // raise nothing.
        // An alarm about an environment a node's failure left short carries
        // that node as `failed_node_id` instead (so the node's recovery does
        // not close it), and gets that node's bucket: a second node failing
        // within the cooldown still reports the replicas it took.
        if request.alarm_type.is_node_scoped() {
            let metadata_id = |key: &str| {
                request
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get(key))
                    .and_then(|id| id.as_i64())
            };
            if let Some(node_id) = metadata_id("node_id") {
                query = query.filter(alarm_for_node(node_id));
            } else if let Some(failed_node_id) = metadata_id("failed_node_id") {
                query = query.filter(sea_orm::sea_query::Expr::cust_with_values(
                    "metadata->>'failed_node_id' = $1",
                    [failed_node_id.to_string()],
                ));
            }
        }

        // External monitors have no deployment/container. Give each monitor its
        // own cooldown bucket instead of suppressing every cron in a project.
        if request.alarm_type == AlarmType::CronJobFailed {
            let monitor_id = request
                .metadata
                .as_ref()
                .and_then(|m| m.get("cron_monitor_id"));
            if let Some(id) = monitor_id.and_then(|id| id.as_i64()) {
                query = query.filter(sea_orm::sea_query::Expr::cust_with_values(
                    "metadata->>'cron_monitor_id' = $1",
                    [id.to_string()],
                ));
            } else {
                query = query.filter(sea_orm::sea_query::Expr::cust(
                    "metadata->>'cron_monitor_id' IS NULL",
                ));
            }
        }

        // Whether visitors can get to an environment is about the environment,
        // whichever deployment is live. Keyed by deployment, two environments
        // of a project with no deployment recorded shared one bucket (the
        // first one's alarm swallowed the second's), and a redeploy between
        // two outages of one environment escaped the cooldown.
        let per_environment = request.alarm_type == AlarmType::AddressUnreachable;
        if per_environment {
            query = query.filter(match request.environment_id {
                Some(environment_id) => alarms::Column::EnvironmentId.eq(environment_id),
                None => alarms::Column::EnvironmentId.is_null(),
            });
        }

        match request.deployment_id {
            _ if per_environment => {}
            Some(deployment_id) => {
                query = query.filter(alarms::Column::DeploymentId.eq(deployment_id));
            }
            None => {
                query = query.filter(alarms::Column::DeploymentId.is_null());
            }
        }

        match request.container_id {
            Some(container_id) => {
                query = query.filter(alarms::Column::ContainerId.eq(container_id));
            }
            None => {
                // Explicitly match NULL so that container-scoped alarms don't
                // suppress deployment-scoped alarms and vice versa.
                query = query.filter(alarms::Column::ContainerId.is_null());
            }
        }

        match request.service_id {
            Some(service_id) => {
                // Scope the cooldown to this service so a database metric alarm
                // on (say) Redis does not suppress an identically-typed alarm on
                // Postgres in the same project. Service-scoped alarms share
                // alarm_type `database_metric_threshold` and have NULL
                // deployment/container, so without this every service in a
                // project would collapse into a single cooldown bucket.
                query = query.filter(alarms::Column::ServiceId.eq(service_id));
            }
            None => {
                query = query.filter(alarms::Column::ServiceId.is_null());
            }
        }

        let count = query.count(self.db.as_ref()).await?;
        Ok(count > 0)
    }

    /// Build the human-readable metadata shown in the alarm notification's
    /// "Details" block.
    ///
    /// The notification renderer simply title-cases each metadata key and prints
    /// the value, so we resolve internal numeric IDs to the names/slugs an
    /// operator actually recognises (project slug, service name, environment
    /// slug) and deliberately omit the raw IDs — they are not actionable in an
    /// email. Each lookup degrades gracefully: if a name can't be resolved we
    /// skip that row rather than fall back to a bare ID.
    async fn build_notification_metadata(
        &self,
        project_id: Option<i32>,
        service_id: Option<i32>,
        environment_id: Option<i32>,
    ) -> HashMap<String, String> {
        let mut metadata: HashMap<String, String> = HashMap::new();

        // Project → slug (preferred) so the reader sees "my-app", not "4".
        // `None` for host/control-plane-wide alarms with no project.
        if let Some(project_id) = project_id {
            if let Ok(Some(project)) = temps_entities::projects::Entity::find_by_id(project_id)
                .one(self.db.as_ref())
                .await
            {
                metadata.insert("project".to_string(), project.slug);
            }
        }

        // Service → "name (type)" e.g. "cache (redis)" so the operator knows
        // exactly which database triggered the alarm.
        if let Some(service_id) = service_id {
            if let Ok(Some(service)) =
                temps_entities::external_services::Entity::find_by_id(service_id)
                    .one(self.db.as_ref())
                    .await
            {
                metadata.insert(
                    "service".to_string(),
                    format!("{} ({})", service.name, service.service_type),
                );
            }
        }

        // Environment → slug, only for deployment-scoped alarms that have one.
        if let Some(env_id) = environment_id {
            if let Ok(Some(env)) = temps_entities::environments::Entity::find_by_id(env_id)
                .one(self.db.as_ref())
                .await
            {
                metadata.insert("environment".to_string(), env.slug);
            }
        }

        metadata
    }

    /// Send notification for a fired alarm (failure is logged, not propagated).
    /// `bypass_backoff` lets it skip the notification backoff.
    async fn send_alarm_notification(
        &self,
        request: &FireAlarmRequest,
        alarm_id: i32,
        bypass_backoff: bool,
    ) {
        let notification = self.alarm_notification(request, bypass_backoff).await;
        if let Err(e) = self
            .notification_service
            .send_notification(notification)
            .await
        {
            error!(
                "Failed to send alarm notification for alarm {}: {}",
                alarm_id, e
            );
        }
    }

    /// The notification announcing `request`'s alarm.
    async fn alarm_notification(
        &self,
        request: &FireAlarmRequest,
        bypass_backoff: bool,
    ) -> NotificationData {
        let mut metadata = self
            .build_notification_metadata(
                request.project_id,
                request.service_id,
                request.environment_id,
            )
            .await;
        // Merge caller-supplied detail (e.g. the OTel metric-alert's metric/value
        // fields and the reserved `_chart_svg` chart) so the channels can render
        // it — the email surfaces the chart, Slack/webhook skip `_`-prefixed keys.
        if let Some(serde_json::Value::Object(extra)) = &request.metadata {
            for (k, v) in extra {
                let s = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                metadata.insert(k.clone(), s);
            }
        }

        NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: request.title.clone(),
            message: request.message.clone(),
            notification_type: request.severity.to_notification_type(),
            priority: request.severity.to_notification_priority(),
            severity: Some(request.severity.as_str().to_string()),
            timestamp: Utc::now(),
            metadata,
            bypass_throttling: bypass_backoff,
        }
    }

    /// Send one ad-hoc digest notification not tied to a single alarm row.
    ///
    /// Used to collapse a burst of alarms (e.g. a per-series cardinality spike
    /// where every series still gets its own alarm via [`Self::fire_alarm_silent`])
    /// into ONE combined notification. Builds the same project-context metadata as
    /// [`Self::send_alarm_notification`] (via [`Self::build_notification_metadata`],
    /// no service/environment scope) and merges caller-supplied `metadata` on top,
    /// applies the same `Critical`-bypasses-throttling rule, and best-effort sends:
    /// a failure is logged, never propagated, so it cannot fail the caller.
    pub async fn send_digest_notification(
        &self,
        project_id: i32,
        severity: AlarmSeverity,
        title: String,
        message: String,
        metadata: Option<serde_json::Value>,
    ) {
        let mut notification_metadata = self
            .build_notification_metadata(Some(project_id), None, None)
            .await;
        // Merge caller-supplied detail (e.g. the digest's fired-series list) so the
        // channels can render it — same mapping as `send_alarm_notification`.
        if let Some(serde_json::Value::Object(extra)) = &metadata {
            for (k, v) in extra {
                let s = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                notification_metadata.insert(k.clone(), s);
            }
        }

        let notification = NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            message,
            notification_type: severity.to_notification_type(),
            priority: severity.to_notification_priority(),
            severity: Some(severity.as_str().to_string()),
            timestamp: Utc::now(),
            metadata: notification_metadata,
            bypass_throttling: severity == AlarmSeverity::Critical,
        };

        if let Err(e) = self
            .notification_service
            .send_notification(notification)
            .await
        {
            error!(
                "Failed to send digest notification for project {}: {}",
                project_id, e
            );
        }
    }

    /// Send recovery notification when an alarm resolves (failure is logged, not propagated)
    /// `detail`, when given, says why it resolved (an automatic recovery).
    ///
    /// An alarm that records the destinations that accepted its failure (see
    /// [`ANNOUNCED_DESTINATIONS`]) sends one recovery to exactly those, each
    /// once. It skips the backoff, which already held back its failure, and
    /// is recorded under its own alarm's key: it answers a delivered page, at
    /// most once per alarm, and an earlier alarm's recovery under the same
    /// title must neither swallow it nor be counted in it. When it recorded
    /// none, no destination heard of the failure and none is told of the
    /// recovery.
    /// Any other alarm recovers once, routed as its normal priority implies
    /// (`warning`). Either way the recovery carries no severity of its own,
    /// so it renders as an ordinary notice, not as a new critical event.
    async fn send_resolved_notification(&self, alarm: &alarms::Model, detail: Option<&str>) {
        let announced = announced_destinations(alarm);
        if announced.as_ref().is_some_and(Vec::is_empty) {
            info!(
                alarm_id = alarm.id,
                "No failure notification of this alarm was delivered; no recovery sent"
            );
            return;
        }
        let key = format!("alarm:{}:resolved", alarm.id);
        let to = announced
            .as_deref()
            .map(|destinations| (destinations, key.as_str()));
        self.send_recovery(alarm, detail, to).await;
    }

    /// Send `alarm`'s recovery to the listed destinations under the given
    /// batch key, or routed as its priority implies when `to` is `None`.
    async fn send_recovery(
        &self,
        alarm: &alarms::Model,
        detail: Option<&str>,
        to: Option<(&[String], &str)>,
    ) {
        let mut metadata = self
            .build_notification_metadata(alarm.project_id, alarm.service_id, alarm.environment_id)
            .await;
        metadata.insert("status".to_string(), "resolved".to_string());

        let reason = detail
            .map(|detail| format!("{detail}\n"))
            .unwrap_or_default();
        let notification = NotificationData {
            id: uuid::Uuid::new_v4().to_string(),
            title: format!("Resolved: {}", alarm.title),
            message: format!(
                "Alarm '{}' has been resolved.\n{reason}Original severity: {}",
                alarm.title, alarm.severity
            ),
            notification_type: NotificationType::Info,
            priority: NotificationPriority::Normal,
            severity: None,
            timestamp: Utc::now(),
            metadata,
            bypass_throttling: false,
        };

        let sent = match to {
            None => {
                self.notification_service
                    .send_notification(notification)
                    .await
            }
            Some((destinations, batch_key)) => {
                let notification = NotificationData {
                    bypass_throttling: true,
                    ..notification
                };
                self.notification_service
                    .send_notification_to(notification, destinations, batch_key)
                    .await
            }
        };
        if let Err(e) = sent {
            error!(
                "Failed to send resolved notification for alarm {}: {}",
                alarm.id, e
            );
        }
    }
}

/// Filters for listing alarms
#[derive(Debug, Default)]
pub struct AlarmFilters {
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub alarm_type: Option<AlarmType>,
    pub status: Option<AlarmStatus>,
    pub severity: Option<AlarmSeverity>,
    /// Only alarms that fired at or after this instant (`--since 24h`).
    pub fired_after: Option<chrono::DateTime<Utc>>,
    /// Only alarms that fired strictly before this instant (`--older-than 7d`).
    pub fired_before: Option<chrono::DateTime<Utc>>,
}

/// The service row a health check read, as it decided a recovery: the
/// alarms close only while the row is still this one.
#[derive(Debug, Clone, Copy)]
pub struct ObservedService<'a> {
    /// Its lifecycle status (`external_services.status`).
    pub status: &'a str,
    /// Its consecutive health failures.
    pub failures: i32,
    /// Its `updated_at`: moved by every lifecycle write (a lost node's
    /// marking and its restore included), so an outage that came and went
    /// since the read no longer matches.
    pub updated_at: chrono::DateTime<Utc>,
}

/// An extra SQL condition over an `alarms` row, with its bound values
/// (`$1`, `$2`, … in `sql`).
struct AlarmCondition {
    sql: String,
    values: Vec<sea_orm::Value>,
}

/// Alarms read and closed at a time by
/// [`AlarmService::resolve_alarms_of_gone_environments`].
const GONE_ENVIRONMENT_BATCH: u64 = 100;

/// An `alarms` row's environment is gone: soft-deleted, or its row deleted
/// (with its project), which clears the alarm's `environment_id`.
fn environment_gone_condition() -> AlarmCondition {
    AlarmCondition {
        sql: "(alarms.environment_id IS NULL OR NOT EXISTS (SELECT 1 FROM environments WHERE \
              environments.id = alarms.environment_id AND environments.deleted_at IS NULL))"
            .to_string(),
        values: Vec::new(),
    }
}

/// An `alarms` row's service is running, counts no failures and has stored
/// a probe in `healthy_statuses` since the alarm fired.
fn recovered_service_condition(healthy_statuses: &[&str]) -> AlarmCondition {
    let placeholders = (1..=healthy_statuses.len())
        .map(|index| format!("${index}"))
        .collect::<Vec<_>>()
        .join(", ");
    AlarmCondition {
        sql: format!(
            "EXISTS (SELECT 1 FROM external_services \
             WHERE external_services.id = alarms.service_id \
             AND external_services.status = 'running' \
             AND external_services.consecutive_health_failures = 0 \
             AND external_services.health_status IN ({placeholders}) \
             AND external_services.last_health_check_at > alarms.fired_at)"
        ),
        values: healthy_statuses
            .iter()
            .map(|status| sea_orm::Value::from(status.to_string()))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::sync::atomic::{AtomicU32, Ordering};
    use temps_core::jobs::QueueError;
    use temps_core::notifications::{EmailMessage, NotificationError};
    use temps_entities::external_services;

    /// The vault alarms are stored and filtered by these names; the alarms
    /// list's type filter parses them back.
    #[test]
    fn vault_alarm_types_round_trip_through_their_stored_names() {
        for (alarm_type, name) in [
            (AlarmType::VaultAccessDenied, "vault_access_denied"),
            (
                AlarmType::VaultCredentialRejected,
                "vault_credential_rejected",
            ),
        ] {
            assert_eq!(alarm_type.as_str(), name);
            assert_eq!(AlarmType::parse_alarm_type(name), Some(alarm_type));
            assert!(!alarm_type.is_node_scoped());
        }
    }

    // ── Test helpers ──────────────────────────────────────────────────

    /// Tracks how many notifications were sent and retains the most recent one
    /// so tests can assert on the rendered metadata (project slug, service name).
    struct TrackingNotificationService {
        send_count: AtomicU32,
        last_notification: std::sync::Mutex<Option<NotificationData>>,
    }

    impl TrackingNotificationService {
        fn new() -> Self {
            Self {
                send_count: AtomicU32::new(0),
                last_notification: std::sync::Mutex::new(None),
            }
        }

        fn send_count(&self) -> u32 {
            self.send_count.load(Ordering::SeqCst)
        }

        fn last_metadata(&self) -> HashMap<String, String> {
            self.last_notification
                .lock()
                .expect("notification mutex poisoned")
                .as_ref()
                .map(|n| n.metadata.clone())
                .unwrap_or_default()
        }
    }

    #[async_trait]
    impl NotificationService for TrackingNotificationService {
        async fn send_notification(
            &self,
            notification: NotificationData,
        ) -> Result<(), NotificationError> {
            self.send_count.fetch_add(1, Ordering::SeqCst);
            *self
                .last_notification
                .lock()
                .expect("notification mutex poisoned") = Some(notification);
            Ok(())
        }
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }

    /// Tracks how many jobs were sent to the queue
    struct TrackingJobQueue {
        send_count: AtomicU32,
    }

    impl TrackingJobQueue {
        fn new() -> Self {
            Self {
                send_count: AtomicU32::new(0),
            }
        }

        fn send_count(&self) -> u32 {
            self.send_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl temps_core::JobQueue for TrackingJobQueue {
        async fn send(&self, _job: Job) -> Result<(), QueueError> {
            self.send_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!("not needed in tests")
        }
    }

    fn sample_alarm(id: i32, alarm_type: &str, severity: &str, status: &str) -> alarms::Model {
        alarms::Model {
            id,
            project_id: Some(1),
            environment_id: Some(1),
            deployment_id: Some(10),
            container_id: Some(100),
            service_id: None,
            alarm_type: alarm_type.to_string(),
            severity: severity.to_string(),
            status: status.to_string(),
            title: format!("Test alarm {}", id),
            message: Some("Test message".to_string()),
            metadata: None,
            fired_at: Utc::now(),
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn sample_fire_request() -> FireAlarmRequest {
        FireAlarmRequest {
            project_id: Some(1),
            environment_id: Some(1),
            deployment_id: Some(10),
            container_id: Some(100),
            service_id: None,
            alarm_type: AlarmType::ContainerRestart,
            severity: AlarmSeverity::Warning,
            title: "Container restarted".to_string(),
            message: "Container xyz restarted 3 times".to_string(),
            metadata: Some(serde_json::json!({"restart_count": 3})),
        }
    }

    // ── Type conversion tests ─────────────────────────────────────────

    #[test]
    fn test_alarm_type_roundtrip() {
        let types = [
            AlarmType::ContainerRestart,
            AlarmType::ContainerOomKilled,
            AlarmType::ContainerCrash,
            AlarmType::HighResponseTime,
            AlarmType::Outage,
            AlarmType::HighCpu,
            AlarmType::HighMemory,
            AlarmType::DeploymentFailed,
            AlarmType::HealthCheckFailed,
            AlarmType::DatabaseMetricThreshold,
            AlarmType::ContainerMetricThreshold,
            AlarmType::DeploymentMetricThreshold,
            AlarmType::NodeMetricThreshold,
            AlarmType::OtelRateLimited,
            AlarmType::ExternalServiceDown,
            AlarmType::BackupFailed,
            AlarmType::TlsRenewalFailed,
            AlarmType::TlsCertExpiring,
            AlarmType::GitProviderConnectionDown,
            AlarmType::ErrorTrackingThreshold,
            AlarmType::VulnerabilityFound,
            AlarmType::DiskSpaceLow,
            AlarmType::NodeOffline,
            AlarmType::NodeFailover,
            AlarmType::NodeResourcePressure,
            AlarmType::TraefikContainerDrift,
            AlarmType::CronJobFailed,
            AlarmType::RuntimeProbeFailed,
            AlarmType::RuntimeMonitoringLost,
            AlarmType::DnsResolverDown,
            AlarmType::DnsSyncStale,
            AlarmType::DnsQueryFailures,
            AlarmType::DnsInternalProxyDown,
            AlarmType::ControlPlaneUnreachable,
            AlarmType::ServiceAddressDrift,
            AlarmType::AddressUnreachable,
        ];

        for t in &types {
            let s = t.as_str();
            let parsed = AlarmType::parse_alarm_type(s);
            assert_eq!(parsed, Some(*t), "Roundtrip failed for {}", s);
        }
    }

    #[test]
    fn test_alarm_type_from_str_unknown() {
        assert_eq!(AlarmType::parse_alarm_type("unknown_type"), None);
        assert_eq!(AlarmType::parse_alarm_type(""), None);
    }

    #[test]
    fn test_alarm_severity_as_str() {
        assert_eq!(AlarmSeverity::Info.as_str(), "info");
        assert_eq!(AlarmSeverity::Warning.as_str(), "warning");
        assert_eq!(AlarmSeverity::Critical.as_str(), "critical");
    }

    #[test]
    fn test_alarm_severity_notification_priority() {
        assert!(matches!(
            AlarmSeverity::Info.to_notification_priority(),
            NotificationPriority::Low
        ));
        assert!(matches!(
            AlarmSeverity::Warning.to_notification_priority(),
            NotificationPriority::High
        ));
        assert!(matches!(
            AlarmSeverity::Critical.to_notification_priority(),
            NotificationPriority::Critical
        ));
    }

    #[test]
    fn test_alarm_severity_notification_type() {
        assert!(matches!(
            AlarmSeverity::Info.to_notification_type(),
            NotificationType::Info
        ));
        assert!(matches!(
            AlarmSeverity::Warning.to_notification_type(),
            NotificationType::Warning
        ));
        assert!(matches!(
            AlarmSeverity::Critical.to_notification_type(),
            NotificationType::Error
        ));
    }

    #[test]
    fn test_alarm_status_as_str() {
        assert_eq!(AlarmStatus::Firing.as_str(), "firing");
        assert_eq!(AlarmStatus::Acknowledged.as_str(), "acknowledged");
        assert_eq!(AlarmStatus::Resolved.as_str(), "resolved");
    }

    #[test]
    fn test_alarm_summary_default() {
        let summary = AlarmSummary::default();
        assert_eq!(summary.total_active, 0);
        assert_eq!(summary.firing, 0);
        assert_eq!(summary.acknowledged, 0);
        assert_eq!(summary.critical, 0);
        assert_eq!(summary.warning, 0);
        assert!(summary.by_type.is_empty());
    }

    #[test]
    fn test_alarm_error_display() {
        let not_found = AlarmError::NotFound {
            alarm_id: 42,
            project_id: Some(7),
        };
        assert_eq!(
            not_found.to_string(),
            "Alarm 42 not found in project Some(7)"
        );

        let db_err = AlarmError::Database {
            operation: "insert alarm".to_string(),
            reason: "connection refused".to_string(),
        };
        assert_eq!(
            db_err.to_string(),
            "Database error while insert alarm: connection refused"
        );

        let notif_err = AlarmError::Notification {
            alarm_id: 1,
            reason: "timeout".to_string(),
        };
        assert_eq!(
            notif_err.to_string(),
            "Notification error for alarm 1: timeout"
        );

        let queue_err = AlarmError::Queue {
            alarm_id: 2,
            reason: "channel closed".to_string(),
        };
        assert_eq!(
            queue_err.to_string(),
            "Queue error for alarm 2: channel closed"
        );
    }

    #[test]
    fn test_alarm_error_from_db_err() {
        let db_err = sea_orm::DbErr::RecordNotFound("alarms".to_string());
        let alarm_err: AlarmError = db_err.into();
        assert!(matches!(alarm_err, AlarmError::Database { .. }));
    }

    // ── AlarmService.fire_alarm tests ─────────────────────────────────

    #[tokio::test]
    async fn test_fire_alarm_success() {
        let alarm = sample_alarm(1, "container_restart", "warning", "firing");

        // Mock: cooldown check (count query returns 0) + insert
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results(vec![vec![alarm.clone()]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service.fire_alarm(sample_fire_request()).await;
        assert!(result.is_ok());
        let alarm_id = result.unwrap();
        assert_eq!(alarm_id, Some(1));

        // Notification and job should be sent
        assert_eq!(notification_service.send_count(), 1);
        assert_eq!(job_queue.send_count(), 1);
    }

    /// The cooldown of an unreachable address is the environment's, whichever
    /// deployment is live; every other alarm keeps its deployment bucket.
    #[tokio::test]
    async fn the_cooldown_of_an_unreachable_address_is_per_environment() {
        async fn cooldown_query(alarm_type: AlarmType) -> String {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([[maplit::btreemap! {
                        "num_items" => sea_orm::Value::BigInt(Some(1)),
                    }]])
                    .into_connection(),
            );
            let service = AlarmService::new(
                db.clone(),
                Arc::new(TrackingNotificationService::new()),
                Arc::new(TrackingJobQueue::new()),
            );
            let fired = service
                .fire_alarm(FireAlarmRequest {
                    environment_id: Some(7),
                    deployment_id: Some(11),
                    alarm_type,
                    ..sample_fire_request()
                })
                .await
                .expect("cooldown check");
            assert_eq!(fired, None, "inside the cooldown");
            drop(service);
            let log = format!(
                "{:?}",
                Arc::try_unwrap(db)
                    .expect("one owner")
                    .into_transaction_log()
            )
            .replace('\\', "");
            // What the query filters on, without the columns it selects.
            log.split_once(" WHERE ")
                .map(|(_, filters)| filters.to_string())
                .expect("a filtered query")
        }

        let route = cooldown_query(AlarmType::AddressUnreachable).await;
        assert!(
            route.contains(r#""alarms"."environment_id" = $"#),
            "{route}"
        );
        assert!(!route.contains("deployment_id"), "{route}");

        let other = cooldown_query(AlarmType::ContainerRestart).await;
        assert!(other.contains(r#""alarms"."deployment_id" = $"#), "{other}");
        assert!(!other.contains("environment_id"), "{other}");
    }

    #[tokio::test]
    async fn test_fire_alarm_suppressed_by_cooldown() {
        // Mock: cooldown check returns count > 0
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(1)),
            }]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service.fire_alarm(sample_fire_request()).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), None, "Should be suppressed by cooldown");

        // No notification or job sent when suppressed
        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
    }

    /// Minimal `external_services` row for notification-metadata resolution.
    fn sample_service(id: i32, name: &str, service_type: &str) -> external_services::Model {
        external_services::Model {
            id,
            name: name.to_string(),
            service_type: service_type.to_string(),
            version: None,
            status: "running".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            slug: Some(name.to_string()),
            config: None,
            node_id: None,
            topology: "standalone".to_string(),
            error_message: None,
            health_status: None,
            last_health_check_at: None,
            last_health_error: None,
            consecutive_health_failures: 0,
            health_metadata: None,
            metrics_enabled: true,
            default_backup_provisioned: false,
            container_name: None,
            created_by_user_id: None,
            continuous_archive_s3_source_id: None,
            continuous_archive_pinned_at: None,
            workload_mode: Default::default(),
            log_ingest_lines_per_sec: None,
            log_ingest_kib_per_sec: None,
            healthcheck_interval_secs: None,
            healthcheck_start_interval_secs: None,
            healthcheck_start_period_secs: None,
            healthcheck_timeout_secs: None,
            healthcheck_retries: None,
            claim_token: None,
            claim_heartbeat_at: None,
        }
    }

    /// A database-metric (service-scoped) fire request: no environment or
    /// deployment, but a `service_id`. Mirrors what `AlertEvaluator` builds for
    /// a Redis/Postgres threshold rule.
    fn service_scoped_fire_request(service_id: i32) -> FireAlarmRequest {
        FireAlarmRequest {
            project_id: Some(4),
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: Some(service_id),
            alarm_type: AlarmType::DatabaseMetricThreshold,
            severity: AlarmSeverity::Warning,
            title: "Metric threshold breached: High memory fragmentation ratio".to_string(),
            message: "redis.memory_fragmentation_ratio is 7.600 (threshold: > 1.500)".to_string(),
            metadata: None,
        }
    }

    #[tokio::test]
    async fn test_service_alarm_notification_uses_names_not_ids() {
        // The alarm row inserted on fire — service-scoped, so no env/deployment.
        let mut alarm = sample_alarm(1, "database_metric_threshold", "warning", "firing");
        alarm.environment_id = None;
        alarm.deployment_id = None;
        alarm.container_id = None;
        alarm.service_id = Some(7);

        // Query order for a service-scoped fire_alarm:
        //   1. cooldown count (0) → not suppressed
        //   2. insert alarm
        //   3. project lookup (build_notification_metadata) — empty: graceful skip
        //   4. service lookup → returns the redis service
        // (no environment lookup: environment_id is None)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results(vec![vec![alarm]])
            .append_query_results(vec![Vec::<temps_entities::projects::Model>::new()])
            .append_query_results(vec![vec![sample_service(7, "cache", "redis")]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service.fire_alarm(service_scoped_fire_request(7)).await;
        assert_eq!(result.unwrap(), Some(1));
        assert_eq!(notification_service.send_count(), 1);

        let metadata = notification_service.last_metadata();

        // The service is resolved to a human-readable "name (type)" so the
        // operator sees WHICH database breached, not just a project number.
        assert_eq!(
            metadata.get("service").map(String::as_str),
            Some("cache (redis)"),
            "notification should name the service: {metadata:?}"
        );

        // Raw numeric IDs must NOT leak into the email DETAILS block.
        for forbidden in ["project_id", "service_id", "alarm_id", "deployment_id"] {
            assert!(
                !metadata.contains_key(forbidden),
                "metadata must not contain raw id key '{forbidden}': {metadata:?}"
            );
        }
    }

    // ── AlarmService.fire_alarm_silent / send_digest_notification ─────

    #[tokio::test]
    async fn test_fire_alarm_silent_persists_alarm_and_job_but_no_notification() {
        let alarm = sample_alarm(1, "deployment_metric_threshold", "warning", "firing");

        // Mock: cooldown check (0) + insert. No project/service lookups occur
        // because the individual notification (which would resolve them) is
        // suppressed by the silent path.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results(vec![vec![alarm]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service.fire_alarm_silent(sample_fire_request()).await;
        assert_eq!(result.unwrap(), Some(1));

        // The alarm row + AlarmFired job still happen (dashboards/webhooks react),
        // but NO individual human notification is sent.
        assert_eq!(
            notification_service.send_count(),
            0,
            "silent fire must not notify"
        );
        assert_eq!(job_queue.send_count(), 1, "AlarmFired job still emitted");
    }

    #[tokio::test]
    async fn test_send_digest_notification_sends_single_merged_notification() {
        // build_notification_metadata does one project lookup; an empty result
        // means it gracefully skips the "project" row. The caller-supplied digest
        // metadata is then merged on top and stringified.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<temps_entities::projects::Model>::new()])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        service
            .send_digest_notification(
                4,
                AlarmSeverity::Warning,
                "12 series of http.latency breached".to_string(),
                "endpoint=/checkout (500)\nand 2 more".to_string(),
                Some(serde_json::json!({
                    "rule_id": 9,
                    "source": "otel_metric_alert_digest",
                })),
            )
            .await;

        // Exactly one notification; no AlarmFired job (a digest isn't one alarm).
        assert_eq!(notification_service.send_count(), 1);
        assert_eq!(job_queue.send_count(), 0);

        let metadata = notification_service.last_metadata();
        assert_eq!(
            metadata.get("source").map(String::as_str),
            Some("otel_metric_alert_digest"),
            "digest metadata must be merged into the notification: {metadata:?}"
        );
        assert_eq!(metadata.get("rule_id").map(String::as_str), Some("9"));
    }

    // ── AlarmService.resolve_alarm tests ──────────────────────────────

    #[tokio::test]
    async fn test_resolve_alarm_success() {
        let alarm = sample_alarm(1, "outage", "critical", "firing");

        // Mock: find alarm + update
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![alarm.clone()]])
            .append_query_results(vec![vec![alarm.clone()]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service.resolve_alarm(1, Some(1)).await;
        assert!(result.is_ok());

        // Should send resolved notification + AlarmResolved job
        assert_eq!(notification_service.send_count(), 1);
        assert_eq!(job_queue.send_count(), 1);
    }

    fn last_sent(notifications: &TrackingNotificationService) -> NotificationData {
        notifications
            .last_notification
            .lock()
            .expect("notification mutex poisoned")
            .clone()
            .expect("a notification was sent")
    }

    /// `fire_alarm` lets a critical notification skip the backoff; one
    /// announced later keeps it (see the `announce` tests below).
    #[tokio::test]
    async fn a_critical_alarm_skips_the_notification_backoff() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results([[sample_alarm(1, "outage", "critical", "firing")]])
            .into_connection();
        let notifications = Arc::new(TrackingNotificationService::new());
        let service = AlarmService::new(
            Arc::new(db),
            notifications.clone(),
            Arc::new(TrackingJobQueue::new()),
        );
        let request = FireAlarmRequest {
            severity: AlarmSeverity::Critical,
            ..sample_fire_request()
        };
        assert_eq!(service.fire_alarm(request).await.expect("fire"), Some(1));
        let sent = last_sent(&notifications);
        assert!(sent.bypass_throttling);
        assert_eq!(sent.severity.as_deref(), Some("critical"));
    }

    /// An alarm fired unannounced is stored owing its notification, with no
    /// destination yet, and reaches job consumers; nothing is sent.
    #[tokio::test]
    async fn an_alarm_fired_unannounced_is_stored_owing_its_notification() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[maplit::btreemap! {
                    "num_items" => sea_orm::Value::BigInt(Some(0)),
                }]])
                .append_query_results([[sample_alarm(1, "cron_job_failed", "critical", "firing")]])
                .into_connection(),
        );
        let notifications = Arc::new(TrackingNotificationService::new());
        let jobs = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(db.clone(), notifications.clone(), jobs.clone());
        let fired = service
            .fire_alarm_unannounced(FireAlarmRequest {
                severity: AlarmSeverity::Critical,
                metadata: Some(serde_json::json!({"cron_monitor_id": 3})),
                ..sample_fire_request()
            })
            .await
            .expect("fire");
        assert_eq!(fired, Some(1));
        assert_eq!(notifications.send_count(), 0);
        assert_eq!(jobs.send_count(), 1);
        drop(service);
        let insert = statements(db)
            .into_iter()
            .find(|(sql, _)| sql.starts_with("INSERT INTO \"alarms\""))
            .expect("the alarm was inserted");
        for expected in [
            r#""_announced_destinations": Array []"#,
            r#""_announcement_due": Object {}"#,
            r#""cron_monitor_id": Number(3)"#,
        ] {
            assert!(insert.1.contains(expected), "{expected} not in: {insert:?}");
        }
    }

    /// An alarm that records the destinations that accepted its failure
    /// sends one recovery to exactly those, each once, under its own alarm's
    /// key; an alarm that records none sends none, and one that does not
    /// track them keeps one recovery routed as warning.
    #[tokio::test]
    async fn a_recovery_reaches_exactly_the_destinations_that_accepted_its_failure() {
        async fn resolve(metadata: Option<serde_json::Value>) -> Vec<Sent> {
            let alarm = alarms::Model {
                metadata,
                ..sample_alarm(1, "cron_job_failed", "critical", "firing")
            };
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![alarm.clone()]])
                .append_query_results(vec![vec![alarm]])
                .into_connection();
            let notifications = Arc::new(RecordingNotificationService::default());
            let service = AlarmService::new(
                Arc::new(db),
                notifications.clone(),
                Arc::new(TrackingJobQueue::new()),
            );
            service.resolve_alarm(1, Some(1)).await.expect("resolve");
            notifications.all()
        }

        let paged = resolve(Some(serde_json::json!({
            "cron_monitor_id": 3,
            ANNOUNCED_DESTINATIONS: ["provider:3", "cloud", "provider:3"],
        })))
        .await;
        assert_eq!(paged.len(), 1, "one recovery: {paged:?}");
        let (sent, to) = &paged[0];
        let (destinations, batch_key) = to.as_ref().expect("sent to listed destinations");
        assert_eq!(
            destinations,
            &vec!["cloud".to_string(), "provider:3".to_string()]
        );
        // Keyed by its alarm: an earlier alarm's recovery under the same
        // title neither holds it back nor is counted in it.
        assert_eq!(batch_key, "alarm:1:resolved");
        assert_eq!(
            sent.severity, None,
            "an all-clear does not render as critical"
        );
        assert!(sent.title.starts_with("Resolved: "), "{sent:?}");
        assert!(sent.bypass_throttling);

        let unheard = resolve(Some(serde_json::json!({
            "cron_monitor_id": 3,
            ANNOUNCED_DESTINATIONS: [],
        })))
        .await;
        assert!(
            unheard.is_empty(),
            "no destination heard of the failure, so none hears of its recovery: {unheard:?}"
        );

        let legacy = resolve(Some(serde_json::json!({"cron_monitor_id": 3}))).await;
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].0.severity, None);
        assert_eq!(legacy[0].1, None, "a plain send, not a listed one");
        assert!(!legacy[0].0.bypass_throttling);
    }

    /// The recovery is routed from the row the resolve wrote, not the one it
    /// read first: an escalation committed in between reached another
    /// destination, and it must hear the all-clear.
    #[tokio::test]
    async fn a_recovery_reaches_a_severity_announced_after_the_resolve_read_the_alarm() {
        let alarm = |announced: serde_json::Value| alarms::Model {
            metadata: Some(serde_json::json!({ ANNOUNCED_DESTINATIONS: announced })),
            ..sample_alarm(1, "cron_job_failed", "critical", "firing")
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[alarm(serde_json::json!(["provider:3"]))]])
            .append_query_results([[alarm(serde_json::json!(["provider:3", "provider:9"]))]])
            .into_connection();
        let notifications = Arc::new(RecordingNotificationService::default());
        let service = AlarmService::new(
            Arc::new(db),
            notifications.clone(),
            Arc::new(TrackingJobQueue::new()),
        );
        service.resolve_alarm(1, Some(1)).await.expect("resolve");
        let sent = notifications.all();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(
            sent[0]
                .1
                .as_ref()
                .map(|(destinations, _)| destinations.clone()),
            Some(vec!["provider:3".to_string(), "provider:9".to_string()])
        );
    }

    /// Answers each tracked send with the next queued outcome, and records
    /// what was sent. Every send also runs `SELECT 'during send'` on `db`:
    /// the mock logs it inside a transaction exactly when one is open.
    struct TrackedNotificationService {
        db: Arc<DatabaseConnection>,
        outcomes: std::sync::Mutex<
            std::collections::VecDeque<Result<TrackedDelivery, NotificationError>>,
        >,
        pages: std::sync::Mutex<Vec<(NotificationData, bool)>>,
        recoveries: std::sync::Mutex<Vec<(Vec<String>, String)>>,
    }

    impl TrackedNotificationService {
        async fn probe(&self) {
            // Its result does not matter, only where it is logged.
            let _ = self
                .db
                .execute(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "SELECT 'during send'",
                ))
                .await;
        }
    }

    #[async_trait]
    impl NotificationService for TrackedNotificationService {
        async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
            panic!("a tracked alarm is not sent untracked");
        }
        async fn send_notification_tracked(
            &self,
            notification: NotificationData,
            counted: bool,
        ) -> Result<TrackedDelivery, NotificationError> {
            self.probe().await;
            self.pages.lock().unwrap().push((notification, counted));
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .expect("an outcome was queued for this send")
        }
        async fn send_notification_to(
            &self,
            _: NotificationData,
            destinations: &[String],
            batch_key: &str,
        ) -> Result<(), NotificationError> {
            self.probe().await;
            self.recoveries
                .lock()
                .unwrap()
                .push((destinations.to_vec(), batch_key.to_string()));
            Ok(())
        }
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }

    /// Every SQL statement the mock connection ran and its values, in order.
    fn statements(db: Arc<DatabaseConnection>) -> Vec<(String, String)> {
        Arc::try_unwrap(db)
            .expect("the service released its handle")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| {
                transaction
                    .statements()
                    .iter()
                    .map(|s| (s.sql.clone(), format!("{:?}", s.values)))
            })
            .collect()
    }

    /// What one [`AlarmService::announce_alarm`] did.
    struct Announced {
        pages: Vec<(NotificationData, bool)>,
        recoveries: Vec<(Vec<String>, String)>,
        statements: Vec<(String, String)>,
    }

    impl Announced {
        /// The values of the write that records who accepted the page.
        fn recorded(&self) -> Option<&str> {
            self.statements
                .iter()
                .find(|(sql, _)| sql.starts_with("UPDATE") && sql.contains("RETURNING id"))
                .map(|(_, values)| values.as_str())
        }
        /// The values of the write that keeps the page owed.
        fn still_owed(&self) -> Option<&str> {
            self.statements
                .iter()
                .find(|(sql, _)| sql.contains("jsonb_set(metadata,'{_announcement_due}'"))
                .map(|(_, values)| values.as_str())
        }
    }

    /// Announce critical alarm 7 as `alarm` reads, with the send ending in
    /// `outcome`. `closed_meanwhile` is the alarm as resolved during the send.
    async fn announce(
        alarm: alarms::Model,
        outcome: Option<Result<TrackedDelivery, NotificationError>>,
        closed_meanwhile: Option<alarms::Model>,
    ) -> Announced {
        let mut mock =
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![alarm]]);
        mock = match closed_meanwhile {
            Some(closed) => mock
                .append_query_results([
                    Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new(),
                ])
                .append_query_results([vec![closed]]),
            None => mock.append_query_results([vec![maplit::btreemap! {
                "id" => sea_orm::Value::Int(Some(7)),
            }]]),
        };
        let db = Arc::new(
            mock.append_exec_results([
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
            ])
            .into_connection(),
        );
        let notifications = Arc::new(TrackedNotificationService {
            db: db.clone(),
            outcomes: std::sync::Mutex::new(outcome.into_iter().collect()),
            pages: Default::default(),
            recoveries: Default::default(),
        });
        let jobs = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(db.clone(), notifications.clone(), jobs.clone());
        // No project or environment: nothing else is read for the message.
        let request = FireAlarmRequest {
            project_id: None,
            environment_id: None,
            severity: AlarmSeverity::Critical,
            ..sample_fire_request()
        };
        service.announce_alarm(7, &request).await.expect("announce");
        assert_eq!(jobs.send_count(), 0, "announcing fires nothing again");
        drop(service);
        let pages = std::mem::take(&mut *notifications.pages.lock().unwrap());
        let recoveries = std::mem::take(&mut *notifications.recoveries.lock().unwrap());
        drop(notifications);
        Announced {
            pages,
            recoveries,
            statements: statements(db),
        }
    }

    /// Open critical alarm 7, owing `due`.
    fn owing_alarm(due: serde_json::Value) -> alarms::Model {
        alarms::Model {
            project_id: None,
            environment_id: None,
            metadata: Some(serde_json::json!({
                ANNOUNCED_DESTINATIONS: [],
                ANNOUNCEMENT_DUE: due,
            })),
            ..sample_alarm(7, "cron_job_failed", "critical", "firing")
        }
    }

    fn accepted_by(destinations: &[&str]) -> Option<Result<TrackedDelivery, NotificationError>> {
        Some(Ok(TrackedDelivery::Accepted(
            destinations.iter().map(|key| key.to_string()).collect(),
        )))
    }

    /// Of two destinations a critical page was routed to, only the one that
    /// accepted it is recorded, so the one that refused it, or one added
    /// after it, gets no all-clear. The page keeps the backoff.
    #[tokio::test]
    async fn only_the_destinations_that_accepted_a_page_are_recorded_for_its_recovery() {
        // provider:2 was routed the page too, and returned an error.
        let announced = announce(
            owing_alarm(serde_json::json!({})),
            accepted_by(&["provider:1"]),
            None,
        )
        .await;
        let (page, counted) = &announced.pages[0];
        assert_eq!(announced.pages.len(), 1);
        assert_eq!(page.severity.as_deref(), Some("critical"));
        assert!(!page.bypass_throttling, "a relapse keeps the backoff");
        assert!(!counted);
        let recorded = announced.recorded().expect("recorded");
        assert!(
            recorded.contains(r#"Array [String("provider:1")]"#),
            "{recorded}"
        );
        assert!(announced.still_owed().is_none());
        assert!(announced.recoveries.is_empty());
    }

    /// A page nobody accepted, whatever the reason, is not recorded as
    /// announced: the alarm still owes it, at once after the first attempt
    /// and later after more, and a throttled one when the backoff ends.
    #[tokio::test]
    async fn a_page_nobody_accepted_stays_owed() {
        let due_after = |announced: &Announced| -> AnnouncementDue {
            assert_eq!(announced.pages.len(), 1);
            assert!(announced.recorded().is_none(), "{:?}", announced.statements);
            let values = announced.still_owed().expect("still owed");
            let field = |name: &str| {
                let rest = values.split(&format!("\"{name}\": ")).nth(1).unwrap();
                rest.split([',', '}']).next().unwrap().to_string()
            };
            AnnouncementDue {
                attempts: field("attempts")
                    .trim_start_matches("Number(")
                    .trim_end_matches(')')
                    .parse()
                    .unwrap(),
                counted: field("counted").contains("true"),
                retry_at: field("retry_at").split('"').nth(1).unwrap().parse().ok(),
            }
        };
        let failed = || {
            Some(Err(NotificationError::SendError(
                "load the previous notification: pool timed out".into(),
            )))
        };
        let first = due_after(&announce(owing_alarm(serde_json::json!({})), failed(), None).await);
        assert_eq!(first.attempts, 1);
        assert!(!first.counted);
        assert!(
            first.retry_at.unwrap() <= Utc::now(),
            "the next sweep retries"
        );

        let refused = due_after(
            &announce(
                owing_alarm(serde_json::json!({"attempts": 3})),
                Some(Ok(TrackedDelivery::Undelivered)),
                None,
            )
            .await,
        );
        assert_eq!(refused.attempts, 4);
        let wait = refused.retry_at.unwrap() - Utc::now();
        assert!(
            wait > Duration::seconds(110) && wait <= Duration::seconds(120),
            "{wait}"
        );

        let until = Utc::now() + Duration::minutes(12);
        let throttled = due_after(
            &announce(
                owing_alarm(serde_json::json!({})),
                Some(Ok(TrackedDelivery::Throttled { until })),
                None,
            )
            .await,
        );
        assert_eq!(throttled.retry_at, Some(until));
        assert!(throttled.counted, "its retry must not count it again");

        let retried = announce(
            owing_alarm(serde_json::json!({"counted": true})),
            accepted_by(&["cloud"]),
            None,
        )
        .await;
        assert!(retried.pages[0].1, "the retry says it was counted");
    }

    /// Retries of a page nobody accepts slow down to one an hour.
    #[test]
    fn undelivered_retries_back_off_to_an_hour() {
        let now = Utc::now();
        let mut due = AnnouncementDue::default();
        let mut waits = Vec::new();
        for _ in 0..12 {
            due = due.after_undelivered(now);
            waits.push((due.retry_at.unwrap() - now).num_seconds());
        }
        assert_eq!(
            waits,
            [0, 30, 60, 120, 240, 480, 960, 1920, 3600, 3600, 3600, 3600]
        );
    }

    /// Nobody is paged for an alarm that was resolved, silenced or raised
    /// to another severity since the sweep listed it, that owes nothing, or
    /// that is not due yet. A silenced one stops owing its page.
    #[tokio::test]
    async fn an_alarm_that_no_longer_owes_a_page_is_not_announced() {
        let owing = || owing_alarm(serde_json::json!({}));
        let quiet = [
            alarms::Model {
                status: "resolved".into(),
                ..owing()
            },
            alarms::Model {
                severity: "warning".into(),
                ..owing()
            },
            alarms::Model {
                metadata: Some(serde_json::json!({ANNOUNCED_DESTINATIONS: ["cloud"]})),
                ..owing()
            },
            owing_alarm(serde_json::json!({"retry_at": Utc::now() + Duration::minutes(5)})),
        ];
        for alarm in quiet {
            let announced = announce(alarm.clone(), None, None).await;
            assert!(announced.pages.is_empty(), "{alarm:?}");
            assert_eq!(announced.statements.len(), 1, "only read: {alarm:?}");
        }
        let silenced = announce(
            alarms::Model {
                silenced_until: Some(Utc::now() + Duration::hours(1)),
                ..owing()
            },
            None,
            None,
        )
        .await;
        assert!(silenced.pages.is_empty());
        assert!(
            silenced.statements[1]
                .0
                .contains("metadata=metadata-'_announcement_due'"),
            "{:?}",
            silenced.statements
        );
    }

    /// Delivery waits on other servers and needs its own connections, so it
    /// runs with no transaction open.
    #[tokio::test]
    async fn no_transaction_is_open_while_a_page_is_sent() {
        let announced = announce(
            owing_alarm(serde_json::json!({})),
            accepted_by(&["cloud"]),
            None,
        )
        .await;
        let run: Vec<&str> = announced
            .statements
            .iter()
            .map(|(sql, _)| sql.as_str())
            .collect();
        assert!(run.contains(&"SELECT 'during send'"), "{run:?}");
        assert!(!run.contains(&"BEGIN"), "{run:?}");
    }

    /// An alarm resolved while its page was being sent sent its recovery
    /// before anyone was recorded: the write that records them finds it
    /// closed, and the all-clear follows to exactly those just paged.
    #[tokio::test]
    async fn an_alarm_resolved_during_its_page_still_sends_the_all_clear() {
        let closed = alarms::Model {
            status: "resolved".into(),
            ..owing_alarm(serde_json::json!({}))
        };
        let announced = announce(
            owing_alarm(serde_json::json!({})),
            accepted_by(&["provider:1"]),
            Some(closed),
        )
        .await;
        assert_eq!(announced.pages.len(), 1);
        assert_eq!(
            announced.recoveries,
            vec![(
                vec!["provider:1".to_string()],
                "alarm:7:resolved:late".to_string()
            )]
        );
        let record = announced
            .statements
            .iter()
            .find(|(sql, _)| sql.contains("RETURNING id"))
            .expect("the record was attempted");
        assert!(
            record.0.contains("status IN ('firing','acknowledged')"),
            "{record:?}"
        );
    }

    /// A bulk action selects its alarms without a lock, so the write
    /// re-applies the filter: an alarm raised to critical since the select
    /// is not resolved by a warning-only bulk resolve.
    #[tokio::test]
    async fn a_bulk_action_rechecks_its_filter_in_the_write() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[maplit::btreemap! {
                    "num_items" => sea_orm::Value::BigInt(Some(1)),
                }]])
                .append_query_results([[maplit::btreemap! {
                    "id" => sea_orm::Value::Int(Some(4)),
                }]])
                .append_query_results([Vec::<alarms::Model>::new()])
                .append_query_results([[maplit::btreemap! {
                    "num_items" => sea_orm::Value::BigInt(Some(1)),
                }]])
                .into_connection(),
        );
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        let outcome = service
            .bulk_update_alarms(
                Some(1),
                BulkAlarmSelector::Matching(AlarmFilters {
                    severity: Some(AlarmSeverity::Warning),
                    ..Default::default()
                }),
                BulkAlarmAction::Resolve,
                9,
            )
            .await
            .expect("bulk resolve");
        assert!(
            outcome.updated_ids.is_empty(),
            "the raised alarm was left alone"
        );
        drop(service);
        let statements = statements(db);
        let update = statements
            .iter()
            .map(|(sql, _)| sql)
            .find(|sql| sql.starts_with("UPDATE \"alarms\""))
            .expect("the guarded update ran");
        assert!(update.contains(r#""severity" = "#), "{update}");
    }

    /// A notification and, for a send to listed destinations, those and its
    /// batch key.
    type Sent = (NotificationData, Option<(Vec<String>, String)>);

    /// Records every notification sent, in order.
    #[derive(Default)]
    struct RecordingNotificationService(std::sync::Mutex<Vec<Sent>>);

    impl RecordingNotificationService {
        fn all(&self) -> Vec<Sent> {
            self.0.lock().expect("notification mutex poisoned").clone()
        }
    }

    #[async_trait]
    impl NotificationService for RecordingNotificationService {
        async fn send_notification(
            &self,
            notification: NotificationData,
        ) -> Result<(), NotificationError> {
            self.0
                .lock()
                .expect("notification mutex poisoned")
                .push((notification, None));
            Ok(())
        }
        async fn send_notification_to(
            &self,
            notification: NotificationData,
            destinations: &[String],
            batch_key: &str,
        ) -> Result<(), NotificationError> {
            self.0.lock().expect("notification mutex poisoned").push((
                notification,
                Some((destinations.to_vec(), batch_key.to_string())),
            ));
            Ok(())
        }
        async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn test_resolve_alarm_not_found() {
        // Mock: find returns empty
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service.resolve_alarm(999, Some(1)).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            AlarmError::NotFound {
                alarm_id: 999,
                project_id: Some(1)
            }
        ));

        // No notification or job sent
        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
    }

    #[tokio::test]
    async fn test_resolve_alarm_already_resolved_is_noop() {
        let alarm = sample_alarm(1, "outage", "critical", "resolved");

        // Mock: find returns already-resolved alarm
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![alarm]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service.resolve_alarm(1, Some(1)).await;
        assert!(result.is_ok());

        // No notification or job: it was already resolved
        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
    }

    // ── AlarmService.resolve_alarms_by_type tests ─────────────────────

    #[tokio::test]
    async fn test_resolve_alarms_by_type_resolves_all_firing() {
        let alarm1 = sample_alarm(1, "outage", "critical", "firing");
        let alarm2 = sample_alarm(2, "outage", "warning", "firing");

        // Mock:
        // 1. SELECT to find firing alarms of type outage
        // 2. batch UPDATE exec (inside transaction begin/commit)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![alarm1.clone(), alarm2.clone()]])
            // batch UPDATE inside transaction
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 2,
            }])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service
            .resolve_alarms_by_type(1, 10, AlarmType::Outage)
            .await;
        assert!(result.is_ok(), "expected Ok, got {:?}", result.err());
        let resolved_ids = result.unwrap();
        assert_eq!(resolved_ids.len(), 2);
        assert!(resolved_ids.contains(&1));
        assert!(resolved_ids.contains(&2));

        // 2 notifications + 2 jobs (one per resolved alarm)
        assert_eq!(notification_service.send_count(), 2);
        assert_eq!(job_queue.send_count(), 2);
    }

    #[tokio::test]
    async fn test_resolve_alarms_by_type_none_firing() {
        // Mock: find returns no firing alarms — no transaction or exec needed
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let result = service
            .resolve_alarms_by_type(1, 10, AlarmType::Outage)
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());

        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
    }

    // ── AlarmService.resolve_alarms_by_scope tests ────────────────────

    /// Scope fields left `None` must match NULL columns, so a service-scoped
    /// resolve cannot reach another scope's alarm of the same type.
    #[tokio::test]
    async fn test_resolve_alarms_by_scope_resolves_service_scoped_alarm() {
        let mut alarm = sample_alarm(7, "external_service_down", "critical", "firing");
        alarm.project_id = None;
        alarm.environment_id = None;
        alarm.deployment_id = None;
        alarm.container_id = None;
        alarm.service_id = Some(5);

        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![alarm]])
                .append_query_results([closed_ids(&[7])])
                .into_connection(),
        );
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service =
            AlarmService::new(db.clone(), notification_service.clone(), job_queue.clone());

        let resolved = service
            .resolve_alarms_by_scope(
                None,
                None,
                None,
                None,
                Some(5),
                AlarmType::ExternalServiceDown,
            )
            .await
            .expect("scope resolve succeeds");

        assert_eq!(resolved, vec![7]);
        assert_eq!(notification_service.send_count(), 1);
        assert_eq!(job_queue.send_count(), 1);

        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("the service released its handle")
            .into_transaction_log();
        let select = &log[0].statements()[0].sql;
        for expected in [
            r#""project_id" IS NULL"#,
            r#""environment_id" IS NULL"#,
            r#""deployment_id" IS NULL"#,
            r#""container_id" IS NULL"#,
            r#""service_id" = "#,
        ] {
            assert!(select.contains(expected), "{expected} not in: {select}");
        }
    }

    #[tokio::test]
    async fn test_resolve_alarms_by_scope_none_firing() {
        // No transaction or exec is queued: reaching either would fail the call.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let resolved = service
            .resolve_alarms_by_scope(Some(1), Some(2), Some(3), Some(4), None, AlarmType::Outage)
            .await
            .expect("nothing to resolve is not an error");

        assert!(resolved.is_empty());
        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
    }

    #[tokio::test]
    async fn test_resolve_environment_alarms_closes_that_environments_alarms_of_any_deployment() {
        let alarm = sample_alarm(11, "deployment_failed", "critical", "acknowledged");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![alarm]])
                .append_query_results([closed_ids(&[11])])
                .into_connection(),
        );
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service =
            AlarmService::new(db.clone(), notification_service.clone(), job_queue.clone());

        let resolved = service
            .resolve_environment_alarms(1, 2, AlarmType::DeploymentFailed)
            .await
            .expect("environment resolve succeeds");

        assert_eq!(resolved, vec![11]);
        assert_eq!(job_queue.send_count(), 1, "one AlarmResolved job");
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("the service released its handle")
            .into_transaction_log();
        let select = &log[0].statements()[0].sql;
        for expected in [
            r#""project_id" = "#,
            r#""environment_id" = "#,
            r#""alarm_type" = "#,
        ] {
            assert!(select.contains(expected), "{expected} not in: {select}");
        }
        assert!(
            !select.contains(r#""alarms"."deployment_id" ="#),
            "any deployment of the environment: {select}"
        );
        assert!(
            format!("{:?}", log[0]).contains("acknowledged"),
            "acknowledged alarms close too"
        );
    }

    /// A service's down alarms close on its recovery whichever project they
    /// were scoped to and even once acknowledged, and a deleted service's
    /// by the ID its alarms recorded.
    #[tokio::test]
    async fn test_resolve_service_alarms_ignores_project_and_acknowledgement() {
        let mut alarm = sample_alarm(12, "external_service_down", "critical", "acknowledged");
        alarm.service_id = Some(7);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![alarm]])
                .append_query_results([closed_ids(&[12])])
                .into_connection(),
        );
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            job_queue.clone(),
        );

        let resolved = service
            .resolve_service_alarms(7, AlarmType::ExternalServiceDown)
            .await
            .expect("resolve succeeds");

        assert_eq!(resolved, vec![12]);
        assert_eq!(job_queue.send_count(), 1, "one AlarmResolved job");
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("the service released its handle")
            .into_transaction_log();
        let statement = &log[0].statements()[0];
        let select = &statement.sql;
        let values = format!("{:?}", statement.values);
        for expected in [
            r#""alarms"."service_id" = "#,
            r#""alarms"."service_id" IS NULL"#,
            "metadata->>'service_id' = ",
            r#""alarms"."alarm_type" = "#,
        ] {
            assert!(select.contains(expected), "{expected} not in: {select}");
        }
        for expected in ["acknowledged", "firing", "String(Some(\"7\"))"] {
            assert!(values.contains(expected), "{expected} not in: {values}");
        }
        assert!(
            !select.contains(r#""alarms"."project_id" ="#)
                && !select.contains(r#""alarms"."project_id" IS"#),
            "whichever project: {select}"
        );
    }

    #[tokio::test]
    async fn test_resolve_environment_alarms_surfaces_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".into())])
            .into_connection();
        let service = AlarmService::new(
            Arc::new(db),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        let error = service
            .resolve_environment_alarms(1, 2, AlarmType::DeploymentFailed)
            .await
            .expect_err("a database error is returned");
        assert!(error.to_string().contains("connection lost"), "{error}");
    }

    // ── AlarmService runtime health alarm tests ───────────────────────

    fn runtime_fire_request(alarm_type: AlarmType) -> FireAlarmRequest {
        FireAlarmRequest {
            alarm_type,
            severity: AlarmSeverity::Critical,
            ..sample_fire_request()
        }
    }

    #[tokio::test]
    async fn test_fire_runtime_alarm_ignores_other_alarm_types() {
        // The mock has no results queued, so any query would return an error.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let fired = service
            .fire_runtime_alarm(
                sample_fire_request(),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                1,
            )
            .await
            .expect("other alarm types are ignored, not rejected");

        assert_eq!(fired, None);
        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
    }

    #[tokio::test]
    async fn test_fire_runtime_alarm_inserted_row_notifies_and_emits() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "id" => sea_orm::Value::Int(Some(55)),
            }]])
            .into_connection();
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let fired = service
            .fire_runtime_alarm(
                runtime_fire_request(AlarmType::RuntimeProbeFailed),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                1,
            )
            .await
            .expect("insert succeeds");

        assert_eq!(fired, Some(55));
        assert_eq!(notification_service.send_count(), 1);
        assert_eq!(job_queue.send_count(), 1);
    }

    /// The insert selects from the outbox and coordinator lease, so no row
    /// means the event is stale or already delivered: stay silent.
    #[tokio::test]
    async fn test_fire_runtime_alarm_no_row_stays_silent() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
            .into_connection();
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        let fired = service
            .fire_runtime_alarm(
                runtime_fire_request(AlarmType::RuntimeMonitoringLost),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                uuid::Uuid::new_v4(),
                1,
            )
            .await
            .expect("a stale event is not an error");

        assert_eq!(fired, None);
        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
    }

    #[tokio::test]
    async fn test_resolve_runtime_assignment_ignores_other_alarm_types() {
        // The mock has no results queued, so any query would return an error.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        service
            .resolve_runtime_assignment("assignment-1", AlarmType::Outage)
            .await
            .expect("other alarm types are ignored, not rejected");

        assert_eq!(notification_service.send_count(), 0);
        assert_eq!(job_queue.send_count(), 0);
    }

    #[tokio::test]
    async fn test_resolve_runtime_assignment_notifies_per_resolved_alarm() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![
                sample_alarm(8, "runtime_probe_failed", "critical", "resolved"),
                sample_alarm(9, "runtime_probe_failed", "critical", "resolved"),
            ]])
            .into_connection();
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(
            Arc::new(db),
            notification_service.clone(),
            job_queue.clone(),
        );

        service
            .resolve_runtime_assignment("assignment-1", AlarmType::RuntimeProbeFailed)
            .await
            .expect("resolve succeeds");

        assert_eq!(notification_service.send_count(), 2);
        assert_eq!(job_queue.send_count(), 2);
    }

    // ── AlarmService.acknowledge_alarm tests ──────────────────────────

    #[tokio::test]
    async fn test_acknowledge_alarm_success() {
        let alarm = sample_alarm(1, "high_cpu", "warning", "firing");

        // Mock: find + update
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![alarm.clone()]])
            .append_query_results(vec![vec![alarm.clone()]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue);

        let result = service.acknowledge_alarm(1, Some(1), 42).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_acknowledge_alarm_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue);

        let result = service.acknowledge_alarm(999, Some(1), 42).await;
        assert!(matches!(
            result.unwrap_err(),
            AlarmError::NotFound {
                alarm_id: 999,
                project_id: Some(1)
            }
        ));
    }

    #[tokio::test]
    async fn test_acknowledge_already_resolved_is_noop() {
        let alarm = sample_alarm(1, "high_cpu", "warning", "resolved");

        // Mock: find only (no update since it's already resolved)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![alarm]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue);

        let result = service.acknowledge_alarm(1, Some(1), 42).await;
        assert!(result.is_ok()); // noop, no error
    }

    // ── AlarmService.silence_alarm tests ───────────────────────────────

    #[tokio::test]
    async fn test_silence_alarm_success() {
        let alarm = sample_alarm(1, "high_cpu", "warning", "firing");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![alarm.clone()]])
            .append_query_results(vec![vec![alarm]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue);

        let result = service.silence_alarm(1, Some(1), Duration::hours(24)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_silence_alarm_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue);

        let result = service
            .silence_alarm(999, Some(1), Duration::hours(24))
            .await;
        assert!(matches!(
            result.unwrap_err(),
            AlarmError::NotFound {
                alarm_id: 999,
                project_id: Some(1)
            }
        ));
    }

    /// Silencing an already-resolved alarm is a no-op — there's nothing left
    /// to mute, matching `acknowledge_alarm`'s behavior for the same case.
    #[tokio::test]
    async fn test_silence_already_resolved_is_noop() {
        let alarm = sample_alarm(1, "high_cpu", "warning", "resolved");

        // Mock: find only (no update since it's already resolved)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![alarm]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue);

        let result = service.silence_alarm(1, Some(1), Duration::hours(24)).await;
        assert!(result.is_ok()); // noop, no error
    }

    /// The whole point of silencing: a still-silenced alarm must suppress a
    /// new fire of the same (project, type, deployment, container, service)
    /// scope, even when its `fired_at` is long outside the normal cooldown
    /// window — `is_in_cooldown`'s `Condition::any()` treats an unexpired
    /// `silenced_until` as an independent hit alongside the `fired_at` check.
    #[tokio::test]
    async fn test_fire_alarm_suppressed_by_active_silence() {
        // Mock: cooldown check returns count > 0 (the silenced row matches
        // via `silenced_until > now`, regardless of `fired_at`).
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(1)),
            }]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(Arc::new(db), notification_service.clone(), job_queue);

        let result = service.fire_alarm(sample_fire_request()).await;
        assert_eq!(
            result.unwrap(),
            None,
            "an active silence must suppress the new fire, same as an ordinary cooldown hit"
        );
        assert_eq!(notification_service.send_count(), 0);
    }

    // ── AlarmService.list_alarms tests ────────────────────────────────

    #[tokio::test]
    async fn test_list_alarms_paginated() {
        let alarms = vec![
            sample_alarm(2, "outage", "critical", "firing"),
            sample_alarm(1, "container_restart", "warning", "firing"),
        ];

        // Mock: count query + fetch page
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(5)),
            }]])
            .append_query_results(vec![alarms])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue);

        let (items, total) = service
            .list_alarms(Some(1), AlarmFilters::default(), 1, 20)
            .await
            .unwrap();

        assert_eq!(total, 5);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, 2);
        assert_eq!(items[1].id, 1);
    }

    #[tokio::test]
    async fn test_list_alarms_page_size_capped_at_100() {
        // Even if we request 500, it should be capped at 100
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue);

        let result = service
            .list_alarms(Some(1), AlarmFilters::default(), 1, 500)
            .await;
        assert!(result.is_ok());
    }

    // ── Cooldown configuration tests ──────────────────────────────────

    #[test]
    fn test_with_cooldown_configures_duration() {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service, job_queue)
            .with_cooldown(chrono::Duration::minutes(15));

        assert_eq!(service.cooldown, chrono::Duration::minutes(15));
    }

    // ── FireAlarmRequest construction tests ───────────────────────────

    #[test]
    fn test_fire_alarm_request_metadata_serialization() {
        let request = sample_fire_request();
        assert!(request.metadata.is_some());
        let meta = request.metadata.unwrap();
        assert_eq!(meta["restart_count"], 3);
    }

    // ── Critical severity bypasses notification throttling ────────────

    #[tokio::test]
    async fn test_fire_critical_alarm_bypasses_throttling() {
        let alarm = sample_alarm(1, "container_oom_killed", "critical", "firing");

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results(vec![vec![alarm]])
            .into_connection();

        let notification_service = Arc::new(TrackingNotificationService::new());
        let job_queue = Arc::new(TrackingJobQueue::new());

        let service = AlarmService::new(Arc::new(db), notification_service.clone(), job_queue);

        let mut request = sample_fire_request();
        request.severity = AlarmSeverity::Critical;
        request.alarm_type = AlarmType::ContainerOomKilled;

        let result = service.fire_alarm(request).await;
        assert!(result.is_ok());
        assert_eq!(notification_service.send_count(), 1);
    }

    /// CodeRabbit on #2287, against a real database: the sweep closes only
    /// the down alarms of a deleted service. An alarm whose service still
    /// exists, or one that names no service at all (written before alarms
    /// recorded it), stays open; recording the service before deletion lets
    /// an older alarm be matched once the foreign key clears it.
    #[tokio::test]
    async fn only_the_down_alarms_of_deleted_services_are_swept() {
        use sea_orm::{ActiveModelTrait, EntityTrait};
        use temps_entities::external_services;
        let Some(fixture) =
            test_support::alarm_db("only_the_down_alarms_of_deleted_services_are_swept").await
        else {
            return;
        };
        let db = fixture.db.clone();
        let service = |name: &str| external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("standalone".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let live = service("live-db").insert(db.as_ref()).await.expect("live");
        let doomed = service("doomed-db")
            .insert(db.as_ref())
            .await
            .expect("doomed");
        let down = |service_id: Option<i32>, metadata: Option<serde_json::Value>| {
            let now = Utc::now();
            alarms::ActiveModel {
                service_id: Set(service_id),
                alarm_type: Set(AlarmType::ExternalServiceDown.as_str().to_string()),
                severity: Set("critical".to_string()),
                status: Set("firing".to_string()),
                title: Set("Service down".to_string()),
                metadata: Set(metadata),
                fired_at: Set(now),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
        };
        // An alarm about a live service written before `service_id` existed.
        let legacy_live = down(None, None).insert(db.as_ref()).await.expect("legacy");
        // One naming a live service in its metadata, with the column cleared.
        let named_live = down(None, Some(serde_json::json!({ "service_id": live.id })))
            .insert(db.as_ref())
            .await
            .expect("named live");
        // An older alarm of the service about to be deleted: no metadata id.
        let older = down(
            Some(doomed.id),
            Some(serde_json::json!({ "service_name": "doomed-db" })),
        )
        .insert(db.as_ref())
        .await
        .expect("older");

        assert_eq!(
            fixture
                .service
                .record_service_in_alarms(doomed.id, AlarmType::ExternalServiceDown)
                .await
                .expect("record"),
            1
        );
        external_services::Entity::delete_by_id(doomed.id)
            .exec(db.as_ref())
            .await
            .expect("delete the service");

        let closed = fixture
            .service
            .resolve_alarms_of_deleted_services(AlarmType::ExternalServiceDown)
            .await
            .expect("sweep");
        assert_eq!(closed, vec![older.id]);
        for kept in [legacy_live.id, named_live.id] {
            assert_eq!(fixture.reload(kept).await.status, "firing");
        }
        let older = fixture.reload(older.id).await;
        assert_eq!(older.status, "resolved");
        assert_eq!(
            older.metadata.as_ref().and_then(|m| m.get("service_name")),
            Some(&serde_json::json!("doomed-db")),
            "recording the service keeps the rest of the metadata"
        );
    }

    /// CodeRabbit on #2287, against a real database: a down alarm is closed
    /// once its running service has been probed healthy since it fired with
    /// no failure counted, and only then.
    #[tokio::test]
    async fn only_down_alarms_outlived_by_a_healthy_probe_are_swept() {
        use sea_orm::ActiveModelTrait;
        let Some(fixture) =
            test_support::alarm_db("only_down_alarms_outlived_by_a_healthy_probe_are_swept").await
        else {
            return;
        };
        let db = fixture.db.clone();
        let fired = Utc::now() - chrono::Duration::minutes(5);
        let service = |name: &str, failures: i32, health: &str, checked: chrono::DateTime<Utc>| {
            external_services::ActiveModel {
                name: Set(name.to_string()),
                service_type: Set("postgres".to_string()),
                status: Set("running".to_string()),
                topology: Set("standalone".to_string()),
                consecutive_health_failures: Set(failures),
                health_status: Set(Some(health.to_string())),
                last_health_check_at: Set(Some(checked)),
                created_at: Set(fired),
                updated_at: Set(fired),
                ..Default::default()
            }
        };
        let later = Utc::now();
        let recovered = service("recovered-db", 0, "operational", later);
        let still_failing = service("failing-db", 3, "down", later);
        let not_probed_since = service(
            "quiet-db",
            0,
            "operational",
            fired - chrono::Duration::minutes(1),
        );
        let mut alarm_ids = Vec::new();
        for service in [recovered, still_failing, not_probed_since] {
            let service = service.insert(db.as_ref()).await.expect("service");
            let alarm = alarms::ActiveModel {
                service_id: Set(Some(service.id)),
                alarm_type: Set(AlarmType::ExternalServiceDown.as_str().to_string()),
                severity: Set("critical".to_string()),
                status: Set("firing".to_string()),
                title: Set("Service down".to_string()),
                fired_at: Set(fired),
                created_at: Set(fired),
                updated_at: Set(fired),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("alarm");
            alarm_ids.push(alarm.id);
        }

        let healthy = ["operational", "degraded"];
        let open = fixture
            .service
            .open_alarms_of_recovered_services(AlarmType::ExternalServiceDown, &healthy)
            .await
            .expect("read");
        assert_eq!(
            open.iter().map(|alarm| alarm.id).collect::<Vec<_>>(),
            vec![alarm_ids[0]]
        );
        let closed = fixture
            .service
            .resolve_alarms_if_service_recovered(open, AlarmType::ExternalServiceDown, &healthy)
            .await
            .expect("close");
        assert_eq!(closed, vec![alarm_ids[0]]);
        assert_eq!(fixture.reload(alarm_ids[0]).await.status, "resolved");
        assert_eq!(fixture.reload(alarm_ids[1]).await.status, "firing");
        assert_eq!(fixture.reload(alarm_ids[2]).await.status, "firing");
    }

    /// CodeRabbit on #2287, against a real database: an alarm read as
    /// outlived is not closed if its service failed again before the close
    /// (an on-demand check stored a failure in between), nor if its node
    /// was lost again (the service is `unavailable`).
    #[tokio::test]
    async fn a_down_alarm_is_not_closed_once_its_service_fails_again() {
        use sea_orm::{ActiveModelTrait, EntityTrait};
        let Some(fixture) =
            test_support::alarm_db("a_down_alarm_is_not_closed_once_its_service_fails_again").await
        else {
            return;
        };
        let db = fixture.db.clone();
        let fired = Utc::now() - chrono::Duration::minutes(5);
        let healthy = ["operational", "degraded"];
        for (name, relapse) in [("failing-again-db", "failed"), ("lost-again-db", "lost")] {
            let service = external_services::ActiveModel {
                name: Set(name.to_string()),
                service_type: Set("postgres".to_string()),
                status: Set("running".to_string()),
                topology: Set("standalone".to_string()),
                health_status: Set(Some("operational".to_string())),
                last_health_check_at: Set(Some(Utc::now())),
                created_at: Set(fired),
                updated_at: Set(fired),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("service");
            let alarm = alarms::ActiveModel {
                service_id: Set(Some(service.id)),
                alarm_type: Set(AlarmType::ExternalServiceDown.as_str().to_string()),
                severity: Set("critical".to_string()),
                status: Set("firing".to_string()),
                title: Set("Service down".to_string()),
                fired_at: Set(fired),
                created_at: Set(fired),
                updated_at: Set(fired),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("alarm");
            let open = fixture
                .service
                .open_alarms_of_recovered_services(AlarmType::ExternalServiceDown, &healthy)
                .await
                .expect("read");
            assert!(open.iter().any(|open| open.id == alarm.id), "{relapse}");

            let mut changed: external_services::ActiveModel =
                external_services::Entity::find_by_id(service.id)
                    .one(db.as_ref())
                    .await
                    .expect("load")
                    .expect("service")
                    .into();
            if relapse == "failed" {
                changed.consecutive_health_failures = Set(1);
                changed.health_status = Set(Some("down".to_string()));
            } else {
                changed.status = Set("unavailable".to_string());
            }
            changed.update(db.as_ref()).await.expect("relapse");

            let closed = fixture
                .service
                .resolve_alarms_if_service_recovered(open, AlarmType::ExternalServiceDown, &healthy)
                .await
                .expect("close");
            assert!(!closed.contains(&alarm.id), "{relapse}: {closed:?}");
            assert_eq!(fixture.reload(alarm.id).await.status, "firing", "{relapse}");
        }
    }

    /// CodeRabbit on #2287, against a real database: a recovery a health
    /// check observed closes the service's down alarms only while the row
    /// still reads as the check saw it. Once failover marked it `unavailable`
    /// (and raised that outage's alarm), the stale recovery closes nothing.
    #[tokio::test]
    async fn an_observed_recovery_closes_nothing_once_the_service_changed() {
        use sea_orm::ActiveModelTrait;
        let Some(fixture) =
            test_support::alarm_db("an_observed_recovery_closes_nothing_once_the_service_changed")
                .await
        else {
            return;
        };
        let db = fixture.db.clone();
        let now = Utc::now();
        let service = external_services::ActiveModel {
            name: Set("orders-db".to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("unavailable".to_string()),
            topology: Set("standalone".to_string()),
            consecutive_health_failures: Set(6),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("service");
        let alarm = alarms::ActiveModel {
            service_id: Set(Some(service.id)),
            alarm_type: Set(AlarmType::ExternalServiceDown.as_str().to_string()),
            severity: Set("critical".to_string()),
            status: Set("firing".to_string()),
            title: Set("Service 'orders-db' unavailable".to_string()),
            fired_at: Set(now),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("alarm");

        // The check read the service while it was still running.
        let read_at = service.updated_at - chrono::Duration::minutes(1);
        let stale = fixture
            .service
            .resolve_service_alarms_observed(
                service.id,
                AlarmType::ExternalServiceDown,
                ObservedService {
                    status: "running",
                    failures: 6,
                    updated_at: read_at,
                },
            )
            .await
            .expect("stale close");
        assert!(stale.is_empty(), "{stale:?}");
        assert_eq!(fixture.reload(alarm.id).await.status, "firing");

        // A restore put the status and count back as the check read them;
        // the row was still written since, so the stale recovery stays out.
        let mut restored: external_services::ActiveModel = service.clone().into();
        restored.status = Set("running".to_string());
        restored.updated_at = Set(Utc::now());
        let restored = restored.update(db.as_ref()).await.expect("restore");
        let after_restore = fixture
            .service
            .resolve_service_alarms_observed(
                service.id,
                AlarmType::ExternalServiceDown,
                ObservedService {
                    status: "running",
                    failures: 6,
                    updated_at: read_at,
                },
            )
            .await
            .expect("stale close after restore");
        assert!(after_restore.is_empty(), "{after_restore:?}");
        assert_eq!(fixture.reload(alarm.id).await.status, "firing");

        // A recovery observed on the row as it is now closes it.
        let closed = fixture
            .service
            .resolve_service_alarms_observed(
                service.id,
                AlarmType::ExternalServiceDown,
                ObservedService {
                    status: "running",
                    failures: 6,
                    updated_at: restored.updated_at,
                },
            )
            .await
            .expect("close");
        assert_eq!(closed, vec![alarm.id]);
    }

    // ── Bulk acknowledge/resolve against a real database ──────────────

    struct BulkFixture {
        _database: temps_test_utils::TestDatabase,
        db: Arc<DatabaseConnection>,
        service: AlarmService,
        jobs: Arc<TrackingJobQueue>,
        notifications: Arc<TrackingNotificationService>,
        project_a: i32,
        project_b: i32,
        user_id: i32,
    }

    async fn bulk_fixture() -> Option<BulkFixture> {
        use temps_entities::{preset::Preset, projects};

        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping bulk alarm test: Docker runtime unavailable");
                return None;
            }
            Err(error) => panic!("Could not create isolated test database: {error}"),
        };
        let db = database.connection_arc();
        let mut project_ids = Vec::new();
        for slug in ["bulk-a", "bulk-b"] {
            let project = projects::ActiveModel {
                name: Set(slug.to_string()),
                slug: Set(slug.to_string()),
                repo_owner: Set("owner".to_string()),
                repo_name: Set(slug.to_string()),
                main_branch: Set("main".to_string()),
                preset: Set(Preset::NextJs),
                directory: Set("/".to_string()),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                is_deleted: Set(false),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            project_ids.push(project.id);
        }
        let user = temps_entities::users::ActiveModel {
            name: Set("Operator".to_string()),
            email: Set("operator@example.com".to_string()),
            email_verified: Set(true),
            must_change_password: Set(false),
            mfa_enabled: Set(false),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let jobs = Arc::new(TrackingJobQueue::new());
        let notifications = Arc::new(TrackingNotificationService::new());
        let service = AlarmService::new(db.clone(), notifications.clone(), jobs.clone());
        Some(BulkFixture {
            _database: database,
            db,
            service,
            jobs,
            notifications,
            project_a: project_ids[0],
            project_b: project_ids[1],
            user_id: user.id,
        })
    }

    impl BulkFixture {
        async fn alarm(&self, project_id: Option<i32>, alarm_type: &str, status: &str) -> i32 {
            alarms::ActiveModel {
                project_id: Set(project_id),
                alarm_type: Set(alarm_type.to_string()),
                severity: Set("critical".to_string()),
                status: Set(status.to_string()),
                title: Set(format!("{alarm_type} alarm")),
                fired_at: Set(Utc::now()),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .unwrap()
            .id
        }

        async fn status_of(&self, id: i32) -> String {
            alarms::Entity::find_by_id(id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .status
        }
    }

    #[tokio::test]
    async fn system_alarm_lookups_cover_open_alarms_of_one_type_and_no_project() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let kind = AlarmType::ControlPlaneUnreachable;
        assert!(f.service.open_system_alarm(kind).await.unwrap().is_none());
        assert!(f
            .service
            .resolve_system_alarms(kind)
            .await
            .unwrap()
            .is_empty());

        // None of these is an open instance-wide alarm of this type.
        let resolved = f.alarm(None, kind.as_str(), "resolved").await;
        let other_type = f.alarm(None, "disk_space_low", "firing").await;
        let in_project = f.alarm(Some(f.project_a), kind.as_str(), "firing").await;
        assert!(f.service.open_system_alarm(kind).await.unwrap().is_none());

        let acknowledged = f.alarm(None, kind.as_str(), "acknowledged").await;
        let open = f.service.open_system_alarm(kind).await.unwrap().unwrap();
        assert_eq!(open.id, acknowledged);

        let firing = f.alarm(None, kind.as_str(), "firing").await;
        let mut ended = f.service.resolve_system_alarms(kind).await.unwrap();
        ended.sort_unstable();
        assert_eq!(ended, vec![acknowledged, firing]);
        for id in [acknowledged, firing, resolved] {
            assert_eq!(f.status_of(id).await, "resolved");
        }
        for id in [other_type, in_project] {
            assert_eq!(f.status_of(id).await, "firing");
        }
        assert!(f.service.open_system_alarm(kind).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn open_project_alarms_include_acknowledged_ones_and_only_project_wide_alarms() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let kind = AlarmType::VaultCredentialRejected;
        let firing = f.alarm(Some(f.project_a), kind.as_str(), "firing").await;
        let acknowledged = f
            .alarm(Some(f.project_a), kind.as_str(), "acknowledged")
            .await;
        let other_project = f.alarm(Some(f.project_b), kind.as_str(), "firing").await;
        let other_type = f
            .alarm(Some(f.project_a), "vault_access_denied", "firing")
            .await;
        let closed = f.alarm(Some(f.project_b), kind.as_str(), "resolved").await;
        // About one service, not the project as a whole.
        let service: i32 = f
            .db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO external_services (name, service_type, status, created_at, updated_at) \
                 VALUES ('alarm-scope', 'postgres', 'running', now(), now()) RETURNING id",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap();
        let scoped = f.alarm(Some(f.project_a), kind.as_str(), "firing").await;
        alarms::Entity::update_many()
            .col_expr(
                alarms::Column::ServiceId,
                sea_orm::sea_query::Expr::value(service),
            )
            .filter(alarms::Column::Id.eq(scoped))
            .exec(f.db.as_ref())
            .await
            .unwrap();

        let mut open = f.service.open_project_alarm_scopes(kind, 10).await.unwrap();
        open.sort_unstable();
        let mut expected = vec![Some(f.project_a), Some(f.project_b)];
        expected.sort_unstable();
        assert_eq!(
            open, expected,
            "one entry per project, resolved ones left out"
        );
        assert_eq!(
            f.service
                .open_project_alarm_scopes(kind, 1)
                .await
                .unwrap()
                .len(),
            1,
            "bounded by the limit"
        );

        // Raised after the resolution was decided: a new occurrence it must
        // not close.
        let cutoff = Utc::now();
        let successor = f.alarm(Some(f.project_a), kind.as_str(), "firing").await;
        alarms::Entity::update_many()
            .col_expr(
                alarms::Column::FiredAt,
                sea_orm::sea_query::Expr::value(cutoff + chrono::Duration::seconds(30)),
            )
            .filter(alarms::Column::Id.eq(successor))
            .exec(f.db.as_ref())
            .await
            .unwrap();

        let mut ended = f
            .service
            .resolve_open_project_alarms(Some(f.project_a), kind, cutoff)
            .await
            .unwrap();
        ended.sort_unstable();
        assert_eq!(ended, vec![firing, acknowledged]);
        for id in [other_project, other_type, scoped, successor] {
            assert_eq!(f.status_of(id).await, "firing");
        }
        assert_eq!(f.status_of(closed).await, "resolved");
    }

    #[tokio::test]
    async fn open_project_alarm_check_tracks_manual_resolution_in_the_exact_scope() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let kind = AlarmType::VaultAccessDenied;
        let project = Some(f.project_a);
        let id = f.alarm(project, kind.as_str(), "acknowledged").await;
        f.alarm(Some(f.project_b), kind.as_str(), "firing").await;
        f.alarm(
            project,
            AlarmType::VaultCredentialRejected.as_str(),
            "firing",
        )
        .await;
        assert!(f
            .service
            .has_open_project_alarm(project, kind)
            .await
            .unwrap());
        assert!(!f.service.has_open_project_alarm(None, kind).await.unwrap());
        f.alarm(None, kind.as_str(), "firing").await;
        f.service.resolve_alarm(id, project).await.unwrap();
        assert!(!f
            .service
            .has_open_project_alarm(project, kind)
            .await
            .unwrap());
        assert!(f.service.has_open_project_alarm(None, kind).await.unwrap());
    }

    #[tokio::test]
    async fn bulk_acknowledge_by_ids_skips_non_firing_alarms() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let firing = f
            .alarm(Some(f.project_a), "container_crash", "firing")
            .await;
        let acked = f
            .alarm(Some(f.project_a), "container_crash", "acknowledged")
            .await;
        let resolved = f
            .alarm(Some(f.project_a), "container_crash", "resolved")
            .await;

        let outcome = f
            .service
            .bulk_update_alarms(
                Some(f.project_a),
                BulkAlarmSelector::Ids(vec![firing, acked, resolved, firing]),
                BulkAlarmAction::Acknowledge,
                f.user_id,
            )
            .await
            .unwrap();

        assert_eq!(outcome.updated_ids, vec![firing]);
        assert_eq!(outcome.skipped, 2, "duplicate IDs count once");
        assert_eq!(outcome.remaining, 0);
        let row = alarms::Entity::find_by_id(firing)
            .one(f.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "acknowledged");
        assert_eq!(row.acknowledged_by, Some(f.user_id));
        assert!(row.acknowledged_at.is_some());
        assert_eq!(f.status_of(resolved).await, "resolved");
        assert_eq!(f.jobs.send_count(), 0, "acknowledging emits no jobs");
    }

    #[tokio::test]
    async fn bulk_update_rejects_ids_from_another_project_without_changes() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let own = f
            .alarm(Some(f.project_a), "container_crash", "firing")
            .await;
        let foreign = f
            .alarm(Some(f.project_b), "container_crash", "firing")
            .await;
        let system = f.alarm(None, "disk_space_low", "firing").await;

        for other in [foreign, system] {
            let error = f
                .service
                .bulk_update_alarms(
                    Some(f.project_a),
                    BulkAlarmSelector::Ids(vec![own, other]),
                    BulkAlarmAction::Resolve,
                    f.user_id,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(error, AlarmError::NotFound { alarm_id, .. } if alarm_id == other),
                "{error}"
            );
        }
        // The whole request is rejected: nothing changed, in either project.
        for id in [own, foreign, system] {
            assert_eq!(f.status_of(id).await, "firing");
        }
    }

    #[tokio::test]
    async fn bulk_resolve_matching_filter_stays_in_scope() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let crash_firing = f
            .alarm(Some(f.project_a), "container_crash", "firing")
            .await;
        let crash_acked = f
            .alarm(Some(f.project_a), "container_crash", "acknowledged")
            .await;
        let other_type = f.alarm(Some(f.project_a), "high_cpu", "firing").await;
        let other_project = f
            .alarm(Some(f.project_b), "container_crash", "firing")
            .await;

        let outcome = f
            .service
            .bulk_update_alarms(
                Some(f.project_a),
                BulkAlarmSelector::Matching(AlarmFilters {
                    alarm_type: Some(AlarmType::ContainerCrash),
                    ..Default::default()
                }),
                BulkAlarmAction::Resolve,
                f.user_id,
            )
            .await
            .unwrap();

        let mut expected = vec![crash_firing, crash_acked];
        expected.sort_unstable();
        assert_eq!(outcome.updated_ids, expected);
        assert_eq!(outcome.remaining, 0);
        assert_eq!(f.status_of(crash_firing).await, "resolved");
        assert_eq!(f.status_of(crash_acked).await, "resolved");
        assert_eq!(f.status_of(other_type).await, "firing");
        assert_eq!(f.status_of(other_project).await, "firing");
        assert_eq!(f.jobs.send_count(), 2, "one AlarmResolved job per alarm");
        assert_eq!(
            f.notifications.send_count(),
            0,
            "an operator clearing a backlog must not flood notification channels"
        );

        // Running it again is a no-op.
        let again = f
            .service
            .bulk_update_alarms(
                Some(f.project_a),
                BulkAlarmSelector::Matching(AlarmFilters {
                    alarm_type: Some(AlarmType::ContainerCrash),
                    ..Default::default()
                }),
                BulkAlarmAction::Resolve,
                f.user_id,
            )
            .await
            .unwrap();
        assert!(again.updated_ids.is_empty());
    }

    /// Clearing a stale backlog by age resolves only the old alarms of the
    /// chosen type and silences nothing: the same scope can still fire.
    #[tokio::test]
    async fn bulk_resolve_older_than_clears_the_backlog_without_silencing() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let backdate = |id: i32, age: Duration| {
            let db = f.db.clone();
            async move {
                alarms::ActiveModel {
                    id: Set(id),
                    fired_at: Set(Utc::now() - age),
                    ..Default::default()
                }
                .update(db.as_ref())
                .await
                .unwrap();
            }
        };
        let stale = f
            .alarm(Some(f.project_a), "container_restart", "firing")
            .await;
        backdate(stale, Duration::days(10)).await;
        let stale_acked = f
            .alarm(Some(f.project_a), "container_restart", "acknowledged")
            .await;
        backdate(stale_acked, Duration::days(8)).await;
        let recent = f
            .alarm(Some(f.project_a), "container_restart", "firing")
            .await;
        backdate(recent, Duration::hours(1)).await;
        let stale_other_type = f.alarm(Some(f.project_a), "outage", "firing").await;
        backdate(stale_other_type, Duration::days(10)).await;

        let outcome = f
            .service
            .bulk_update_alarms(
                Some(f.project_a),
                BulkAlarmSelector::Matching(AlarmFilters {
                    alarm_type: Some(AlarmType::ContainerRestart),
                    fired_before: Some(Utc::now() - Duration::days(7)),
                    ..Default::default()
                }),
                BulkAlarmAction::Resolve,
                f.user_id,
            )
            .await
            .unwrap();

        assert_eq!(outcome.updated_ids, vec![stale, stale_acked]);
        assert_eq!(f.status_of(recent).await, "firing");
        assert_eq!(f.status_of(stale_other_type).await, "firing");
        let silenced = alarms::Entity::find()
            .filter(alarms::Column::SilencedUntil.is_not_null())
            .count(f.db.as_ref())
            .await
            .unwrap();
        assert_eq!(silenced, 0, "a bulk resolve must never silence anything");

        // The recent alarm is the only one a `since` window still lists.
        let (listed, total) = f
            .service
            .list_alarms(
                Some(f.project_a),
                AlarmFilters {
                    alarm_type: Some(AlarmType::ContainerRestart),
                    fired_after: Some(Utc::now() - Duration::hours(24)),
                    ..Default::default()
                },
                1,
                20,
            )
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(listed[0].id, recent);

        // The cleared scope still raises and notifies a new breach.
        let fired = f
            .service
            .fire_alarm(FireAlarmRequest {
                project_id: Some(f.project_a),
                environment_id: None,
                deployment_id: None,
                container_id: None,
                service_id: None,
                alarm_type: AlarmType::ContainerRestart,
                severity: AlarmSeverity::Warning,
                title: "restarted again".to_string(),
                message: "restarted again".to_string(),
                metadata: None,
            })
            .await
            .unwrap();
        assert!(fired.is_some(), "the backlog clean-up muted future alarms");
        assert_eq!(f.notifications.send_count(), 1);
    }

    #[tokio::test]
    async fn bulk_resolve_matching_reports_remaining_beyond_the_cap() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let extra = 3;
        let total = MAX_BULK_ALARM_UPDATE as usize + extra;
        let now = Utc::now();
        let rows: Vec<alarms::ActiveModel> = (0..total)
            .map(|index| alarms::ActiveModel {
                project_id: Set(Some(f.project_a)),
                alarm_type: Set("container_crash".to_string()),
                severity: Set("critical".to_string()),
                status: Set("firing".to_string()),
                title: Set(format!("crash {index}")),
                fired_at: Set(now - Duration::seconds(index as i64)),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            })
            .collect();
        alarms::Entity::insert_many(rows)
            .exec(f.db.as_ref())
            .await
            .unwrap();

        let first = f
            .service
            .bulk_update_alarms(
                Some(f.project_a),
                BulkAlarmSelector::Matching(AlarmFilters::default()),
                BulkAlarmAction::Resolve,
                f.user_id,
            )
            .await
            .unwrap();
        assert_eq!(first.updated_ids.len() as u64, MAX_BULK_ALARM_UPDATE);
        assert_eq!(first.remaining, extra as u64);

        let second = f
            .service
            .bulk_update_alarms(
                Some(f.project_a),
                BulkAlarmSelector::Matching(AlarmFilters::default()),
                BulkAlarmAction::Resolve,
                f.user_id,
            )
            .await
            .unwrap();
        assert_eq!(second.updated_ids.len(), extra);
        assert_eq!(second.remaining, 0);
    }

    #[tokio::test]
    async fn bulk_update_rejects_empty_and_oversized_id_lists() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let service = AlarmService::new(
            db,
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        for ids in [
            Vec::new(),
            (1..=MAX_BULK_ALARM_UPDATE as i32 + 1).collect::<Vec<_>>(),
        ] {
            let error = service
                .bulk_update_alarms(
                    Some(1),
                    BulkAlarmSelector::Ids(ids),
                    BulkAlarmAction::Resolve,
                    7,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(error, AlarmError::InvalidBulkRequest { .. }),
                "{error}"
            );
        }
    }

    // ── Rule-scoped cooldown and silence (issue #1426) ────────────────

    #[test]
    fn rule_identity_reads_rule_source_and_series_from_metadata() {
        let metadata = serde_json::json!({
            "rule_id": 7,
            "source": "otel_metric_alert",
            "series_key": [["host", "a"]],
        });
        assert_eq!(
            AlarmRuleIdentity::from_metadata(Some(&metadata)),
            Some(AlarmRuleIdentity {
                rule_id: 7,
                source: Some("otel_metric_alert".to_string()),
                series_key: Some(serde_json::json!([["host", "a"]])),
            })
        );
    }

    #[test]
    fn rule_identity_is_absent_for_alarms_not_raised_by_a_rule() {
        assert_eq!(AlarmRuleIdentity::from_metadata(None), None);
        assert_eq!(
            AlarmRuleIdentity::from_metadata(Some(&serde_json::json!({"restart_count": 3}))),
            None
        );
        // A non-numeric `rule_id` is not an identity.
        assert_eq!(
            AlarmRuleIdentity::from_metadata(Some(&serde_json::json!({"rule_id": "x"}))),
            None
        );
        // A JSON null series key is the same as no series key.
        let identity = AlarmRuleIdentity::from_metadata(Some(
            &serde_json::json!({"rule_id": 1, "series_key": null}),
        ))
        .unwrap();
        assert_eq!(identity.series_key, None);
        assert_eq!(identity.source, None);
    }

    /// The cooldown query must carry the rule, the open-alarm guard on
    /// `silenced_until`, and bind the rule id rather than inline it.
    fn node_offline_request(node_id: i32) -> FireAlarmRequest {
        FireAlarmRequest {
            project_id: None,
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::NodeOffline,
            severity: AlarmSeverity::Critical,
            title: format!("Worker node {node_id} is offline"),
            message: "m".to_string(),
            metadata: Some(serde_json::json!({"node_id": node_id})),
        }
    }

    #[tokio::test]
    async fn a_node_offline_cooldown_is_scoped_to_that_node() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .into_connection();
        let db = Arc::new(db);
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        assert!(!service
            .is_in_cooldown(&node_offline_request(7))
            .await
            .unwrap());
        drop(service);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert!(sql.contains("metadata->>'node_id'"), "{sql}");
        assert!(sql.contains("\"7\""), "bound to this node: {sql}");
    }

    /// The alarm that an environment was left below its replica count names
    /// the failed node as `failed_node_id`; its cooldown is that node's, so
    /// a second node failing within it still raises its own.
    #[tokio::test]
    async fn a_failed_node_capacity_alarm_cooldown_is_scoped_to_that_node() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .into_connection();
        let db = Arc::new(db);
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        let mut request = node_offline_request(0);
        request.alarm_type = AlarmType::NodeFailover;
        request.project_id = Some(3);
        request.environment_id = Some(9);
        request.deployment_id = Some(61);
        request.metadata = Some(serde_json::json!({"failed_node_id": 8}));
        assert!(!service.is_in_cooldown(&request).await.unwrap());
        drop(service);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert!(sql.contains("metadata->>'failed_node_id'"), "{sql}");
        assert!(sql.contains("\"8\""), "bound to this node: {sql}");
    }

    #[test]
    fn node_and_dns_alarms_are_node_scoped() {
        for alarm_type in [
            AlarmType::NodeOffline,
            AlarmType::NodeFailover,
            AlarmType::NodeResourcePressure,
            AlarmType::DnsResolverDown,
            AlarmType::DnsSyncStale,
            AlarmType::DnsQueryFailures,
            AlarmType::DnsInternalProxyDown,
        ] {
            assert!(alarm_type.is_node_scoped(), "{}", alarm_type.as_str());
        }
        assert!(!AlarmType::DiskSpaceLow.is_node_scoped());
    }

    /// A DNS alarm on one node must not hold back the same alarm on another.
    #[tokio::test]
    async fn a_dns_alarm_cooldown_is_scoped_to_that_node() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .into_connection();
        let db = Arc::new(db);
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        let mut request = node_offline_request(4);
        request.alarm_type = AlarmType::DnsResolverDown;
        assert!(!service.is_in_cooldown(&request).await.unwrap());
        drop(service);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert!(sql.contains("metadata->>'node_id'"), "{sql}");
        assert!(sql.contains("\"4\""), "bound to this node: {sql}");
        assert!(sql.contains("dns_resolver_down"), "{sql}");
    }

    #[tokio::test]
    async fn an_open_node_alarm_is_found_for_that_node_only() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(1)),
            }]])
            .into_connection();
        let db = Arc::new(db);
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        assert!(service
            .has_open_node_alarm(9, AlarmType::DnsSyncStale)
            .await
            .unwrap());
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert!(sql.contains("\"9\""), "{sql}");
        assert!(sql.contains("dns_sync_stale"), "{sql}");
        assert!(sql.contains("acknowledged"), "{sql}");
    }

    #[tokio::test]
    async fn an_open_environment_alarm_is_found_for_that_environment_whatever_the_deployment() {
        let count = |open: i64| {
            [[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(open)),
            }]]
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(count(1))
                .append_query_results(count(0))
                .into_connection(),
        );
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        assert!(service
            .has_open_environment_alarm(1, 2, AlarmType::AddressUnreachable)
            .await
            .expect("an open alarm is found"));
        assert!(!service
            .has_open_environment_alarm(1, 2, AlarmType::AddressUnreachable)
            .await
            .expect("none is open"));
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("the service released its handle")
            .into_transaction_log();
        let select = &log[0].statements()[0].sql;
        for expected in [
            r#""project_id" = "#,
            r#""environment_id" = "#,
            r#""alarm_type" = "#,
        ] {
            assert!(select.contains(expected), "{expected} not in: {select}");
        }
        assert!(
            !select.contains(r#""alarms"."deployment_id" ="#),
            "any deployment of the environment: {select}"
        );
        let sql = format!("{log:?}");
        assert!(sql.contains("address_unreachable"), "{sql}");
        assert!(
            sql.contains("acknowledged"),
            "an acknowledged alarm is still open: {sql}"
        );
    }

    #[tokio::test]
    async fn an_open_environment_alarm_lookup_surfaces_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".into())])
            .into_connection();
        let service = AlarmService::new(
            Arc::new(db),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        let error = service
            .has_open_environment_alarm(1, 2, AlarmType::AddressUnreachable)
            .await
            .expect_err("a database error is returned");
        assert!(error.to_string().contains("connection lost"), "{error}");
    }

    /// Against a real database: an environment's alarms are closed only
    /// while it is gone, an acknowledged one included. A deletion handled
    /// after the environment was restored closes nothing and tells nobody
    /// of a recovery. The sweep closes the alarms of every gone environment
    /// (one whose row was deleted with its project names none), and leaves
    /// those of a live one and of another type.
    #[tokio::test]
    async fn the_alarms_of_an_environment_are_closed_only_while_it_is_gone() {
        use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait};
        use temps_entities::environments;
        let Some(fixture) =
            test_support::alarm_db("the_alarms_of_an_environment_are_closed_only_while_it_is_gone")
                .await
        else {
            return;
        };
        let db = fixture.db.clone();
        let now = Utc::now();
        let unreachable = AlarmType::AddressUnreachable.as_str();
        let about = |environment_id: Option<i32>| alarms::ActiveModel {
            project_id: Set(Some(fixture.project_id)),
            environment_id: Set(environment_id),
            alarm_type: Set(unreachable.to_string()),
            severity: Set("critical".to_string()),
            status: Set("firing".to_string()),
            title: Set("shop.example.com is not reachable".to_string()),
            fired_at: Set(now),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let set_deleted = |deleted: bool| {
            let db = db.clone();
            let environment_id = fixture.environment_id;
            async move {
                db.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "UPDATE environments SET deleted_at = CASE WHEN $2 THEN now() END \
                     WHERE id = $1",
                    [environment_id.into(), deleted.into()],
                ))
                .await
                .expect("delete or restore the environment");
            }
        };
        let close = || {
            fixture.service.resolve_alarms_of_environment_if_gone(
                fixture.project_id,
                fixture.environment_id,
                AlarmType::AddressUnreachable,
            )
        };

        // The fixture's environment, deleted below.
        let firing = fixture.alarm(None, unreachable, "firing", now).await;
        let acknowledged = fixture.alarm(None, unreachable, "acknowledged", now).await;
        let other_type = fixture
            .alarm(None, AlarmType::DeploymentFailed.as_str(), "firing", now)
            .await;
        // Another environment of the project, which stays.
        let doomed = environments::Entity::find_by_id(fixture.environment_id)
            .one(db.as_ref())
            .await
            .expect("read the environment")
            .expect("the environment exists");
        let live = environments::ActiveModel {
            project_id: Set(fixture.project_id),
            name: Set("staging".to_string()),
            slug: Set("staging".to_string()),
            host: Set("staging.example.com".to_string()),
            subdomain: Set("staging.example.com".to_string()),
            upstreams: Set(doomed.upstreams.clone()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert the live environment");
        let elsewhere = about(Some(live.id))
            .insert(db.as_ref())
            .await
            .expect("insert the alarm of the live environment");

        // A live environment: nothing is closed, by either way.
        assert!(close().await.expect("live").is_empty());
        assert!(fixture
            .service
            .resolve_alarms_of_gone_environments(AlarmType::AddressUnreachable)
            .await
            .expect("nothing is gone")
            .is_empty());
        assert_eq!(fixture.reload(firing.id).await.status, "firing");

        set_deleted(true).await;
        let mut closed = close().await.expect("closed");
        closed.sort_unstable();
        assert_eq!(closed, vec![firing.id, acknowledged.id]);
        for alarm in [firing.id, acknowledged.id] {
            let alarm = fixture.reload(alarm).await;
            assert_eq!(alarm.status, "resolved");
            assert!(alarm.resolved_at.is_some());
        }
        assert_eq!(fixture.reload(other_type.id).await.status, "firing");
        assert_eq!(fixture.jobs.resolved(), 2);

        // Restored, and broken again. The deletion handled only now closes
        // nothing: the outage is the restored environment's.
        set_deleted(false).await;
        let again = fixture.alarm(None, unreachable, "firing", now).await;
        assert!(close().await.expect("restored").is_empty());
        assert_eq!(fixture.reload(again.id).await.status, "firing");
        assert_eq!(fixture.jobs.resolved(), 2, "nobody is told of a recovery");

        // An alarm whose environment's row went with its project names no
        // environment any more. The sweep closes it, more than a batch of
        // them, and nothing about an environment that lives.
        let orphans = GONE_ENVIRONMENT_BATCH as usize + 5;
        alarms::Entity::insert_many((0..orphans).map(|_| about(None)))
            .exec(db.as_ref())
            .await
            .expect("insert the alarms of deleted rows");
        let swept = fixture
            .service
            .resolve_alarms_of_gone_environments(AlarmType::AddressUnreachable)
            .await
            .expect("swept");
        assert_eq!(swept.len(), orphans);
        for kept in [again.id, elsewhere.id, other_type.id] {
            assert_eq!(fixture.reload(kept).await.status, "firing");
        }
        assert!(fixture
            .service
            .resolve_alarms_of_gone_environments(AlarmType::AddressUnreachable)
            .await
            .expect("again")
            .is_empty());
    }

    /// The sweep never holds more than a batch of alarms: it reads the next
    /// ones after the last ID it saw, until a read comes back short, and
    /// each update checks again that the environment is gone.
    #[tokio::test]
    async fn the_alarms_of_gone_environments_are_read_a_batch_at_a_time() {
        let batch = |ids: std::ops::RangeInclusive<i32>| {
            ids.map(|id| sample_alarm(id, "address_unreachable", "critical", "firing"))
                .collect::<Vec<_>>()
        };
        let full = GONE_ENVIRONMENT_BATCH as i32;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([batch(1..=full)])
                // Restored since they were read: the update closes none.
                .append_query_results([closed_ids(&[])])
                .append_query_results([batch(full + 1..=full + 3)])
                .append_query_results([closed_ids(&[])])
                .into_connection(),
        );
        let notifications = Arc::new(TrackingNotificationService::new());
        let service = AlarmService::new(
            db.clone(),
            notifications.clone(),
            Arc::new(TrackingJobQueue::new()),
        );
        let closed = service
            .resolve_alarms_of_gone_environments(AlarmType::AddressUnreachable)
            .await
            .expect("swept");
        assert!(closed.is_empty(), "{closed:?}");
        assert_eq!(notifications.send_count(), 0);
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("the service released its handle")
            .into_transaction_log();
        let statements: Vec<String> = log
            .iter()
            .flat_map(|transaction| transaction.statements().iter().map(|s| format!("{s:?}")))
            .collect();
        assert_eq!(
            statements.len(),
            4,
            "two reads and two updates: {statements:?}"
        );
        let gone = "environments.deleted_at IS NULL";
        for read in [&statements[0], &statements[2]] {
            assert!(read.contains("LIMIT"), "{read}");
            assert!(read.contains("ASC LIMIT"), "in order of their IDs: {read}");
            assert!(read.contains(gone), "{read}");
            assert!(read.contains("acknowledged"), "{read}");
        }
        assert!(
            statements[2].contains(&format!("Int(Some({full}))")),
            "after the last ID read: {}",
            statements[2]
        );
        for update in [&statements[1], &statements[3]] {
            assert!(update.contains("UPDATE alarms"), "{update}");
            assert!(
                update.contains(gone),
                "checked again by the update: {update}"
            );
        }
    }

    #[tokio::test]
    async fn closing_the_alarms_of_gone_environments_surfaces_a_database_error() {
        let service = |db: sea_orm::DatabaseConnection| {
            AlarmService::new(
                Arc::new(db),
                Arc::new(TrackingNotificationService::new()),
                Arc::new(TrackingJobQueue::new()),
            )
        };
        let failing = || {
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection lost".into())])
                .into_connection()
        };
        let error = service(failing())
            .resolve_alarms_of_gone_environments(AlarmType::AddressUnreachable)
            .await
            .expect_err("a database error is returned");
        assert!(error.to_string().contains("connection lost"), "{error}");
        let error = service(failing())
            .resolve_alarms_of_environment_if_gone(1, 2, AlarmType::AddressUnreachable)
            .await
            .expect_err("a database error is returned");
        assert!(error.to_string().contains("connection lost"), "{error}");
    }

    #[tokio::test]
    async fn resolving_a_node_only_selects_that_nodes_alarms() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<alarms::Model>::new()])
            .into_connection();
        let db = Arc::new(db);
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        let resolved = service
            .resolve_node_alarms(7, AlarmType::NodeOffline)
            .await
            .unwrap();
        assert!(resolved.is_empty());
        drop(service);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert!(sql.contains("metadata->>'node_id'"), "{sql}");
        assert!(sql.contains("\"7\""), "bound to this node: {sql}");
        assert!(sql.contains("acknowledged"), "{sql}");
    }

    /// The rows an `UPDATE ... RETURNING id` closes.
    fn closed_ids(ids: &[i32]) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
        ids.iter()
            .map(|id| std::collections::BTreeMap::from([("id", sea_orm::Value::from(*id))]))
            .collect()
    }

    /// Runs `action` on an alarm of `project_id` that read as firing and was
    /// resolved before the write, and returns the statements, notifications
    /// and jobs.
    async fn after_losing_to_a_resolve<F, Fut>(
        project_id: Option<i32>,
        action: F,
    ) -> (Vec<sea_orm::Statement>, u32, u32)
    where
        F: FnOnce(Arc<AlarmService>) -> Fut,
        Fut: std::future::Future<Output = Result<(), AlarmError>>,
    {
        let mut alarm = sample_alarm(5, "node_offline", "critical", "firing");
        alarm.project_id = project_id;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    vec![alarm],
                    // The conditional update matches no row.
                    vec![],
                ])
                .into_connection(),
        );
        let notifications = Arc::new(TrackingNotificationService::new());
        let jobs = Arc::new(TrackingJobQueue::new());
        let service = Arc::new(AlarmService::new(
            db.clone(),
            notifications.clone(),
            jobs.clone(),
        ));
        action(service).await.expect("losing the race is a no-op");
        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let statements = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .cloned()
            .collect();
        (statements, notifications.send_count(), jobs.send_count())
    }

    /// The condition of the one statement that starts with `verb`.
    fn condition_of(statements: &[sea_orm::Statement], verb: &str) -> String {
        let mut found = statements.iter().filter(|s| s.sql.starts_with(verb));
        let statement = found.next().expect("a statement").to_string();
        assert!(found.next().is_none(), "one {verb}: {statements:?}");
        let condition = statement.find(" WHERE ").expect("a condition");
        statement[condition..].to_string()
    }

    /// The row was looked up in the scope it was asked for.
    fn assert_looked_up_in(statements: &[sea_orm::Statement], project_id: Option<i32>) {
        let condition = condition_of(statements, "SELECT");
        let scope = match project_id {
            Some(id) => format!(r#""project_id" = {id}"#),
            None => r#""project_id" IS NULL"#.to_string(),
        };
        assert!(condition.contains(&scope), "{condition}");
    }

    /// An alarm a sweep resolved meanwhile stays resolved.
    #[tokio::test]
    async fn acknowledging_never_reopens_an_alarm_resolved_meanwhile() {
        for project_id in [Some(1), None] {
            let (statements, _, _) =
                after_losing_to_a_resolve(project_id, move |service| async move {
                    service.acknowledge_alarm(5, project_id, 1).await
                })
                .await;
            assert_looked_up_in(&statements, project_id);
            let condition = condition_of(&statements, "UPDATE");
            assert!(condition.contains(r#""status" = 'firing'"#), "{condition}");
        }
    }

    /// The recovery is announced by whoever resolved it, not again here.
    #[tokio::test]
    async fn resolving_an_alarm_resolved_meanwhile_announces_nothing() {
        for project_id in [Some(1), None] {
            let (statements, notifications, jobs) =
                after_losing_to_a_resolve(project_id, move |service| async move {
                    service.resolve_alarm(5, project_id).await
                })
                .await;
            assert_looked_up_in(&statements, project_id);
            let condition = condition_of(&statements, "UPDATE");
            assert!(
                condition.contains(r#""status" <> 'resolved'"#),
                "{condition}"
            );
            assert_eq!((notifications, jobs), (0, 0));
        }
    }

    /// Silencing writes the silence alone: losing to a resolve cannot reopen
    /// the alarm.
    #[tokio::test]
    async fn silencing_does_not_write_the_status() {
        let alarm = sample_alarm(5, "node_offline", "critical", "firing");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![alarm.clone()], vec![alarm]])
                .into_connection(),
        );
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        service
            .silence_alarm(5, Some(1), Duration::hours(1))
            .await
            .unwrap();
        drop(service);
        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let update = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .find(|statement| statement.sql.starts_with("UPDATE"))
            .expect("an update");
        let set = &update.sql[..update.sql.find("WHERE").expect("a condition")];
        assert!(set.contains("silenced_until"), "{set}");
        assert!(!set.contains("\"status\""), "{set}");
    }

    /// A recovery two callers find at once is announced once: only the alarms
    /// this call's update closed are returned and notified.
    #[tokio::test]
    async fn an_alarm_closed_meanwhile_is_neither_returned_nor_notified() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([closed_ids(&[6])])
            .into_connection();
        let notifications = Arc::new(TrackingNotificationService::new());
        let jobs = Arc::new(TrackingJobQueue::new());
        let service = AlarmService::new(Arc::new(db), notifications.clone(), jobs.clone());

        let resolved = service
            .resolve_open_alarms(
                vec![
                    sample_alarm(5, "node_offline", "critical", "firing"),
                    sample_alarm(6, "node_offline", "critical", "firing"),
                ],
                AlarmType::NodeOffline,
            )
            .await
            .unwrap();

        assert_eq!(resolved, vec![6]);
        assert_eq!(notifications.send_count(), 1);
        assert_eq!(jobs.send_count(), 1);
    }

    #[tokio::test]
    async fn a_failed_resolve_names_the_alarms_and_notifies_nobody() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
            .into_connection();
        let notifications = Arc::new(TrackingNotificationService::new());
        let service = AlarmService::new(
            Arc::new(db),
            notifications.clone(),
            Arc::new(TrackingJobQueue::new()),
        );

        let error = service
            .resolve_open_alarms(
                vec![sample_alarm(5, "node_offline", "critical", "firing")],
                AlarmType::NodeOffline,
            )
            .await
            .expect_err("the update fails");

        let message = error.to_string();
        assert!(message.contains("(5)"), "{message}");
        assert!(message.contains("connection reset"), "{message}");
        assert_eq!(notifications.send_count(), 0);
    }

    /// An alarm someone acknowledged during the outage still ends with it. Left open,
    /// it would stand in for the node's next outage.
    #[tokio::test]
    async fn recovery_resolves_a_node_alarm_someone_acknowledged() {
        let acknowledged = sample_alarm(5, "node_offline", "critical", "acknowledged");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![acknowledged]])
                .append_query_results([closed_ids(&[5])])
                .into_connection(),
        );
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        let resolved = service
            .resolve_node_alarms(7, AlarmType::NodeOffline)
            .await
            .unwrap();
        assert_eq!(resolved, vec![5]);
        drop(service);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        let sql = format!("{log:?}");
        assert!(
            sql.contains("status IN ('firing', 'acknowledged')"),
            "the update must not skip it: {sql}"
        );
    }

    #[tokio::test]
    async fn cooldown_query_is_scoped_to_the_rule_and_ignores_resolved_silences() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .into_connection();
        let db = Arc::new(db);
        let service = AlarmService::new(
            db.clone(),
            Arc::new(TrackingNotificationService::new()),
            Arc::new(TrackingJobQueue::new()),
        );
        let request = FireAlarmRequest {
            project_id: Some(1),
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::DeploymentMetricThreshold,
            severity: AlarmSeverity::Warning,
            title: "t".to_string(),
            message: "m".to_string(),
            metadata: Some(serde_json::json!({"rule_id": 42, "source": "otel_metric_alert"})),
        };
        assert!(!service.is_in_cooldown(&request).await.unwrap());
        drop(service);

        let log = Arc::try_unwrap(db)
            .expect("service dropped its connection clone")
            .into_transaction_log();
        // `Debug` escapes the quotes inside the statement text; undo that so the
        // assertions below read the SQL as it was sent.
        let sql = format!("{log:?}").replace("\\\"", "\"");
        assert!(
            sql.contains("\"metadata\" ->> $"),
            "rule identity is read from metadata with bound keys: {sql}"
        );
        assert!(
            sql.contains("\"status\" <> $"),
            "silence needs an open alarm: {sql}"
        );
        // A static rule has no series: both an absent key and a stored JSON
        // `null` must match, so `metadata -> 'series_key'` is read twice.
        assert!(
            sql.matches("\"metadata\" -> $").count() >= 2,
            "an explicit JSON null series key must match too: {sql}"
        );
        assert!(
            sql.contains("String(Some(\"42\"))") && sql.contains("otel_metric_alert"),
            "rule id and source are bound values: {sql}"
        );
        assert!(
            !sql.contains("= 42") && !sql.contains("'rule_id'"),
            "nothing from the metadata may be inlined into the SQL text: {sql}"
        );
    }

    fn rule_request(project_id: i32, rule_id: i32, series: Option<&str>) -> FireAlarmRequest {
        let mut metadata = serde_json::json!({
            "rule_id": rule_id,
            "source": "otel_metric_alert",
        });
        if let Some(series) = series {
            metadata["series_key"] = serde_json::json!([["host", series]]);
            metadata["is_dynamic"] = serde_json::json!(true);
        }
        FireAlarmRequest {
            project_id: Some(project_id),
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: AlarmType::DeploymentMetricThreshold,
            severity: AlarmSeverity::Warning,
            title: format!("Metric threshold breached: rule {rule_id}"),
            message: "value above threshold".to_string(),
            metadata: Some(metadata),
        }
    }

    impl BulkFixture {
        /// Insert an alarm exactly as a rule evaluator would have left it.
        async fn rule_alarm(
            &self,
            request: &FireAlarmRequest,
            status: &str,
            fired_ago: Duration,
            silenced_for: Option<Duration>,
        ) -> i32 {
            alarms::ActiveModel {
                project_id: Set(request.project_id),
                alarm_type: Set(request.alarm_type.as_str().to_string()),
                severity: Set("warning".to_string()),
                status: Set(status.to_string()),
                title: Set(request.title.clone()),
                message: Set(Some(request.message.clone())),
                metadata: Set(request.metadata.clone()),
                fired_at: Set(Utc::now() - fired_ago),
                silenced_until: Set(silenced_for.map(|d| Utc::now() + d)),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .unwrap()
            .id
        }
    }

    #[tokio::test]
    async fn a_recent_alarm_of_one_rule_does_not_suppress_another_rule() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        f.rule_alarm(
            &rule_request(f.project_a, 1, None),
            "firing",
            Duration::seconds(10),
            None,
        )
        .await;

        let other = f
            .service
            .fire_alarm(rule_request(f.project_a, 2, None))
            .await
            .unwrap();
        assert!(other.is_some(), "rule 2 must raise its own alarm");

        let same = f
            .service
            .fire_alarm(rule_request(f.project_a, 1, None))
            .await
            .unwrap();
        assert_eq!(same, None, "rule 1 is still inside its own cooldown");
    }

    #[tokio::test]
    async fn a_silenced_alarm_of_one_rule_does_not_suppress_another_rule() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        // Fired long ago (outside the cooldown) but silenced for another hour.
        f.rule_alarm(
            &rule_request(f.project_a, 1, None),
            "firing",
            Duration::hours(2),
            Some(Duration::hours(1)),
        )
        .await;

        let own = f
            .service
            .fire_alarm(rule_request(f.project_a, 1, None))
            .await
            .unwrap();
        assert_eq!(own, None, "the silenced rule stays muted");

        let other = f
            .service
            .fire_alarm(rule_request(f.project_a, 2, None))
            .await
            .unwrap();
        assert!(other.is_some(), "rule 2 is unaffected by rule 1's silence");
    }

    #[tokio::test]
    async fn a_resolved_alarm_no_longer_suppresses_even_while_silenced() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        f.rule_alarm(
            &rule_request(f.project_a, 1, None),
            "resolved",
            Duration::hours(2),
            Some(Duration::hours(1)),
        )
        .await;

        let fired = f
            .service
            .fire_alarm(rule_request(f.project_a, 1, None))
            .await
            .unwrap();
        assert!(
            fired.is_some(),
            "a new breach after the alarm was resolved must alarm again"
        );
    }

    #[tokio::test]
    async fn an_acknowledged_silenced_alarm_still_suppresses_its_rule() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        f.rule_alarm(
            &rule_request(f.project_a, 1, None),
            "acknowledged",
            Duration::hours(2),
            Some(Duration::hours(1)),
        )
        .await;

        let fired = f
            .service
            .fire_alarm(rule_request(f.project_a, 1, None))
            .await
            .unwrap();
        assert_eq!(fired, None);
    }

    #[tokio::test]
    async fn an_expired_silence_stops_suppressing() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        f.rule_alarm(
            &rule_request(f.project_a, 1, None),
            "firing",
            Duration::hours(3),
            Some(Duration::hours(-1)),
        )
        .await;

        let fired = f
            .service
            .fire_alarm(rule_request(f.project_a, 1, None))
            .await
            .unwrap();
        assert!(fired.is_some());
    }

    #[tokio::test]
    async fn rules_with_the_same_numeric_id_from_different_sources_do_not_collide() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        f.rule_alarm(
            &rule_request(f.project_a, 1, None),
            "firing",
            Duration::seconds(10),
            None,
        )
        .await;

        // Same project, type and rule id, but a `monitoring_alert_rules` alarm
        // (no `source`) is a different rule from the OTel one.
        let mut monitoring = rule_request(f.project_a, 1, None);
        monitoring.metadata = Some(serde_json::json!({"rule_id": 1}));
        let fired = f.service.fire_alarm(monitoring).await.unwrap();
        assert!(fired.is_some());
    }

    #[tokio::test]
    async fn per_series_silence_does_not_cross_series_or_projects() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        f.rule_alarm(
            &rule_request(f.project_a, 1, Some("host-a")),
            "firing",
            Duration::hours(2),
            Some(Duration::hours(1)),
        )
        .await;

        let same_series = f
            .service
            .fire_alarm(rule_request(f.project_a, 1, Some("host-a")))
            .await
            .unwrap();
        assert_eq!(same_series, None);

        let other_series = f
            .service
            .fire_alarm(rule_request(f.project_a, 1, Some("host-b")))
            .await
            .unwrap();
        assert!(other_series.is_some(), "host-b is a different series");

        let other_project = f
            .service
            .fire_alarm(rule_request(f.project_b, 1, Some("host-a")))
            .await
            .unwrap();
        assert!(other_project.is_some(), "project B has its own alarms");
    }

    #[tokio::test]
    async fn rule_alarms_and_rule_less_alarms_do_not_suppress_each_other() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let rule_less = FireAlarmRequest {
            metadata: Some(serde_json::json!({"restart_count": 3})),
            ..rule_request(f.project_a, 1, None)
        };
        f.rule_alarm(&rule_less, "firing", Duration::seconds(10), None)
            .await;

        // A rule-driven alarm of the same type and scope is not the same alarm.
        let by_rule = f
            .service
            .fire_alarm(rule_request(f.project_a, 1, None))
            .await
            .unwrap();
        assert!(by_rule.is_some());

        // ...but a repeat of the rule-less alarm still hits its own cooldown.
        let repeat = f.service.fire_alarm(rule_less).await.unwrap();
        assert_eq!(repeat, None);
    }

    #[tokio::test]
    async fn unsilence_lifts_the_silence_so_the_rule_can_fire_again() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let alarm_id = f
            .rule_alarm(
                &rule_request(f.project_a, 1, None),
                "firing",
                Duration::hours(2),
                Some(Duration::hours(1)),
            )
            .await;
        assert_eq!(
            f.service
                .fire_alarm(rule_request(f.project_a, 1, None))
                .await
                .unwrap(),
            None
        );

        f.service
            .unsilence_alarm(alarm_id, Some(f.project_a))
            .await
            .unwrap();
        let row = alarms::Entity::find_by_id(alarm_id)
            .one(f.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.silenced_until, None);

        // Idempotent: a second call on a now-unsilenced alarm is a no-op.
        f.service
            .unsilence_alarm(alarm_id, Some(f.project_a))
            .await
            .unwrap();

        assert!(f
            .service
            .fire_alarm(rule_request(f.project_a, 1, None))
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn unsilence_is_scoped_to_the_project_and_reports_missing_alarms() {
        let Some(f) = bulk_fixture().await else {
            return;
        };
        let alarm_id = f
            .rule_alarm(
                &rule_request(f.project_a, 1, None),
                "firing",
                Duration::hours(2),
                Some(Duration::hours(1)),
            )
            .await;

        let wrong_project = f
            .service
            .unsilence_alarm(alarm_id, Some(f.project_b))
            .await
            .unwrap_err();
        assert!(
            matches!(wrong_project, AlarmError::NotFound { alarm_id: id, .. } if id == alarm_id),
            "{wrong_project}"
        );
        let missing = f
            .service
            .unsilence_alarm(i32::MAX, Some(f.project_a))
            .await
            .unwrap_err();
        assert!(
            matches!(missing, AlarmError::NotFound { alarm_id: id, .. } if id == i32::MAX),
            "{missing}"
        );
    }
}
