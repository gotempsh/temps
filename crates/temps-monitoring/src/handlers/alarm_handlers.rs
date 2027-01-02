// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for the unified alarms API (Phase 1 of ADR-025).
//!
//! Exposes the EXISTING `AlarmService` query methods over HTTP.
//! No migration, no new table, no changes to how alarms are written.
//!
//! # Route layout (all nested under `/api`)
//!
//! ```text
//! GET  /projects/{project_id}/alarms              — list, paginated, filterable
//!                                                   (`since` / `older_than` age window)
//! GET  /projects/{project_id}/alarms/summary      — counts by status/severity/type/age
//! POST /projects/{project_id}/alarms/{alarm_id}/acknowledge
//! POST /projects/{project_id}/alarms/{alarm_id}/resolve
//! POST /projects/{project_id}/alarms/bulk            — ack/resolve many at once
//! ```

use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::{
    problemdetails::{self, Problem},
    AuditContext, AuditOperation, RequestMetadata,
};
use tracing::error;
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::alarm_service::{
    AlarmAgeBuckets, AlarmFilters, AlarmNotificationState, AlarmService, AlarmSummary, AlarmType,
    BulkAlarmAction, BulkAlarmOutcome, BulkAlarmSelector, MAX_BULK_ALARM_UPDATE,
};

// ---------------------------------------------------------------------------
// AppState
// ---------------------------------------------------------------------------

pub struct AlarmAppState {
    pub alarm_service: Arc<AlarmService>,
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    /// Optional checker for team-based project access (human sessions only).
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// Full alarm representation returned by list/summary endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AlarmResponse {
    pub id: i32,
    /// `None` for host/control-plane-wide alarms with no associated project.
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub container_id: Option<i32>,
    pub service_id: Option<i32>,
    pub alarm_type: String,
    pub severity: String,
    pub status: String,
    pub title: String,
    pub message: Option<String>,
    /// Arbitrary JSON metadata attached by the alarm source.
    pub metadata: Option<serde_json::Value>,
    /// ISO-8601 UTC timestamp when the alarm fired.
    pub fired_at: String,
    /// ISO-8601 UTC timestamp when the alarm was acknowledged, if any.
    pub acknowledged_at: Option<String>,
    /// User ID who acknowledged the alarm, if any.
    pub acknowledged_by: Option<i32>,
    /// ISO-8601 UTC timestamp when the alarm was resolved, if any.
    pub resolved_at: Option<String>,
    /// ISO-8601 UTC timestamp until which new alarms of this alarm's scope
    /// (same type, project, deployment, container, service and alert rule)
    /// are suppressed, if it was silenced. The silence mutes re-fires; it
    /// does not change this alarm's own status. Not cleared when the silence
    /// expires — check against the current time, or compare to `fired_at` on
    /// a *new* alarm of the same scope to know a silence has lapsed.
    pub silenced_until: Option<String>,
    /// ISO-8601 UTC timestamp when the row was created.
    pub created_at: String,
    /// ISO-8601 UTC timestamp when the row was last updated.
    pub updated_at: String,
    /// Whether the alarm's latest notification reached anybody. Absent when
    /// it had none: kept off the notification channels, resolved before it
    /// was sent, or raised before Temps kept track of it.
    pub notification: Option<AlarmNotificationResponse>,
}

/// What became of the latest notification of an alarm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AlarmNotificationResponse {
    /// What it announces: `fired`, `raised` (the severity of an open alarm)
    /// or `resolved`.
    pub kind: String,
    /// `pending`: not delivered yet, and sent again at `next_attempt_at`.
    /// `delivered`: a destination accepted it. `failed`: every attempt
    /// failed, so nobody was told. `no_destination`: no enabled destination
    /// is selected for it. `throttled`: held back as a repeat of a similar
    /// notification.
    pub status: String,
    /// Attempts made.
    pub attempts: i32,
    /// When it is sent next, while `pending`.
    pub next_attempt_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Why it has not been delivered.
    pub reason: Option<String>,
    /// When it was delivered or given up.
    pub settled_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl From<AlarmNotificationState> for AlarmNotificationResponse {
    fn from(state: AlarmNotificationState) -> Self {
        Self {
            kind: state.kind,
            status: state.status,
            attempts: state.attempts,
            next_attempt_at: state.next_attempt_at,
            reason: state.last_error,
            settled_at: state.settled_at,
        }
    }
}

/// `alarms` with what became of their notifications. The alarms are listed
/// without it when that cannot be read.
async fn with_notifications(
    service: &AlarmService,
    alarms: Vec<temps_entities::alarms::Model>,
) -> Vec<AlarmResponse> {
    let ids: Vec<i32> = alarms.iter().map(|alarm| alarm.id).collect();
    let mut states = service
        .notification_states(&ids)
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Failed to read the notifications of the listed alarms");
            Default::default()
        });
    alarms
        .into_iter()
        .map(|alarm| {
            let notification = states.remove(&alarm.id).map(Into::into);
            AlarmResponse {
                notification,
                ..alarm.into()
            }
        })
        .collect()
}

impl From<temps_entities::alarms::Model> for AlarmResponse {
    fn from(m: temps_entities::alarms::Model) -> Self {
        Self {
            id: m.id,
            project_id: m.project_id,
            environment_id: m.environment_id,
            deployment_id: m.deployment_id,
            container_id: m.container_id,
            service_id: m.service_id,
            alarm_type: m.alarm_type,
            severity: m.severity,
            status: m.status,
            title: m.title,
            message: m.message,
            metadata: m.metadata,
            fired_at: m.fired_at.to_rfc3339(),
            acknowledged_at: m.acknowledged_at.map(|t| t.to_rfc3339()),
            acknowledged_by: m.acknowledged_by,
            resolved_at: m.resolved_at.map(|t| t.to_rfc3339()),
            silenced_until: m.silenced_until.map(|t| t.to_rfc3339()),
            created_at: m.created_at.to_rfc3339(),
            updated_at: m.updated_at.to_rfc3339(),
            notification: None,
        }
    }
}

/// Paginated list of alarms.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AlarmListResponse {
    pub items: Vec<AlarmResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// Open (firing or acknowledged) alarms by how long ago they fired. The
/// buckets are disjoint and add up to `total_active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AlarmAgeBucketsResponse {
    /// Fired less than 24 hours ago.
    pub last_24h: u32,
    /// Fired between 24 hours and 7 days ago.
    pub from_1d_to_7d: u32,
    /// Fired 7 days ago or earlier.
    pub older_than_7d: u32,
}

impl From<AlarmAgeBuckets> for AlarmAgeBucketsResponse {
    fn from(buckets: AlarmAgeBuckets) -> Self {
        Self {
            last_24h: buckets.last_24h,
            from_1d_to_7d: buckets.from_1d_to_7d,
            older_than_7d: buckets.older_than_7d,
        }
    }
}

/// Counts of open (firing or acknowledged) alarms.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AlarmSummaryResponse {
    pub total_active: u32,
    pub firing: u32,
    pub acknowledged: u32,
    pub critical: u32,
    pub warning: u32,
    pub by_type: std::collections::HashMap<String, u32>,
    /// Open alarms split by age, so a stale backlog is distinguishable from
    /// new problems.
    pub by_age: AlarmAgeBucketsResponse,
    /// ISO-8601 UTC cut-off the counts are restricted to, when `since` was
    /// given.
    pub since: Option<String>,
}

impl From<AlarmSummary> for AlarmSummaryResponse {
    fn from(s: AlarmSummary) -> Self {
        Self {
            total_active: s.total_active,
            firing: s.firing,
            acknowledged: s.acknowledged,
            critical: s.critical,
            warning: s.warning,
            by_type: s.by_type,
            by_age: s.by_age.into(),
            since: s
                .since
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        }
    }
}

// ---------------------------------------------------------------------------
// Query params
// ---------------------------------------------------------------------------

/// Query parameters for `GET /projects/{project_id}/alarms`.
#[derive(Debug, Default, Deserialize, IntoParams)]
pub struct ListAlarmsQuery {
    /// Filter by alarm type (e.g. `container_restart`, `outage`).
    pub alarm_type: Option<String>,
    /// Filter by status: `firing`, `acknowledged`, or `resolved`.
    pub status: Option<String>,
    /// Filter by severity: `info`, `warning`, or `critical`.
    pub severity: Option<String>,
    /// Filter by environment ID.
    pub environment_id: Option<i32>,
    /// Filter by deployment ID.
    pub deployment_id: Option<i32>,
    /// Filter by external service ID.
    pub service_id: Option<i32>,
    /// Only alarms that fired within this long before now, as a number and a
    /// unit: `m`, `h`, `d` or `w` (e.g. `30m`, `24h`, `7d`).
    pub since: Option<String>,
    /// Only alarms that fired more than this long ago (same format as
    /// `since`), e.g. `7d` for a stale backlog.
    pub older_than: Option<String>,
    /// Page number (1-based, default 1).
    pub page: Option<u64>,
    /// Items per page (default 20, max 100).
    pub page_size: Option<u64>,
}

/// Query parameters for the alarm summary endpoints.
#[derive(Debug, Default, Deserialize, IntoParams)]
pub struct AlarmSummaryQuery {
    /// Only count alarms that fired within this long before now, as a number
    /// and a unit: `m`, `h`, `d` or `w` (e.g. `24h`, `7d`).
    pub since: Option<String>,
}

/// Request body for `POST .../alarms/{alarm_id}/silence`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SilenceAlarmRequest {
    /// How long, in hours (1 to 168), to suppress new alarms of this alarm's
    /// scope: the same type, project, deployment, container, service and
    /// alert rule. The silence covers future re-fires of that scope, not
    /// only this alarm, and ends early if this alarm is resolved. To clear
    /// alarms from the open backlog without muting future ones, resolve them
    /// (acknowledged alarms stay open).
    pub duration_hours: i64,
}

/// Lifecycle transition for `POST .../alarms/bulk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BulkAlarmActionRequest {
    /// Mark firing alarms as acknowledged.
    Acknowledge,
    /// Mark firing or acknowledged alarms as resolved.
    Resolve,
}

impl From<BulkAlarmActionRequest> for BulkAlarmAction {
    fn from(action: BulkAlarmActionRequest) -> Self {
        match action {
            BulkAlarmActionRequest::Acknowledge => BulkAlarmAction::Acknowledge,
            BulkAlarmActionRequest::Resolve => BulkAlarmAction::Resolve,
        }
    }
}

/// Filters selecting "every alarm matching" for a bulk update. Same
/// semantics as the list endpoint's query parameters.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct BulkAlarmFilter {
    /// Filter by alarm type (e.g. `container_crash`).
    pub alarm_type: Option<String>,
    /// Filter by status: `firing` or `acknowledged`.
    pub status: Option<String>,
    /// Filter by severity: `info`, `warning`, or `critical`.
    pub severity: Option<String>,
    /// Filter by environment ID.
    pub environment_id: Option<i32>,
    /// Filter by deployment ID.
    pub deployment_id: Option<i32>,
    /// Only alarms that fired within this long before now (`30m`, `24h`,
    /// `7d`, `2w`).
    pub since: Option<String>,
    /// Only alarms that fired more than this long ago (`7d` clears a stale
    /// backlog without touching new alarms or silencing anything).
    pub older_than: Option<String>,
}

/// Request body for `POST .../alarms/bulk`. Provide exactly one of
/// `alarm_ids` or `filter`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BulkAlarmRequest {
    pub action: BulkAlarmActionRequest,
    /// Explicit alarms to update (at most 1000).
    pub alarm_ids: Option<Vec<i32>>,
    /// Update every alarm matching these filters, up to 1000 per request.
    /// Use `{}` to match all active alarms in scope.
    pub filter: Option<BulkAlarmFilter>,
}

/// Result of a bulk alarm update.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BulkAlarmResponse {
    pub action: BulkAlarmActionRequest,
    /// Number of alarms that changed state.
    pub updated: u64,
    /// IDs of the alarms that changed state.
    pub updated_ids: Vec<i32>,
    /// Requested alarms already in (or past) the target state.
    pub skipped: u64,
    /// Matching alarms left for a follow-up request because this one hit the
    /// per-request limit. Always 0 when `alarm_ids` was used.
    pub remaining: u64,
}

impl BulkAlarmResponse {
    fn new(action: BulkAlarmActionRequest, outcome: BulkAlarmOutcome) -> Self {
        Self {
            action,
            updated: outcome.updated_ids.len() as u64,
            updated_ids: outcome.updated_ids,
            skipped: outcome.skipped,
            remaining: outcome.remaining,
        }
    }
}

/// Longest age window accepted by `since` / `older_than` (10 years).
const MAX_ALARM_AGE_DAYS: i64 = 3650;

/// Parse an age such as `30m`, `24h`, `7d` or `2w` into a duration.
fn parse_alarm_age(value: &str, field: &str) -> Result<chrono::Duration, Problem> {
    let invalid = |reason: String| {
        problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title(format!("Invalid {field}"))
            .with_detail(format!(
                "Invalid {field} '{value}': {reason}. Use a positive number followed by m, h, d or w (e.g. 30m, 24h, 7d, 2w)"
            ))
    };
    let trimmed = value.trim();
    let Some(unit) = trimmed.chars().last() else {
        return Err(invalid("it is empty".to_string()));
    };
    let amount: i64 = trimmed[..trimmed.len() - unit.len_utf8()]
        .parse()
        .map_err(|_| invalid("the amount is not a whole number".to_string()))?;
    if amount <= 0 {
        return Err(invalid("the amount must be greater than zero".to_string()));
    }
    let minutes_per_unit = match unit {
        'm' => 1,
        'h' => 60,
        'd' => 24 * 60,
        'w' => 7 * 24 * 60,
        other => return Err(invalid(format!("unknown unit '{other}'"))),
    };
    let minutes = amount
        .checked_mul(minutes_per_unit)
        .filter(|minutes| *minutes <= MAX_ALARM_AGE_DAYS * 24 * 60)
        .ok_or_else(|| invalid(format!("it exceeds {MAX_ALARM_AGE_DAYS} days")))?;
    Ok(chrono::Duration::minutes(minutes))
}

/// `fired_at` bounds of an age window: (fired at or after, fired before).
type FiredAtBounds = (
    Option<chrono::DateTime<chrono::Utc>>,
    Option<chrono::DateTime<chrono::Utc>>,
);

/// Turn `since` / `older_than` ages into the `fired_at` bounds of
/// [`AlarmFilters`], relative to `now`.
fn parse_age_window(
    since: Option<&str>,
    older_than: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<FiredAtBounds, Problem> {
    let fired_after = since
        .map(|value| parse_alarm_age(value, "since").map(|age| now - age))
        .transpose()?;
    let fired_before = older_than
        .map(|value| parse_alarm_age(value, "older_than").map(|age| now - age))
        .transpose()?;
    if let (Some(after), Some(before)) = (fired_after, fired_before) {
        if after >= before {
            return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid age window")
                .with_detail(format!(
                    "since ({}) must be longer than older_than ({}), otherwise no alarm can match",
                    since.unwrap_or_default(),
                    older_than.unwrap_or_default()
                )));
        }
    }
    Ok((fired_after, fired_before))
}

/// Build list/bulk [`AlarmFilters`] from their shared query fields.
#[allow(clippy::too_many_arguments, reason = "one argument per filter field")]
fn alarm_filters(
    alarm_type: Option<&str>,
    status: Option<&str>,
    severity: Option<&str>,
    environment_id: Option<i32>,
    deployment_id: Option<i32>,
    since: Option<&str>,
    older_than: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<AlarmFilters, Problem> {
    let (fired_after, fired_before) = parse_age_window(since, older_than, now)?;
    Ok(AlarmFilters {
        environment_id,
        deployment_id,
        alarm_type: parse_alarm_type_filter(alarm_type)?,
        status: parse_status_filter(status)?,
        severity: parse_severity_filter(severity)?,
        fired_after,
        fired_before,
    })
}

fn list_filters(params: &ListAlarmsQuery) -> Result<AlarmFilters, Problem> {
    alarm_filters(
        params.alarm_type.as_deref(),
        params.status.as_deref(),
        params.severity.as_deref(),
        params.environment_id,
        params.deployment_id,
        params.since.as_deref(),
        params.older_than.as_deref(),
        chrono::Utc::now(),
    )
}

fn summary_since(
    query: &AlarmSummaryQuery,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, Problem> {
    Ok(parse_age_window(query.since.as_deref(), None, chrono::Utc::now())?.0)
}

fn parse_alarm_type_filter(value: Option<&str>) -> Result<Option<AlarmType>, Problem> {
    match value {
        Some(s) => AlarmType::parse_alarm_type(s).map(Some).ok_or_else(|| {
            problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid alarm_type")
                .with_detail(format!("Unknown alarm type: {}", s))
        }),
        None => Ok(None),
    }
}

fn parse_status_filter(
    value: Option<&str>,
) -> Result<Option<crate::alarm_service::AlarmStatus>, Problem> {
    match value {
        Some("firing") => Ok(Some(crate::alarm_service::AlarmStatus::Firing)),
        Some("acknowledged") => Ok(Some(crate::alarm_service::AlarmStatus::Acknowledged)),
        Some("resolved") => Ok(Some(crate::alarm_service::AlarmStatus::Resolved)),
        Some(s) => Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid status")
            .with_detail(format!(
                "Unknown alarm status '{}': must be firing, acknowledged, or resolved",
                s
            ))),
        None => Ok(None),
    }
}

fn parse_severity_filter(
    value: Option<&str>,
) -> Result<Option<crate::alarm_service::AlarmSeverity>, Problem> {
    match value {
        Some("info") => Ok(Some(crate::alarm_service::AlarmSeverity::Info)),
        Some("warning") => Ok(Some(crate::alarm_service::AlarmSeverity::Warning)),
        Some("critical") => Ok(Some(crate::alarm_service::AlarmSeverity::Critical)),
        Some(s) => Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid severity")
            .with_detail(format!(
                "Unknown severity '{}': must be info, warning, or critical",
                s
            ))),
        None => Ok(None),
    }
}

/// Validate a bulk request body into the service selector.
fn bulk_selector(request: &BulkAlarmRequest) -> Result<BulkAlarmSelector, Problem> {
    match (&request.alarm_ids, &request.filter) {
        (Some(ids), None) => Ok(BulkAlarmSelector::Ids(ids.clone())),
        (None, Some(filter)) => Ok(BulkAlarmSelector::Matching(alarm_filters(
            filter.alarm_type.as_deref(),
            filter.status.as_deref(),
            filter.severity.as_deref(),
            filter.environment_id,
            filter.deployment_id,
            filter.since.as_deref(),
            filter.older_than.as_deref(),
            chrono::Utc::now(),
        )?)),
        (Some(_), Some(_)) | (None, None) => Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Bulk Alarm Request")
            .with_detail(format!(
                "Provide exactly one of `alarm_ids` (at most {MAX_BULK_ALARM_UPDATE}) or `filter`"
            ))),
    }
}

// ---------------------------------------------------------------------------
// Audit structs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct AlarmsBulkUpdatedAudit {
    context: AuditContext,
    project_id: Option<i32>,
    action: BulkAlarmActionRequest,
    /// The explicit IDs the operator submitted, when not using a filter.
    requested_alarm_ids: Option<Vec<i32>>,
    /// The alarms whose state actually changed.
    updated_alarm_ids: Vec<i32>,
    filter: Option<BulkAlarmFilter>,
}

impl AuditOperation for AlarmsBulkUpdatedAudit {
    fn operation_type(&self) -> String {
        match self.action {
            BulkAlarmActionRequest::Acknowledge => "ALARMS_BULK_ACKNOWLEDGED".to_string(),
            BulkAlarmActionRequest::Resolve => "ALARMS_BULK_RESOLVED".to_string(),
        }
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

#[derive(Debug, Clone, Serialize)]
struct AlarmAcknowledgedAudit {
    context: AuditContext,
    alarm_id: i32,
    project_id: Option<i32>,
}

impl AuditOperation for AlarmAcknowledgedAudit {
    fn operation_type(&self) -> String {
        "ALARM_ACKNOWLEDGED".to_string()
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

#[derive(Debug, Clone, Serialize)]
struct AlarmResolvedAudit {
    context: AuditContext,
    alarm_id: i32,
    project_id: Option<i32>,
}

impl AuditOperation for AlarmResolvedAudit {
    fn operation_type(&self) -> String {
        "ALARM_RESOLVED".to_string()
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

#[derive(Debug, Clone, Serialize)]
struct AlarmSilencedAudit {
    context: AuditContext,
    alarm_id: i32,
    project_id: Option<i32>,
    duration_hours: i64,
}

impl AuditOperation for AlarmSilencedAudit {
    fn operation_type(&self) -> String {
        "ALARM_SILENCED".to_string()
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

#[derive(Debug, Clone, Serialize)]
struct AlarmUnsilencedAudit {
    context: AuditContext,
    alarm_id: i32,
    project_id: Option<i32>,
}

impl AuditOperation for AlarmUnsilencedAudit {
    fn operation_type(&self) -> String {
        "ALARM_UNSILENCED".to_string()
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

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// List alarms for a project with optional filters.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/alarms",
    tag = "Alarms",
    operation_id = "listProjectAlarms",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ListAlarmsQuery,
    ),
    responses(
        (status = 200, description = "Paginated list of alarms", body = AlarmListResponse),
        (status = 400, description = "Invalid filter (alarm_type, status, severity, since or older_than)"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_project_alarms(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path(project_id): Path<i32>,
    Query(params): Query<ListAlarmsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let page = params.page.unwrap_or(1);
    let page_size = temps_core::pagination::clamp_page_size(params.page_size);

    let filters = list_filters(&params)?;

    let (items, total) = state
        .alarm_service
        .list_alarms(Some(project_id), filters, page, page_size)
        .await
        .map_err(Problem::from)?;

    let effective_page_size = std::cmp::min(page_size, 100);

    Ok(Json(AlarmListResponse {
        items: with_notifications(&state.alarm_service, items).await,
        total,
        page,
        page_size: effective_page_size,
    }))
}

/// Get open alarm counts by status/severity/type/age for a project
/// (dashboard summary widget), optionally only for alarms fired `since` ago.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/alarms/summary",
    tag = "Alarms",
    operation_id = "getProjectAlarmsSummary",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        AlarmSummaryQuery,
    ),
    responses(
        (status = 200, description = "Alarm summary counts", body = AlarmSummaryResponse),
        (status = 400, description = "Invalid since"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_project_alarms_summary(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<AlarmSummaryQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let since = summary_since(&query)?;
    let summary = state
        .alarm_service
        .get_alarm_summary(Some(project_id), since)
        .await
        .map_err(Problem::from)?;

    Ok(Json(AlarmSummaryResponse::from(summary)))
}

/// Acknowledge a firing alarm (marks it as seen but not resolved).
#[utoipa::path(
    post,
    path = "/projects/{project_id}/alarms/{alarm_id}/acknowledge",
    tag = "Alarms",
    operation_id = "acknowledgeAlarm",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("alarm_id" = i32, Path, description = "Alarm ID"),
    ),
    responses(
        (status = 200, description = "Alarm acknowledged"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alarm not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn acknowledge_alarm(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path((project_id, alarm_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state
        .alarm_service
        .acknowledge_alarm(alarm_id, Some(project_id), auth.user_id())
        .await
        .map_err(Problem::from)?;

    // Audit log — failure is non-fatal
    let audit = AlarmAcknowledgedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        alarm_id,
        project_id: Some(project_id),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for alarm acknowledge {}: {}",
            alarm_id, e
        );
    }

    Ok(StatusCode::OK)
}

/// Resolve an alarm.
#[utoipa::path(
    post,
    path = "/projects/{project_id}/alarms/{alarm_id}/resolve",
    tag = "Alarms",
    operation_id = "resolveAlarm",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("alarm_id" = i32, Path, description = "Alarm ID"),
    ),
    responses(
        (status = 200, description = "Alarm resolved"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alarm not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn resolve_alarm(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path((project_id, alarm_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state
        .alarm_service
        .resolve_alarm(alarm_id, Some(project_id))
        .await
        .map_err(Problem::from)?;

    // Audit log — failure is non-fatal
    let audit = AlarmResolvedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        alarm_id,
        project_id: Some(project_id),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for alarm resolve {}: {}",
            alarm_id, e
        );
    }

    Ok(StatusCode::OK)
}

/// Silence an alarm's scope: for the chosen duration, new alarms of the same
/// type, project, deployment, container, service and alert rule are not
/// raised or notified. This mutes future re-fires, not just this alarm, and
/// does not resolve it. To clear alarms from the open backlog without muting
/// new ones, resolve them (`POST .../alarms/bulk` accepts `older_than`);
/// acknowledged alarms stay open.
#[utoipa::path(
    post,
    path = "/projects/{project_id}/alarms/{alarm_id}/silence",
    tag = "Alarms",
    operation_id = "silenceAlarm",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("alarm_id" = i32, Path, description = "Alarm ID"),
    ),
    request_body = SilenceAlarmRequest,
    responses(
        (status = 200, description = "Alarm silenced"),
        (status = 400, description = "Invalid duration"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alarm not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn silence_alarm(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path((project_id, alarm_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(body): Json<SilenceAlarmRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    if !(1..=168).contains(&body.duration_hours) {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid duration")
            .with_detail("duration_hours must be between 1 and 168 (7 days)"));
    }

    state
        .alarm_service
        .silence_alarm(
            alarm_id,
            Some(project_id),
            chrono::Duration::hours(body.duration_hours),
        )
        .await
        .map_err(Problem::from)?;

    // Audit log — failure is non-fatal
    let audit = AlarmSilencedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        alarm_id,
        project_id: Some(project_id),
        duration_hours: body.duration_hours,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for alarm silence {}: {}",
            alarm_id, e
        );
    }

    Ok(StatusCode::OK)
}

/// Lift an alarm's silence before it expires, so the next breach of the same
/// alert notifies again.
#[utoipa::path(
    delete,
    path = "/projects/{project_id}/alarms/{alarm_id}/silence",
    tag = "Alarms",
    operation_id = "unsilenceAlarm",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("alarm_id" = i32, Path, description = "Alarm ID"),
    ),
    responses(
        (status = 200, description = "Alarm unsilenced (or it was not silenced)"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alarm not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn unsilence_alarm(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path((project_id, alarm_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    state
        .alarm_service
        .unsilence_alarm(alarm_id, Some(project_id))
        .await
        .map_err(Problem::from)?;

    // Audit log — failure is non-fatal
    let audit = AlarmUnsilencedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        alarm_id,
        project_id: Some(project_id),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for alarm unsilence {}: {}",
            alarm_id, e
        );
    }

    Ok(StatusCode::OK)
}

/// Shared body of the project and system bulk endpoints: run the update and
/// audit it. Audit failure is logged and never fails the request.
async fn run_bulk_alarm_update(
    state: &AlarmAppState,
    project_id: Option<i32>,
    user_id: i32,
    metadata: &RequestMetadata,
    request: BulkAlarmRequest,
) -> Result<BulkAlarmResponse, Problem> {
    let selector = bulk_selector(&request)?;
    let outcome = state
        .alarm_service
        .bulk_update_alarms(project_id, selector, request.action.into(), user_id)
        .await
        .map_err(Problem::from)?;
    let response = BulkAlarmResponse::new(request.action, outcome);

    // Audited even when nothing changed: the attempt itself (and its
    // filter) is part of the record.
    let audit = AlarmsBulkUpdatedAudit {
        context: AuditContext {
            user_id,
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        action: request.action,
        requested_alarm_ids: request.alarm_ids,
        updated_alarm_ids: response.updated_ids.clone(),
        filter: request.filter,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for bulk alarm {:?} in project {:?}: {}",
            request.action, project_id, e
        );
    }

    Ok(response)
}

/// Acknowledge or resolve many alarms of a project at once — either the
/// explicit `alarm_ids` or every alarm matching `filter`. A filter with
/// `older_than` (and optionally `alarm_type`) clears a stale backlog without
/// silencing anything: alarms that fire later are raised and notified as
/// usual.
#[utoipa::path(
    post,
    path = "/projects/{project_id}/alarms/bulk",
    tag = "Alarms",
    operation_id = "bulkUpdateProjectAlarms",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = BulkAlarmRequest,
    responses(
        (status = 200, description = "Alarms updated", body = BulkAlarmResponse),
        (status = 400, description = "Invalid selection or filter"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "An alarm in alarm_ids is not in this project"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn bulk_update_project_alarms(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<BulkAlarmRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let response =
        run_bulk_alarm_update(&state, Some(project_id), auth.user_id(), &metadata, request).await?;
    Ok(Json(response))
}

// ---------------------------------------------------------------------------
// System alarms — host/control-plane-wide alarms with no associated project
// (disk space, worker node offline/resource pressure). Gated on
// `SystemAdmin` rather than a project permission, since there is no project
// to scope access to.
// ---------------------------------------------------------------------------

/// List host/control-plane-wide alarms with optional filters.
#[utoipa::path(
    get,
    path = "/system/alarms",
    tag = "Alarms",
    operation_id = "listSystemAlarms",
    params(ListAlarmsQuery),
    responses(
        (status = 200, description = "Paginated list of system alarms", body = AlarmListResponse),
        (status = 400, description = "Invalid filter (alarm_type, status, severity, since or older_than)"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_system_alarms(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Query(params): Query<ListAlarmsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);

    let page = params.page.unwrap_or(1);
    let page_size = temps_core::pagination::clamp_page_size(params.page_size);

    let filters = list_filters(&params)?;

    let (items, total) = state
        .alarm_service
        .list_alarms(None, filters, page, page_size)
        .await
        .map_err(Problem::from)?;

    let effective_page_size = std::cmp::min(page_size, 100);

    Ok(Json(AlarmListResponse {
        items: with_notifications(&state.alarm_service, items).await,
        total,
        page,
        page_size: effective_page_size,
    }))
}

/// Get open alarm counts by status/severity/type/age for system alarms
/// (dashboard summary widget), optionally only for alarms fired `since` ago.
#[utoipa::path(
    get,
    path = "/system/alarms/summary",
    tag = "Alarms",
    operation_id = "getSystemAlarmsSummary",
    params(AlarmSummaryQuery),
    responses(
        (status = 200, description = "System alarm summary counts", body = AlarmSummaryResponse),
        (status = 400, description = "Invalid since"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_system_alarms_summary(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Query(query): Query<AlarmSummaryQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);

    let since = summary_since(&query)?;
    let summary = state
        .alarm_service
        .get_alarm_summary(None, since)
        .await
        .map_err(Problem::from)?;

    Ok(Json(AlarmSummaryResponse::from(summary)))
}

/// Acknowledge a firing system alarm.
#[utoipa::path(
    post,
    path = "/system/alarms/{alarm_id}/acknowledge",
    tag = "Alarms",
    operation_id = "acknowledgeSystemAlarm",
    params(("alarm_id" = i32, Path, description = "Alarm ID")),
    responses(
        (status = 200, description = "Alarm acknowledged"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alarm not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn acknowledge_system_alarm(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path(alarm_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);

    state
        .alarm_service
        .acknowledge_alarm(alarm_id, None, auth.user_id())
        .await
        .map_err(Problem::from)?;

    let audit = AlarmAcknowledgedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        alarm_id,
        project_id: None,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for system alarm acknowledge {}: {}",
            alarm_id, e
        );
    }

    Ok(StatusCode::OK)
}

/// Resolve a system alarm.
#[utoipa::path(
    post,
    path = "/system/alarms/{alarm_id}/resolve",
    tag = "Alarms",
    operation_id = "resolveSystemAlarm",
    params(("alarm_id" = i32, Path, description = "Alarm ID")),
    responses(
        (status = 200, description = "Alarm resolved"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alarm not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn resolve_system_alarm(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path(alarm_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);

    state
        .alarm_service
        .resolve_alarm(alarm_id, None)
        .await
        .map_err(Problem::from)?;

    let audit = AlarmResolvedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        alarm_id,
        project_id: None,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for system alarm resolve {}: {}",
            alarm_id, e
        );
    }

    Ok(StatusCode::OK)
}

/// Silence a system alarm's scope: for the chosen duration, new alarms of the
/// same type and scope are not raised or notified. This mutes future
/// re-fires, not just this alarm, and does not resolve it. To clear alarms
/// from the open backlog without muting new ones, resolve them
/// (`POST /system/alarms/bulk` accepts `older_than`); acknowledged alarms
/// stay open.
#[utoipa::path(
    post,
    path = "/system/alarms/{alarm_id}/silence",
    tag = "Alarms",
    operation_id = "silenceSystemAlarm",
    params(("alarm_id" = i32, Path, description = "Alarm ID")),
    request_body = SilenceAlarmRequest,
    responses(
        (status = 200, description = "Alarm silenced"),
        (status = 400, description = "Invalid duration"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alarm not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn silence_system_alarm(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path(alarm_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(body): Json<SilenceAlarmRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);

    if !(1..=168).contains(&body.duration_hours) {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid duration")
            .with_detail("duration_hours must be between 1 and 168 (7 days)"));
    }

    state
        .alarm_service
        .silence_alarm(alarm_id, None, chrono::Duration::hours(body.duration_hours))
        .await
        .map_err(Problem::from)?;

    let audit = AlarmSilencedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        alarm_id,
        project_id: None,
        duration_hours: body.duration_hours,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for system alarm silence {}: {}",
            alarm_id, e
        );
    }

    Ok(StatusCode::OK)
}

/// Lift a system alarm's silence before it expires.
#[utoipa::path(
    delete,
    path = "/system/alarms/{alarm_id}/silence",
    tag = "Alarms",
    operation_id = "unsilenceSystemAlarm",
    params(("alarm_id" = i32, Path, description = "Alarm ID")),
    responses(
        (status = 200, description = "Alarm unsilenced (or it was not silenced)"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alarm not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn unsilence_system_alarm(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Path(alarm_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);

    state
        .alarm_service
        .unsilence_alarm(alarm_id, None)
        .await
        .map_err(Problem::from)?;

    let audit = AlarmUnsilencedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        alarm_id,
        project_id: None,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for system alarm unsilence {}: {}",
            alarm_id, e
        );
    }

    Ok(StatusCode::OK)
}

/// Acknowledge or resolve many system alarms at once — either the explicit
/// `alarm_ids` or every system alarm matching `filter`.
#[utoipa::path(
    post,
    path = "/system/alarms/bulk",
    tag = "Alarms",
    operation_id = "bulkUpdateSystemAlarms",
    request_body = BulkAlarmRequest,
    responses(
        (status = 200, description = "Alarms updated", body = BulkAlarmResponse),
        (status = 400, description = "Invalid selection or filter"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "An alarm in alarm_ids is not a system alarm"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn bulk_update_system_alarms(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AlarmAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<BulkAlarmRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SystemAdmin);

    let response = run_bulk_alarm_update(&state, None, auth.user_id(), &metadata, request).await?;
    Ok(Json(response))
}

// ---------------------------------------------------------------------------
// Route configuration
// ---------------------------------------------------------------------------

pub fn configure_routes() -> Router<Arc<AlarmAppState>> {
    Router::new()
        .route("/projects/{project_id}/alarms", get(list_project_alarms))
        .route(
            "/projects/{project_id}/alarms/summary",
            get(get_project_alarms_summary),
        )
        .route(
            "/projects/{project_id}/alarms/bulk",
            post(bulk_update_project_alarms),
        )
        .route(
            "/projects/{project_id}/alarms/{alarm_id}/acknowledge",
            post(acknowledge_alarm),
        )
        .route(
            "/projects/{project_id}/alarms/{alarm_id}/resolve",
            post(resolve_alarm),
        )
        .route(
            "/projects/{project_id}/alarms/{alarm_id}/silence",
            post(silence_alarm).delete(unsilence_alarm),
        )
        .route("/system/alarms", get(list_system_alarms))
        .route("/system/alarms/summary", get(get_system_alarms_summary))
        .route("/system/alarms/bulk", post(bulk_update_system_alarms))
        .route(
            "/system/alarms/{alarm_id}/acknowledge",
            post(acknowledge_system_alarm),
        )
        .route(
            "/system/alarms/{alarm_id}/resolve",
            post(resolve_system_alarm),
        )
        .route(
            "/system/alarms/{alarm_id}/silence",
            post(silence_system_alarm).delete(unsilence_system_alarm),
        )
}

// ---------------------------------------------------------------------------
// OpenAPI doc
// ---------------------------------------------------------------------------

#[derive(OpenApi)]
#[openapi(
    paths(
        list_project_alarms,
        get_project_alarms_summary,
        acknowledge_alarm,
        resolve_alarm,
        silence_alarm,
        unsilence_alarm,
        bulk_update_project_alarms,
        list_system_alarms,
        get_system_alarms_summary,
        acknowledge_system_alarm,
        resolve_system_alarm,
        silence_system_alarm,
        unsilence_system_alarm,
        bulk_update_system_alarms,
    ),
    components(schemas(
        AlarmResponse,
        AlarmNotificationResponse,
        AlarmListResponse,
        AlarmSummaryResponse,
        AlarmAgeBucketsResponse,
        SilenceAlarmRequest,
        BulkAlarmRequest,
        BulkAlarmActionRequest,
        BulkAlarmFilter,
        BulkAlarmResponse,
    )),
    info(
        title = "Alarms API",
        description = "Read/ack/resolve API over the unified alarms table (ADR-025 Phase 1).",
        version = "1.0.0"
    ),
    tags(
        (name = "Alarms", description = "Unified alarm history — list, summarise, acknowledge, resolve")
    )
)]
pub struct AlarmsApiDoc;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alarm_service::{AlarmError, AlarmSummary, AlarmType};
    use async_trait::async_trait;
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::sync::Arc;
    use temps_core::jobs::QueueError;
    use temps_core::notifications::{EmailMessage, NotificationData, NotificationError};
    use temps_entities::alarms;

    // ── Minimal stubs ──────────────────────────────────────────────────

    struct NoopNotificationService;

    #[async_trait]
    impl temps_core::notifications::NotificationService for NoopNotificationService {
        async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(false)
        }
    }

    struct NoopJobQueue;

    #[async_trait]
    impl temps_core::JobQueue for NoopJobQueue {
        async fn send(&self, _: temps_core::Job) -> Result<(), QueueError> {
            Ok(())
        }
        fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
            unimplemented!()
        }
    }

    fn sample_alarm(id: i32) -> alarms::Model {
        alarms::Model {
            id,
            project_id: Some(1),
            environment_id: Some(1),
            deployment_id: Some(10),
            container_id: None,
            service_id: None,
            alarm_type: "container_restart".to_string(),
            severity: "warning".to_string(),
            status: "firing".to_string(),
            title: format!("Test alarm {}", id),
            message: Some("test message".to_string()),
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

    fn make_alarm_service(db: sea_orm::DatabaseConnection) -> Arc<AlarmService> {
        Arc::new(AlarmService::new(
            Arc::new(db),
            Arc::new(NoopNotificationService),
            Arc::new(NoopJobQueue),
        ))
    }

    // ── AlarmResponse::from tests ──────────────────────────────────────

    #[test]
    fn test_alarm_response_from_model() {
        let model = sample_alarm(42);
        let resp = AlarmResponse::from(model.clone());

        assert_eq!(resp.id, 42);
        assert_eq!(resp.project_id, Some(1));
        assert_eq!(resp.alarm_type, "container_restart");
        assert_eq!(resp.severity, "warning");
        assert_eq!(resp.status, "firing");
        assert_eq!(resp.title, "Test alarm 42");
        assert!(resp.acknowledged_at.is_none());
        assert!(resp.resolved_at.is_none());
        // fired_at is an ISO-8601 string ending with timezone offset
        assert!(
            resp.fired_at.contains('T'),
            "fired_at should be ISO-8601: {}",
            resp.fired_at
        );
    }

    #[test]
    fn test_alarm_response_optional_fields() {
        let mut model = sample_alarm(1);
        model.acknowledged_at = Some(Utc::now());
        model.acknowledged_by = Some(99);
        model.resolved_at = Some(Utc::now());

        let resp = AlarmResponse::from(model);
        assert!(resp.acknowledged_at.is_some());
        assert_eq!(resp.acknowledged_by, Some(99));
        assert!(resp.resolved_at.is_some());
    }

    // ── AlarmSummaryResponse::from tests ──────────────────────────────

    #[test]
    fn test_alarm_summary_response_from() {
        let mut summary = AlarmSummary {
            firing: 3,
            acknowledged: 1,
            total_active: 4,
            critical: 2,
            warning: 2,
            ..Default::default()
        };
        summary.by_type.insert("outage".to_string(), 2);

        let resp = AlarmSummaryResponse::from(summary);
        assert_eq!(resp.firing, 3);
        assert_eq!(resp.acknowledged, 1);
        assert_eq!(resp.total_active, 4);
        assert_eq!(resp.by_type.get("outage"), Some(&2));
    }

    // ── From<AlarmError> for Problem tests ────────────────────────────

    #[test]
    fn test_alarm_not_found_maps_to_404() {
        let err = AlarmError::NotFound {
            alarm_id: 5,
            project_id: Some(1),
        };
        let problem = Problem::from(err);
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
    }

    #[test]
    fn test_alarm_database_error_maps_to_500() {
        let err = AlarmError::Database {
            operation: "test".to_string(),
            reason: "connection refused".to_string(),
        };
        let problem = Problem::from(err);
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn test_alarm_notification_error_maps_to_500() {
        let err = AlarmError::Notification {
            alarm_id: 1,
            reason: "smtp error".to_string(),
        };
        let problem = Problem::from(err);
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn test_alarm_queue_error_maps_to_500() {
        let err = AlarmError::Queue {
            alarm_id: 1,
            reason: "channel closed".to_string(),
        };
        let problem = Problem::from(err);
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    }

    // ── list_alarms service-layer tests (via MockDatabase) ────────────

    #[tokio::test]
    async fn test_list_alarms_success() {
        let alarms = vec![sample_alarm(2), sample_alarm(1)];

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(2)),
            }]])
            .append_query_results(vec![alarms])
            .into_connection();

        let service = make_alarm_service(db);
        let (items, total) = service
            .list_alarms(Some(1), AlarmFilters::default(), 1, 20)
            .await
            .unwrap();

        assert_eq!(total, 2);
        assert_eq!(items.len(), 2);
    }

    #[tokio::test]
    async fn test_list_alarms_empty() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(0)),
            }]])
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();

        let service = make_alarm_service(db);
        let (items, total) = service
            .list_alarms(Some(1), AlarmFilters::default(), 1, 20)
            .await
            .unwrap();

        assert_eq!(total, 0);
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn test_list_alarms_with_type_filter() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[maplit::btreemap! {
                "num_items" => sea_orm::Value::BigInt(Some(1)),
            }]])
            .append_query_results(vec![vec![sample_alarm(1)]])
            .into_connection();

        let service = make_alarm_service(db);
        let filters = AlarmFilters {
            alarm_type: Some(AlarmType::ContainerRestart),
            ..Default::default()
        };
        let (items, total) = service.list_alarms(Some(1), filters, 1, 20).await.unwrap();

        assert_eq!(total, 1);
        assert_eq!(items[0].alarm_type, "container_restart");
    }

    // ── acknowledge_alarm not-found test ──────────────────────────────

    #[tokio::test]
    async fn test_acknowledge_alarm_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();

        let service = make_alarm_service(db);
        let result = service.acknowledge_alarm(999, Some(1), 42).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            AlarmError::NotFound {
                alarm_id: 999,
                project_id: Some(1)
            }
        ));

        // Error maps to 404
        let problem = Problem::from(err);
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
    }

    // ── resolve_alarm not-found test ──────────────────────────────────

    #[tokio::test]
    async fn test_resolve_alarm_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<alarms::Model>::new()])
            .into_connection();

        let service = make_alarm_service(db);
        let result = service.resolve_alarm(888, Some(1)).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            AlarmError::NotFound {
                alarm_id: 888,
                project_id: Some(1)
            }
        ));

        let problem = Problem::from(err);
        assert_eq!(problem.status_code, StatusCode::NOT_FOUND);
    }

    // ── resolve_alarm success test ────────────────────────────────────

    #[tokio::test]
    async fn test_resolve_alarm_success() {
        let alarm = sample_alarm(1);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // find_by_id query
            .append_query_results(vec![vec![alarm.clone()]])
            // update query (returns updated model)
            .append_query_results(vec![vec![alarm]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let service = make_alarm_service(db);
        let result = service.resolve_alarm(1, Some(1)).await;
        assert!(result.is_ok());
    }

    // ── acknowledge_alarm success test ────────────────────────────────

    #[tokio::test]
    async fn test_acknowledge_alarm_success() {
        let alarm = sample_alarm(1);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![alarm.clone()]])
            .append_query_results(vec![vec![alarm]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let service = make_alarm_service(db);
        let result = service.acknowledge_alarm(1, Some(1), 42).await;
        assert!(result.is_ok());
    }

    // ── AlarmFilters default ──────────────────────────────────────────

    #[test]
    fn test_alarm_filters_default_all_none() {
        let f = AlarmFilters::default();
        assert!(f.environment_id.is_none());
        assert!(f.deployment_id.is_none());
        assert!(f.alarm_type.is_none());
        assert!(f.status.is_none());
        assert!(f.severity.is_none());
    }

    // ── OpenAPI schema sanity ─────────────────────────────────────────

    #[test]
    fn test_alarms_api_doc_generates() {
        use utoipa::OpenApi as _;
        let doc = AlarmsApiDoc::openapi();
        assert!(doc
            .paths
            .paths
            .contains_key("/projects/{project_id}/alarms"));
        assert!(doc
            .paths
            .paths
            .contains_key("/projects/{project_id}/alarms/summary"));
        assert!(doc
            .paths
            .paths
            .contains_key("/projects/{project_id}/alarms/{alarm_id}/acknowledge"));
        assert!(doc
            .paths
            .paths
            .contains_key("/projects/{project_id}/alarms/{alarm_id}/resolve"));
    }

    #[test]
    fn bulk_request_requires_exactly_one_selector() {
        let request =
            |alarm_ids: Option<Vec<i32>>, filter: Option<BulkAlarmFilter>| BulkAlarmRequest {
                action: BulkAlarmActionRequest::Resolve,
                alarm_ids,
                filter,
            };
        assert!(bulk_selector(&request(None, None)).is_err());
        assert!(bulk_selector(&request(Some(vec![1]), Some(BulkAlarmFilter::default()))).is_err());
        assert!(matches!(
            bulk_selector(&request(Some(vec![1, 2]), None)),
            Ok(BulkAlarmSelector::Ids(ids)) if ids == vec![1, 2]
        ));
        assert!(matches!(
            bulk_selector(&request(None, Some(BulkAlarmFilter::default()))),
            Ok(BulkAlarmSelector::Matching(_))
        ));
    }

    #[test]
    fn bulk_request_rejects_unknown_filter_values() {
        for filter in [
            BulkAlarmFilter {
                alarm_type: Some("not_a_type".to_string()),
                ..Default::default()
            },
            BulkAlarmFilter {
                status: Some("sleeping".to_string()),
                ..Default::default()
            },
            BulkAlarmFilter {
                severity: Some("urgent".to_string()),
                ..Default::default()
            },
        ] {
            let result = bulk_selector(&BulkAlarmRequest {
                action: BulkAlarmActionRequest::Acknowledge,
                alarm_ids: None,
                filter: Some(filter),
            });
            assert!(result.is_err());
        }
    }

    #[test]
    fn bulk_request_action_uses_snake_case_on_the_wire() {
        let request: BulkAlarmRequest = serde_json::from_str(
            r#"{"action":"acknowledge","filter":{"alarm_type":"container_crash"}}"#,
        )
        .unwrap();
        assert_eq!(request.action, BulkAlarmActionRequest::Acknowledge);
        assert_eq!(
            request.filter.and_then(|f| f.alarm_type).as_deref(),
            Some("container_crash")
        );
    }

    // ── Age windows (`since` / `older_than`) ──────────────────────────

    #[test]
    fn alarm_ages_parse_minutes_hours_days_and_weeks() {
        for (value, minutes) in [
            ("30m", 30),
            ("24h", 24 * 60),
            ("7d", 7 * 24 * 60),
            (" 2w ", 14 * 24 * 60),
        ] {
            assert_eq!(
                parse_alarm_age(value, "since").unwrap(),
                chrono::Duration::minutes(minutes),
                "{value}"
            );
        }
    }

    #[test]
    fn invalid_alarm_ages_are_400_problems_naming_the_field() {
        for value in ["", "7", "d", "0d", "-1h", "1.5h", "7y", "99999w"] {
            let problem = parse_alarm_age(value, "older_than").unwrap_err();
            assert_eq!(problem.status_code, StatusCode::BAD_REQUEST, "{value:?}");
            let detail = problem
                .body
                .get("detail")
                .and_then(|detail| detail.as_str())
                .unwrap_or_default()
                .to_string();
            assert!(detail.contains("older_than"), "{value:?}: {detail}");
        }
    }

    #[test]
    fn an_empty_age_window_is_rejected() {
        let now = Utc::now();
        assert!(parse_age_window(Some("1d"), Some("7d"), now).is_err());
        assert!(parse_age_window(Some("7d"), Some("7d"), now).is_err());
        let (after, before) = parse_age_window(Some("30d"), Some("7d"), now).unwrap();
        assert_eq!(after, Some(now - chrono::Duration::days(30)));
        assert_eq!(before, Some(now - chrono::Duration::days(7)));
    }

    #[test]
    fn list_query_age_window_becomes_fired_at_bounds() {
        let query = ListAlarmsQuery {
            since: Some("24h".to_string()),
            ..Default::default()
        };
        let before = Utc::now();
        let filters = list_filters(&query).unwrap();
        let after = filters.fired_after.unwrap();
        assert!(after <= before - chrono::Duration::hours(24) + chrono::Duration::seconds(5));
        assert!(after >= before - chrono::Duration::hours(24) - chrono::Duration::seconds(5));
        assert!(filters.fired_before.is_none());
    }

    #[test]
    fn bulk_filter_older_than_selects_a_stale_backlog() {
        let request: BulkAlarmRequest = serde_json::from_str(
            r#"{"action":"resolve","filter":{"alarm_type":"container_restart","older_than":"7d"}}"#,
        )
        .unwrap();
        let Ok(BulkAlarmSelector::Matching(filters)) = bulk_selector(&request) else {
            panic!("a filter request must select by filter");
        };
        assert_eq!(filters.alarm_type, Some(AlarmType::ContainerRestart));
        assert!(filters.fired_after.is_none());
        let cutoff = filters.fired_before.unwrap();
        let expected = Utc::now() - chrono::Duration::days(7);
        assert!((cutoff - expected).num_seconds().abs() < 5);

        let bad: BulkAlarmRequest =
            serde_json::from_str(r#"{"action":"resolve","filter":{"older_than":"soon"}}"#).unwrap();
        assert!(bulk_selector(&bad).is_err());
    }

    #[test]
    fn summary_response_carries_age_buckets_and_the_window() {
        let since = chrono::DateTime::parse_from_rfc3339("2026-11-28T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let summary = AlarmSummary {
            total_active: 6,
            firing: 6,
            by_age: AlarmAgeBuckets {
                last_24h: 1,
                from_1d_to_7d: 2,
                older_than_7d: 3,
            },
            since: Some(since),
            ..Default::default()
        };
        let body = serde_json::to_value(AlarmSummaryResponse::from(summary)).unwrap();
        assert_eq!(body["by_age"]["last_24h"], 1);
        assert_eq!(body["by_age"]["from_1d_to_7d"], 2);
        assert_eq!(body["by_age"]["older_than_7d"], 3);
        assert_eq!(body["since"], "2026-11-28T10:00:00Z");
        // Fields that existed before keep their names.
        for field in [
            "total_active",
            "firing",
            "acknowledged",
            "critical",
            "warning",
            "by_type",
        ] {
            assert!(body.get(field).is_some(), "missing {field}");
        }
    }

    #[test]
    fn openapi_documents_the_age_window_and_silence_scope() {
        use utoipa::OpenApi as _;
        let doc = serde_json::to_value(AlarmsApiDoc::openapi()).unwrap();
        let params = |path: &str| -> Vec<String> {
            doc["paths"][path]["get"]["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert!(params("/projects/{project_id}/alarms/summary").contains(&"since".to_string()));
        assert!(params("/system/alarms/summary").contains(&"since".to_string()));
        let list = params("/projects/{project_id}/alarms");
        assert!(list.contains(&"since".to_string()) && list.contains(&"older_than".to_string()));
        let silence =
            doc["paths"]["/projects/{project_id}/alarms/{alarm_id}/silence"]["post"].to_string();
        assert!(silence.contains("future re-fires"), "{silence}");
        let bulk_filter = doc["components"]["schemas"]["BulkAlarmFilter"]["properties"].clone();
        assert!(bulk_filter.get("older_than").is_some());
    }

    // ── Router: auth, permissions and Problem Details ─────────────────

    fn session(role: temps_authz::Role) -> temps_authz::AuthContext {
        let user = temps_entities::users::Model {
            id: 1,
            name: "Test".into(),
            email: "test@example.com".into(),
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
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        temps_authz::AuthContext::new_session(user, role)
    }

    struct NoAudit;

    #[async_trait]
    impl temps_core::AuditLogger for NoAudit {
        async fn create_audit_log(
            &self,
            _: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }

    async fn get(
        db: sea_orm::DatabaseConnection,
        auth: Option<temps_authz::AuthContext>,
        uri: &str,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt as _;
        let state = Arc::new(AlarmAppState {
            alarm_service: make_alarm_service(db),
            audit_service: Arc::new(NoAudit),
            project_access_checker: None,
        });
        let mut request = axum::http::Request::builder()
            .method("GET")
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = configure_routes()
            .with_state(state)
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    fn empty_db() -> sea_orm::DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres).into_connection()
    }

    #[tokio::test]
    async fn summary_routes_require_auth_and_the_right_permission() {
        for uri in [
            "/projects/1/alarms/summary?since=24h",
            "/system/alarms/summary?since=24h",
        ] {
            let (status, _) = get(empty_db(), None, uri).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }
        // A plain user cannot read host-wide system alarms.
        let (status, body) = get(
            empty_db(),
            Some(session(temps_authz::Role::User)),
            "/system/alarms/summary",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body["title"].is_string(), "{body}");
    }

    #[tokio::test]
    async fn an_invalid_since_is_a_400_problem_before_any_query() {
        for uri in [
            "/projects/1/alarms/summary?since=yesterday",
            "/projects/1/alarms?since=7d&older_than=30d",
            "/system/alarms?older_than=0h",
        ] {
            // The mock has no results queued: reaching the database would fail.
            let (status, body) =
                get(empty_db(), Some(session(temps_authz::Role::Admin)), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            assert!(body["detail"].is_string(), "{uri}: {body}");
        }
    }

    #[tokio::test]
    async fn summary_with_since_returns_age_buckets() {
        let row = maplit::btreemap! {
            "status" => sea_orm::Value::String(Some(Box::new("firing".to_string()))),
            "severity" => sea_orm::Value::String(Some(Box::new("critical".to_string()))),
            "alarm_type" => sea_orm::Value::String(Some(Box::new("container_crash".to_string()))),
            "cnt" => sea_orm::Value::BigInt(Some(2)),
            "last_24h" => sea_orm::Value::BigInt(Some(2)),
            "from_1d_to_7d" => sea_orm::Value::BigInt(Some(0)),
            "older_than_7d" => sea_orm::Value::BigInt(Some(0)),
        };
        // One grouped query: every count comes from the same snapshot.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![row]])
            .into_connection();

        let (status, body) = get(
            db,
            Some(session(temps_authz::Role::Admin)),
            "/projects/1/alarms/summary?since=24h",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total_active"], 2);
        assert_eq!(body["by_age"]["last_24h"], 2);
        assert_eq!(body["by_type"]["container_crash"], 2);
        assert!(body["since"].as_str().unwrap().ends_with('Z'), "{body}");
    }

    /// An alarm nobody was told of says so wherever alarms are listed.
    #[tokio::test]
    async fn listed_alarms_say_what_became_of_their_notification() {
        for uri in ["/projects/1/alarms", "/system/alarms"] {
            let state = maplit::btreemap! {
                "alarm_id" => sea_orm::Value::Int(Some(2)),
                "kind" => "fired".into(),
                "status" => "failed".into(),
                "attempts" => sea_orm::Value::Int(Some(10)),
                "next_attempt_at" => sea_orm::Value::ChronoDateTimeUtc(None),
                "last_error" => "No destination accepted it".into(),
                "settled_at" => Utc::now().into(),
            };
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[maplit::btreemap! {
                    "num_items" => sea_orm::Value::BigInt(Some(2)),
                }]])
                .append_query_results([[sample_alarm(2), sample_alarm(1)]])
                .append_query_results([[state]])
                .into_connection();
            let (status, body) = get(db, Some(session(temps_authz::Role::Admin)), uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            let alarms = body["items"].as_array().unwrap();
            assert_eq!(alarms[0]["notification"]["status"], "failed", "{uri}");
            assert_eq!(alarms[0]["notification"]["attempts"], 10, "{uri}");
            assert_eq!(
                alarms[0]["notification"]["reason"], "No destination accepted it",
                "{uri}"
            );
            assert!(alarms[1].get("notification").is_none_or(|n| n.is_null()));
        }
    }

    /// #2435: `page_size=0` used to panic the paginator (a 503 at the proxy).
    /// It is served as the smallest page and reported as such.
    #[tokio::test]
    async fn a_zero_page_size_is_served_as_one_not_a_panic() {
        for (uri, role) in [
            ("/projects/1/alarms?page_size=0", temps_authz::Role::Admin),
            ("/system/alarms?page_size=0", temps_authz::Role::Admin),
        ] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[maplit::btreemap! {
                    "num_items" => sea_orm::Value::BigInt(Some(0)),
                }]])
                .append_query_results(vec![Vec::<temps_entities::alarms::Model>::new()])
                .into_connection();
            let (status, body) = get(db, Some(session(role)), uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert_eq!(body["page_size"], 1, "{uri}: {body}");
        }
    }
}
