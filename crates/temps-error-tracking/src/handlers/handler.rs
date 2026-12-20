// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::audit::{AuditContext, ErrorGroupUpdatedAudit};
use super::types::AppState;
use crate::services::{ErrorEventDomain, ErrorGroupDomain, ErrorTrackingError};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Json,
    routing::get,
    Extension, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::{DateTime, RequestMetadata};
use utoipa::{IntoParams, OpenApi, ToSchema};

#[derive(OpenApi)]
#[openapi(
    paths(
        list_global_error_groups,
        list_error_groups,
        get_error_group,
        update_error_group,
        list_error_events,
        get_error_event,
        get_error_stats,
        get_error_dashboard_stats,
        get_error_time_series,
        has_error_groups,
    ),
    components(schemas(
        GlobalErrorGroupResponse,
        GlobalErrorGroupsResponse,
        GlobalErrorGroupsQuery,
        ErrorGroupResponse,
        ErrorGroupDeploymentResponse,
        ErrorEventResponse,
        ErrorGroupStatsResponse,
        ErrorDashboardStatsResponse,
        ErrorTimeSeriesDataResponse,
        ListErrorGroupsQuery,
        ListErrorEventsQuery,
        UpdateErrorGroupRequest,
        ErrorDashboardStatsQuery,
        ErrorTimeSeriesQuery,
        HasErrorGroupsResponse,
        PaginatedErrorGroupsResponse,
        PaginatedErrorEventsResponse,
        PaginationMeta,
    )),
    tags(
        (name = "error-tracking", description = "Error tracking data fetching endpoints")
    )
)]
pub struct ErrorTrackingApiDoc;

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .merge(super::feedback_handler::routes())
        .merge(super::attachment_handler::routes())
        .merge(super::source_control_handler::routes())
        .merge(super::group_workflow_handler::routes())
        .merge(super::assignee_handler::routes())
        .merge(super::activity_handler::routes())
        .merge(super::saved_search_handler::routes())
        .merge(super::performance_handler::routes())
        .merge(super::issue_template_handler::routes())
        .merge(super::inbound_filter_handler::routes())
        .merge(super::auto_resolve_handler::routes())
        .merge(super::event_lookup_handler::routes())
        .merge(super::release_handler::routes())
        .merge(super::release_health_handler::routes())
        .merge(super::client_outcome_handler::routes())
        .route("/error-groups", get(list_global_error_groups))
        .route(
            "/projects/{project_id}/error-groups",
            get(list_error_groups),
        )
        .route(
            "/projects/{project_id}/error-groups/{group_id}",
            get(get_error_group).put(update_error_group),
        )
        .route(
            "/projects/{project_id}/error-groups/{group_id}/events",
            get(list_error_events),
        )
        .route(
            "/projects/{project_id}/error-groups/{group_id}/events/{event_id}",
            get(get_error_event),
        )
        .route("/projects/{project_id}/error-stats", get(get_error_stats))
        .route(
            "/projects/{project_id}/error-dashboard-stats",
            get(get_error_dashboard_stats),
        )
        .route(
            "/projects/{project_id}/error-time-series",
            get(get_error_time_series),
        )
        .route(
            "/projects/{project_id}/has-error-groups",
            get(has_error_groups),
        )
}

// ===== Request/Response Types =====

#[derive(Debug, Deserialize, ToSchema, IntoParams)]
pub struct ListErrorGroupsQuery {
    #[serde(default = "default_page")]
    pub page: u64,
    #[serde(default = "default_page_size")]
    pub page_size: u64,
    pub status: Option<String>,
    pub environment_id: Option<i32>,
    pub start_date: Option<DateTime>,
    pub end_date: Option<DateTime>,
    pub sort_by: Option<String>,
    #[serde(default = "default_sort_order")]
    pub sort_order: String,
    /// Only groups with this assignee: `me` (you, or a team you are in),
    /// `none`, `user:<id>` or `team:<id>`.
    pub assignee: Option<String>,
    /// Case-insensitive text in the title, error type or message.
    pub search: Option<String>,
    /// `error` or `performance`; omitted for both.
    pub issue_type: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema, IntoParams)]
pub struct ListErrorEventsQuery {
    #[serde(default = "default_page")]
    pub page: u64,
    #[serde(default = "default_page_size")]
    pub page_size: u64,
    /// Exact native user ID match.
    pub user_id: Option<String>,
    /// Exact tag match; supply tag_value together with this field.
    pub tag_key: Option<String>,
    pub tag_value: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UpdateErrorGroupRequest {
    pub status: String,
    /// Deprecated: assign by email. Prefer
    /// `PUT /projects/{project_id}/error-groups/{group_id}/assignee`.
    /// - `Some("user@example.com")`: assigns the user with that email; an
    ///   email that is no user's is refused.
    /// - `Some("")` (empty string): unassigns the group.
    /// - `null` / field omitted: leaves the assignee unchanged.
    ///
    /// The status `assigned` is accepted and stored as `unresolved`.
    pub assigned_to: Option<String>,
    /// With `status: ignored`: when the group comes back. Omitted, the next
    /// event reopens it.
    pub ignore: Option<super::group_workflow_handler::IgnoreConditionsRequest>,
    /// With `status: resolved` (or `action: resolve`): resolved in the next
    /// release. Events from the project's newest release at this moment, or
    /// an older one, or with no release, keep it resolved; an event from a
    /// newer release reopens it. Fails when the project has no release yet.
    #[serde(default)]
    pub in_next_release: bool,
    /// With `status: resolved` (or `action: resolve`): resolved in the
    /// project's newest release. An event from it or a newer release reopens
    /// it; one from an older release, or with no release, does not. Fails
    /// when the project has no release yet.
    #[serde(default)]
    pub in_current_release: bool,
    /// With `status: resolved` (or `action: resolve`): resolved in this
    /// release (a version or commit SHA, 1 to 250 characters), seen yet or
    /// not. An event from it or a newer release reopens it; one from an
    /// older release, or with no release, does not. At most one of
    /// `in_next_release`, `in_current_release` and `in_release` is set.
    #[serde(default)]
    pub in_release: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema, IntoParams)]
pub struct ErrorTimeSeriesQuery {
    pub start_time: DateTime,
    pub end_time: DateTime,
    /// Time bucket size (e.g., "1h", "15m", "1d", "1 hour", "30 minutes")
    #[serde(default = "default_interval")]
    #[schema(example = "1h")]
    pub bucket: String,
    /// Filter chart data to a specific environment.
    /// Always AND-combined with project_id — an environment from a different project
    /// returns zero-filled buckets rather than cross-project data.
    pub environment_id: Option<i32>,
}

#[derive(Debug, Deserialize, ToSchema, IntoParams)]
pub struct ErrorDashboardStatsQuery {
    pub start_time: DateTime,
    pub end_time: DateTime,
    pub environment_id: Option<i32>,
    pub compare_to_previous: Option<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorGroupStatsResponse {
    pub total_groups: i64,
    pub unresolved_groups: i64,
    pub resolved_groups: i64,
    pub ignored_groups: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorTimeSeriesDataResponse {
    pub timestamp: String,
    pub count: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorDashboardStatsResponse {
    pub total_errors: i64,
    pub total_errors_previous_period: i64,
    pub total_errors_change_percent: f64,
    pub error_groups: i64,
    pub error_groups_previous_period: i64,
    pub start_time: DateTime,
    pub end_time: DateTime,
    pub comparison_start_time: Option<DateTime>,
    pub comparison_end_time: Option<DateTime>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorGroupResponse {
    pub id: i32,
    /// Short, human ID of the issue (`SLUG-12`): the project slug and a
    /// per-project number. Paste it in a commit as "Fixes SLUG-12" to resolve
    /// the issue when the commit is pushed.
    pub short_id: Option<String>,
    pub title: String,
    pub error_type: String,
    pub message_template: Option<String>,
    pub first_seen: String,
    pub last_seen: String,
    pub total_count: i32,
    pub status: String,
    /// Deprecated: a free-text assignee from before assignees were users or
    /// teams, kept read-only when it matched no user. Use `assignee`.
    pub assigned_to: Option<String>,
    /// The user or team the group is assigned to.
    pub assignee: Option<crate::services::group_workflow::GroupAssignee>,
    /// Set when this group was merged into another one. Its events and count
    /// stay with it so the merge can be undone, it is left out of lists, and
    /// its future events land in the group named here.
    pub merged_into_group_id: Option<i32>,
    /// While the group is ignored with conditions: when it comes back.
    pub ignore: Option<crate::services::types::GroupIgnoreState>,
    /// While the group is resolved in the next release: the release it was
    /// resolved after.
    pub resolution: Option<crate::services::types::GroupResolutionState>,
    /// `error`, or `performance` for an issue a trace detector filed: an
    /// N+1 query, a slow database query, consecutive HTTP calls or an
    /// oversized payload.
    pub issue_type: String,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub visitor_id: Option<i32>,
    pub created_at: String,
    pub updated_at: String,
    /// Count of error events within the requested time window.
    /// Present only when `start_date` and `end_date` were supplied on the list request.
    pub events_in_range: Option<i64>,
    /// Count of distinct affected visitors/users within the requested time window.
    /// Present only when `start_date` and `end_date` were supplied on the list request.
    pub affected_users: Option<i64>,
    /// The deployment this group's `deployment_id` points to, resolved to its commit info.
    /// `None` when the group has no linked deployment.
    pub deployment: Option<ErrorGroupDeploymentResponse>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorGroupDeploymentResponse {
    pub id: i32,
    pub commit_hash: Option<String>,
    pub commit_message: Option<String>,
    pub branch: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorEventResponse {
    pub id: i64,
    pub error_group_id: i32,
    pub timestamp: String,
    pub created_at: String,
    /// Source of the error event (e.g., "sentry", "custom", "bugsnag")
    pub source: Option<String>,
    /// Full error event data (contains raw Sentry event or custom error data)
    pub data: Option<serde_json::Value>,
    /// The group's short ID (`SLUG-12`), on a single event; `null` in a
    /// list of one group's events, and for a group an older binary inserted.
    pub group_short_id: Option<String>,
    /// Stored attachments of the event, in a list of a group's events;
    /// `null` on a single event, whose attachments are listed on their own.
    pub attachment_count: Option<u32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HasErrorGroupsResponse {
    pub has_error_groups: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PaginatedErrorGroupsResponse {
    pub data: Vec<ErrorGroupResponse>,
    pub pagination: PaginationMeta,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PaginationMeta {
    pub page: u64,
    pub page_size: u64,
    pub total_count: u64,
    pub total_pages: u64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PaginatedErrorEventsResponse {
    pub data: Vec<ErrorEventResponse>,
    pub pagination: PaginationMeta,
}

fn default_page() -> u64 {
    1
}
fn default_page_size() -> u64 {
    20
}
fn default_sort_order() -> String {
    "desc".to_string()
}
fn default_interval() -> String {
    "1h".to_string()
}

// ===== Conversions =====

impl From<ErrorGroupDomain> for ErrorGroupResponse {
    fn from(group: ErrorGroupDomain) -> Self {
        Self {
            id: group.id,
            short_id: group.short_id,
            title: group.title,
            error_type: group.error_type,
            message_template: group.message_template,
            first_seen: group.first_seen.to_rfc3339(),
            last_seen: group.last_seen.to_rfc3339(),
            total_count: group.total_count,
            status: group.status,
            assigned_to: group.assigned_to,
            assignee: group.assignee,
            merged_into_group_id: group.merged_into_group_id,
            ignore: group.ignore,
            resolution: group.resolution,
            issue_type: group.issue_type,
            project_id: group.project_id,
            environment_id: group.environment_id,
            deployment_id: group.deployment_id,
            visitor_id: group.visitor_id,
            created_at: group.created_at.to_rfc3339(),
            updated_at: group.updated_at.to_rfc3339(),
            events_in_range: group.events_in_range,
            affected_users: group.affected_users,
            deployment: group.deployment.map(|d| ErrorGroupDeploymentResponse {
                id: d.id,
                commit_hash: d.commit_hash,
                commit_message: d.commit_message,
                branch: d.branch,
            }),
        }
    }
}

impl From<ErrorEventDomain> for ErrorEventResponse {
    fn from(event: ErrorEventDomain) -> Self {
        Self {
            id: event.id,
            error_group_id: event.error_group_id,
            timestamp: event.timestamp.to_rfc3339(),
            created_at: event.created_at.to_rfc3339(),
            source: event.source,
            data: event.data,
            group_short_id: None,
            attachment_count: None,
        }
    }
}

// ===== Error Handling =====

#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorResponse {
    pub error: String,
    pub details: Option<String>,
}

impl From<ErrorTrackingError> for temps_core::problemdetails::Problem {
    fn from(err: ErrorTrackingError) -> Self {
        use temps_core::problemdetails;
        match err {
            ErrorTrackingError::ProjectNotFound { project_id } => {
                temps_core::api_problems::project_not_found(project_id)
            }
            ErrorTrackingError::GroupNotFound | ErrorTrackingError::EventNotFound => {
                problemdetails::new(StatusCode::NOT_FOUND)
                    .with_title("Not Found")
                    .with_detail(err.to_string())
            }
            ErrorTrackingError::GroupsNotFound {
                project_id,
                ref group_ids,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/error-groups-not-found")
                .title("Error Groups Not Found")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("group_ids", group_ids.clone())
                .build(),
            ErrorTrackingError::SdkEventNotFound {
                project_id,
                ref event_id,
                searched_days,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/error-event-not-found")
                .title("Error Event Not Found")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("event_id", event_id.clone())
                .value("searched_days", searched_days)
                .build(),
            ErrorTrackingError::GroupNotInProject {
                project_id,
                group_id,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/error-group-not-found")
                .title("Error Group Not Found")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("group_id", group_id)
                .build(),
            ErrorTrackingError::CommentNotFound {
                group_id,
                comment_id,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/error-group-comment-not-found")
                .title("Comment Not Found")
                .detail(err.to_string())
                .value("group_id", group_id)
                .value("comment_id", comment_id)
                .build(),
            ErrorTrackingError::NotCommentAuthor {
                group_id,
                comment_id,
                ..
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_("https://temps.sh/probs/not-comment-author")
                .title("Not The Comment's Author")
                .detail(err.to_string())
                .value("group_id", group_id)
                .value("comment_id", comment_id)
                .build(),
            ErrorTrackingError::SavedSearchNotFound {
                project_id,
                saved_search_id,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/error-saved-search-not-found")
                .title("Saved Search Not Found")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("saved_search_id", saved_search_id)
                .build(),
            ErrorTrackingError::FingerprintsNotInGroup {
                group_id,
                ref fingerprints,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/fingerprints-not-in-error-group")
                .title("Fingerprints Not In Error Group")
                .detail(err.to_string())
                .value("group_id", group_id)
                .value("fingerprints", fingerprints.clone())
                .build(),
            ErrorTrackingError::GroupAlreadyMerged {
                group_id,
                merged_into_group_id,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/error-group-already-merged")
                .title("Error Group Already Merged")
                .detail(err.to_string())
                .value("group_id", group_id)
                .value("merged_into_group_id", merged_into_group_id)
                .build(),
            ErrorTrackingError::AttachmentNotFound {
                project_id,
                attachment_id,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/error-attachment-not-found")
                .title("Attachment Not Found")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("attachment_id", attachment_id)
                .build(),
            ErrorTrackingError::AttachmentStorageUnavailable { project_id, .. } => {
                temps_core::error_builder::ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                    .type_("https://temps.sh/probs/error-attachment-storage-unavailable")
                    .title("Attachment Storage Unavailable")
                    .detail(err.to_string())
                    .value("project_id", project_id)
                    .value("setup_path", "/storage")
                    .build()
            }
            ErrorTrackingError::IssueLinkNotFound { .. }
            | ErrorTrackingError::IssueAlreadyLinked { .. }
            | ErrorTrackingError::IssueLinkLimit { .. }
            | ErrorTrackingError::IssueCreationInProgress { .. }
            | ErrorTrackingError::IssueOpenedNotLinked { .. }
            | ErrorTrackingError::SourceControlUnavailable { .. }
            | ErrorTrackingError::SourceControl { .. } => issue_link_problem(err),
            ErrorTrackingError::InboundFilterNotFound {
                project_id,
                filter_id,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/error-inbound-filter-not-found")
                .title("Inbound Filter Not Found")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("filter_id", filter_id)
                .build(),
            ErrorTrackingError::NotSavedSearchOwner {
                project_id,
                saved_search_id,
                ..
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::FORBIDDEN)
                .type_("https://temps.sh/probs/not-saved-search-owner")
                .title("Not The Saved Search's Owner")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("saved_search_id", saved_search_id)
                .build(),
            ErrorTrackingError::SavedSearchExists {
                project_id,
                ref name,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/error-saved-search-exists")
                .title("Saved Search Already Exists")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("name", name.clone())
                .build(),
            ErrorTrackingError::SavedSearchLimit {
                project_id,
                user_id,
                limit,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .type_("https://temps.sh/probs/error-saved-search-limit")
                .title("Saved Search Limit Reached")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("user_id", user_id)
                .value("limit", limit)
                .build(),
            ErrorTrackingError::InboundPatternFilterExists {
                project_id,
                ref kind,
                filter_id,
                ..
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/error-inbound-filter-exists")
                .title("Inbound Filter Already Exists")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("kind", kind.clone())
                .value("filter_id", filter_id)
                .build(),
            ErrorTrackingError::InboundFilterExists {
                project_id,
                ref kind,
            } => temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/error-inbound-filter-exists")
                .title("Inbound Filter Already Exists")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("kind", kind.clone())
                .build(),
            ErrorTrackingError::InboundFilterLimit { project_id, limit } => {
                temps_core::error_builder::ErrorBuilder::new(StatusCode::BAD_REQUEST)
                    .type_("https://temps.sh/probs/error-inbound-filter-limit")
                    .title("Inbound Filter Limit Reached")
                    .detail(err.to_string())
                    .value("project_id", project_id)
                    .value("limit", limit)
                    .build()
            }
            ErrorTrackingError::GroupIsMergeTarget { group_id } => {
                temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                    .type_("https://temps.sh/probs/error-group-is-merge-target")
                    .title("Error Group Is A Merge Target")
                    .detail(err.to_string())
                    .value("group_id", group_id)
                    .build()
            }
            ErrorTrackingError::GroupNotMerged { group_id } => {
                temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                    .type_("https://temps.sh/probs/error-group-not-merged")
                    .title("Error Group Is Not Merged")
                    .detail(err.to_string())
                    .value("group_id", group_id)
                    .build()
            }
            ErrorTrackingError::InvalidFingerprint | ErrorTrackingError::Validation(_) => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Validation Error")
                    .with_detail(err.to_string())
            }
            ErrorTrackingError::AlertRuleLimitReached { .. }
            | ErrorTrackingError::AlertRuleNotFound { .. }
            | ErrorTrackingError::AlertRuleEnvironmentNotFound { .. }
            | ErrorTrackingError::AlertRuleIssueRepositoryMissing { .. }
            | ErrorTrackingError::AlertRuleNameTaken { .. }
            | ErrorTrackingError::InvalidAlertRule { .. } => alert_rule_problem(err),
            ErrorTrackingError::PayloadTooLarge { .. } => {
                problemdetails::new(StatusCode::PAYLOAD_TOO_LARGE)
                    .with_title("Payload Too Large")
                    .with_detail(err.to_string())
            }
            ErrorTrackingError::Database(_) | ErrorTrackingError::EmbeddingService(_) => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail(err.to_string())
            }
        }
    }
}

/// The problem for an error alert rule error. Every other error maps as
/// [`From<ErrorTrackingError> for Problem`] maps it.
fn alert_rule_problem(err: ErrorTrackingError) -> temps_core::problemdetails::Problem {
    match err {
        ErrorTrackingError::AlertRuleLimitReached {
            project_id, limit, ..
        } => temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
            .type_("https://temps.sh/probs/alert-rule-limit-reached")
            .title("Alert Rule Limit Reached")
            .detail(err.to_string())
            .value("project_id", project_id)
            .value("limit", limit)
            .build(),
        ErrorTrackingError::AlertRuleNotFound {
            project_id,
            rule_id,
        } => temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
            .type_("https://temps.sh/probs/alert-rule-not-found")
            .title("Alert Rule Not Found")
            .detail(err.to_string())
            .value("project_id", project_id)
            .value("rule_id", rule_id)
            .build(),
        ErrorTrackingError::AlertRuleEnvironmentNotFound {
            project_id,
            environment_id,
        } => temps_core::error_builder::ErrorBuilder::new(StatusCode::BAD_REQUEST)
            .type_("https://temps.sh/probs/invalid-alert-rule")
            .title("Invalid Alert Rule")
            .detail(err.to_string())
            .value("project_id", project_id)
            .value("environment_id", environment_id)
            .value("field", "environment_filter")
            .build(),
        ErrorTrackingError::AlertRuleIssueRepositoryMissing {
            project_id,
            ref setup_path,
            ..
        } => {
            let mut problem = temps_core::error_builder::ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .type_("https://temps.sh/probs/alert-rule-repository-missing")
                .title("No Repository To Open Issues In")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value("field", "open_issue");
            if let Some(setup_path) = setup_path {
                problem = problem.value("setup_path", setup_path.as_str());
            }
            problem.build()
        }
        ErrorTrackingError::AlertRuleNameTaken {
            project_id,
            rule_id,
            ..
        } => temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
            .type_("https://temps.sh/probs/alert-rule-name-taken")
            .title("Alert Rule Name Taken")
            .detail(err.to_string())
            .value("project_id", project_id)
            .value("rule_id", rule_id)
            .build(),
        ErrorTrackingError::InvalidAlertRule { field, .. } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::BAD_REQUEST)
                .type_("https://temps.sh/probs/invalid-alert-rule")
                .title("Invalid Alert Rule")
                .detail(err.to_string())
                .value("field", field)
                .build()
        }
        other => temps_core::problemdetails::Problem::from(other),
    }
}

/// The Problem for a failure linking or opening a git issue for a group.
fn issue_link_problem(err: ErrorTrackingError) -> temps_core::problemdetails::Problem {
    match err {
        ErrorTrackingError::IssueLinkNotFound { group_id, link_id } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/error-issue-link-not-found")
                .title("Issue Link Not Found")
                .detail(err.to_string())
                .value("group_id", group_id)
                .value("link_id", link_id)
                .build()
        }
        ErrorTrackingError::IssueAlreadyLinked { group_id, ref url } => {
            let url = url.clone();
            temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/error-issue-already-linked")
                .title("Issue Already Linked")
                .detail(err.to_string())
                .value("group_id", group_id)
                .value("url", url)
                .build()
        }
        ErrorTrackingError::IssueLinkLimit { group_id, limit } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/error-issue-link-limit")
                .title("Too Many Linked Issues")
                .detail(err.to_string())
                .value("group_id", group_id)
                .value("limit", limit)
                .build()
        }
        ErrorTrackingError::IssueCreationInProgress { group_id } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/error-issue-creation-in-progress")
                .title("Issue Creation In Progress")
                .detail(err.to_string())
                .value("group_id", group_id)
                .build()
        }
        ErrorTrackingError::IssueOpenedNotLinked {
            group_id,
            number,
            ref url,
            ref source,
        } => {
            let url = url.clone();
            temps_core::error_builder::ErrorBuilder::new(issue_not_linked_status(source))
                .type_("https://temps.sh/probs/error-issue-opened-not-linked")
                .title("Issue Opened But Not Linked")
                .detail(err.to_string())
                .value("group_id", group_id)
                .value("number", number)
                .value("url", url)
                .build()
        }
        ErrorTrackingError::SourceControlUnavailable { project_id, .. } => {
            temps_core::error_builder::ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
                .type_("https://temps.sh/probs/source-control-unavailable")
                .title("Source Control Unavailable")
                .detail(err.to_string())
                .value("project_id", project_id)
                .value(
                    "setup_path",
                    crate::services::source_control::GIT_PROVIDERS_PATH,
                )
                .build()
        }
        ErrorTrackingError::SourceControl {
            project_id,
            ref source,
        } => {
            let (status, kind, title) = source_control_status(source);
            temps_core::error_builder::ErrorBuilder::new(status)
                .type_(kind)
                .title(title)
                .detail(err.to_string())
                .value("project_id", project_id)
                .build()
        }
        other => temps_core::problemdetails::Problem::from(other),
    }
}

impl axum::response::IntoResponse for ErrorTrackingError {
    fn into_response(self) -> axum::response::Response {
        let (status, message) = match self {
            ErrorTrackingError::Database(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Database error: {}", e),
            ),
            ErrorTrackingError::GroupNotFound => {
                (StatusCode::NOT_FOUND, "Error group not found".to_string())
            }
            ErrorTrackingError::NotCommentAuthor { .. }
            | ErrorTrackingError::NotSavedSearchOwner { .. } => {
                (StatusCode::FORBIDDEN, self.to_string())
            }
            ErrorTrackingError::GroupsNotFound { .. }
            | ErrorTrackingError::GroupNotInProject { .. }
            | ErrorTrackingError::CommentNotFound { .. }
            | ErrorTrackingError::SavedSearchNotFound { .. }
            | ErrorTrackingError::InboundFilterNotFound { .. }
            | ErrorTrackingError::AttachmentNotFound { .. }
            | ErrorTrackingError::SdkEventNotFound { .. }
            | ErrorTrackingError::FingerprintsNotInGroup { .. } => {
                (StatusCode::NOT_FOUND, self.to_string())
            }
            ErrorTrackingError::AttachmentStorageUnavailable { .. } => {
                (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
            }
            ErrorTrackingError::IssueLinkNotFound { .. } => {
                (StatusCode::NOT_FOUND, self.to_string())
            }
            ErrorTrackingError::IssueAlreadyLinked { .. }
            | ErrorTrackingError::IssueLinkLimit { .. }
            | ErrorTrackingError::IssueCreationInProgress { .. } => {
                (StatusCode::CONFLICT, self.to_string())
            }
            ErrorTrackingError::IssueOpenedNotLinked { ref source, .. } => {
                (issue_not_linked_status(source), self.to_string())
            }
            ErrorTrackingError::SourceControlUnavailable { .. } => {
                (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
            }
            ErrorTrackingError::SourceControl { ref source, .. } => {
                (source_control_status(source).0, self.to_string())
            }
            ErrorTrackingError::GroupAlreadyMerged { .. }
            | ErrorTrackingError::GroupIsMergeTarget { .. }
            | ErrorTrackingError::GroupNotMerged { .. }
            | ErrorTrackingError::InboundFilterExists { .. }
            | ErrorTrackingError::InboundPatternFilterExists { .. }
            | ErrorTrackingError::SavedSearchExists { .. } => {
                (StatusCode::CONFLICT, self.to_string())
            }
            ErrorTrackingError::InboundFilterLimit { .. }
            | ErrorTrackingError::SavedSearchLimit { .. } => {
                (StatusCode::BAD_REQUEST, self.to_string())
            }
            ErrorTrackingError::EventNotFound => {
                (StatusCode::NOT_FOUND, "Error event not found".to_string())
            }
            ErrorTrackingError::InvalidFingerprint => {
                (StatusCode::BAD_REQUEST, "Invalid fingerprint".to_string())
            }
            ErrorTrackingError::EmbeddingService(msg) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Embedding service error: {}", msg),
            ),
            ErrorTrackingError::Validation(msg) => (
                StatusCode::BAD_REQUEST,
                format!("Validation error: {}", msg),
            ),
            ErrorTrackingError::ProjectNotFound { .. } => {
                (StatusCode::NOT_FOUND, "Project not found".to_string())
            }
            ErrorTrackingError::AlertRuleLimitReached { .. }
            | ErrorTrackingError::AlertRuleNameTaken { .. } => {
                (StatusCode::CONFLICT, self.to_string())
            }
            ErrorTrackingError::AlertRuleNotFound { .. } => {
                (StatusCode::NOT_FOUND, self.to_string())
            }
            ErrorTrackingError::AlertRuleEnvironmentNotFound { .. }
            | ErrorTrackingError::AlertRuleIssueRepositoryMissing { .. }
            | ErrorTrackingError::InvalidAlertRule { .. } => {
                (StatusCode::BAD_REQUEST, self.to_string())
            }
            ErrorTrackingError::PayloadTooLarge {
                field,
                limit_bytes,
                actual_bytes,
            } => (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "Payload too large: '{}' exceeds {} bytes (got {})",
                    field, limit_bytes, actual_bytes
                ),
            ),
        };

        (
            status,
            Json(ErrorResponse {
                error: message,
                details: None,
            }),
        )
            .into_response()
    }
}

// ===== Handlers =====

/// List error groups for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-groups",
    responses(
        (status = 200, description = "Paginated list of error groups", body = PaginatedErrorGroupsResponse),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ListErrorGroupsQuery
    ),
    tag = "error-tracking"
)]
pub async fn list_error_groups(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
    Query(query): Query<ListErrorGroupsQuery>,
) -> Result<Json<PaginatedErrorGroupsResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    // The page the service serves, so the response reports that one.
    let page = temps_core::pagination::clamp_page(Some(query.page));
    let page_size = query.page_size.clamp(1, 100);
    let refine = crate::services::types::GroupListRefinement {
        assignee: query
            .assignee
            .as_deref()
            .filter(|a| !a.trim().is_empty())
            .map(|a| crate::services::group_workflow::AssigneeFilter::parse(a, auth.user_id()))
            .transpose()?,
        search: query.search,
        issue_type: query.issue_type.filter(|t| !t.trim().is_empty()),
    };

    let (groups, total_count) = state
        .error_tracking_service
        .list_error_groups(
            project_id,
            Some(page),
            Some(page_size),
            query.status,
            query.environment_id,
            query.sort_by,
            Some(query.sort_order),
            query.start_date.map(|d| d.into()),
            query.end_date.map(|d| d.into()),
            &refine,
        )
        .await?;

    let total_pages = if total_count > 0 {
        (total_count as f64 / page_size as f64).ceil() as u64
    } else {
        0
    };

    Ok(Json(PaginatedErrorGroupsResponse {
        data: groups.into_iter().map(ErrorGroupResponse::from).collect(),
        pagination: PaginationMeta {
            page,
            page_size,
            total_count,
            total_pages,
        },
    }))
}

/// Get a specific error group
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-groups/{group_id}",
    responses(
        (status = 200, description = "Error group details", body = ErrorGroupResponse),
        (status = 404, description = "Error group not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("group_id" = i32, Path, description = "Error group ID")
    ),
    tag = "error-tracking"
)]
pub async fn get_error_group(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path((project_id, group_id)): Path<(i32, i32)>,
) -> Result<Json<ErrorGroupResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let group = state
        .error_tracking_service
        .get_error_group(group_id, project_id)
        .await?;

    Ok(Json(ErrorGroupResponse::from(group)))
}

/// Update error group status
#[utoipa::path(
    put,
    path = "/projects/{project_id}/error-groups/{group_id}",
    request_body = UpdateErrorGroupRequest,
    responses(
        (status = 200, description = "Error group updated successfully"),
        (status = 404, description = "Error group not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("group_id" = i32, Path, description = "Error group ID")
    ),
    tag = "error-tracking"
)]
pub async fn update_error_group(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path((project_id, group_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateErrorGroupRequest>,
) -> Result<StatusCode, Problem> {
    permission_guard!(auth, ErrorTrackingWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    // Legacy assignee by email (ADR 111, D1.6): resolved to a user and set
    // through the assignee route, so it is checked and audited the same way.
    if let Some(assigned_to) = request.assigned_to.as_deref() {
        let assignee = if assigned_to.trim().is_empty() {
            None
        } else {
            Some(
                state
                    .error_tracking_service
                    .workflow
                    .user_by_email(assigned_to)
                    .await?,
            )
        };
        super::assignee_handler::assign_and_audit(
            &state, &auth, &metadata, project_id, group_id, assignee,
        )
        .await?;
    }
    let resolution = crate::services::group_workflow::ReleaseResolution::from_request(
        request.in_next_release,
        request.in_current_release,
        request.in_release.clone(),
    )?;
    let resolved_in_release = state
        .error_tracking_service
        .update_error_group_status(
            group_id,
            project_id,
            request.status.clone(),
            request.ignore.clone().map(Into::into),
            resolution,
        )
        .await?;
    super::activity_handler::record_activity(
        &state,
        project_id,
        &[group_id],
        crate::services::group_workflow::ActivityKind::StatusChanged,
        auth.user_id_opt(),
        crate::services::group_workflow::ActivityDetails {
            status: crate::services::error_crud_service::canonical_group_status(&request.status)
                .ok()
                .map(str::to_string),
            in_next_release: request.in_next_release,
            release: resolved_in_release.clone(),
            ..Default::default()
        },
    )
    .await;

    let audit = ErrorGroupUpdatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        group_id,
        status: request.status,
        assigned_to: request.assigned_to,
        ignore: request.ignore,
        in_next_release: request.in_next_release,
        in_current_release: request.in_current_release,
        in_release: resolved_in_release,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(
            project_id,
            group_id,
            "Failed to create error-group update audit log: {}",
            e
        );
    }

    Ok(StatusCode::OK)
}

/// List error events for a specific group
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-groups/{group_id}/events",
    responses(
        (status = 200, description = "Paginated list of error events", body = PaginatedErrorEventsResponse),
        (status = 400, description = "Invalid metadata filters"),
        (status = 404, description = "Error group not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("group_id" = i32, Path, description = "Error group ID"),
        ListErrorEventsQuery
    ),
    tag = "error-tracking"
)]
pub async fn list_error_events(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path((project_id, group_id)): Path<(i32, i32)>,
    Query(query): Query<ListErrorEventsQuery>,
) -> Result<Json<PaginatedErrorEventsResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let page = temps_core::pagination::clamp_page(Some(query.page));
    let page_size = query.page_size.clamp(1, 100);

    let (events, total_count) = state
        .error_tracking_service
        .list_error_events_filtered(
            group_id,
            project_id,
            Some(page),
            Some(page_size),
            &crate::services::ErrorEventFilter {
                user_id: query.user_id,
                tag_key: query.tag_key,
                tag_value: query.tag_value,
            },
        )
        .await?;

    let total_pages = if total_count > 0 {
        (total_count as f64 / page_size as f64).ceil() as u64
    } else {
        0
    };

    let attachments = state
        .error_tracking_service
        .attachment_counts(
            project_id,
            &events.iter().map(|event| event.id).collect::<Vec<_>>(),
        )
        .await?;
    Ok(Json(PaginatedErrorEventsResponse {
        data: events
            .into_iter()
            .map(|event| {
                let attachment_count = Some(attachments.get(&event.id).copied().unwrap_or(0));
                ErrorEventResponse {
                    attachment_count,
                    ..ErrorEventResponse::from(event)
                }
            })
            .collect(),
        pagination: PaginationMeta {
            page,
            page_size,
            total_count,
            total_pages,
        },
    }))
}

/// Get a specific error event
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-groups/{group_id}/events/{event_id}",
    responses(
        (status = 200, description = "Error event details", body = ErrorEventResponse),
        (status = 404, description = "Event not found"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("group_id" = i32, Path, description = "Error group ID"),
        ("event_id" = i64, Path, description = "Error event ID")
    ),
    tag = "error-tracking"
)]
pub async fn get_error_event(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path((project_id, group_id, event_id)): Path<(i32, i32, i64)>,
) -> Result<Json<ErrorEventResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let event = state
        .error_tracking_service
        .get_error_event(event_id, group_id, project_id)
        .await?;
    let group_short_id = state
        .error_tracking_service
        .group_short_id(project_id, group_id)
        .await?;

    Ok(Json(ErrorEventResponse {
        group_short_id,
        ..ErrorEventResponse::from(event)
    }))
}

/// Get error statistics for a project
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-stats",
    responses(
        (status = 200, description = "Error statistics", body = ErrorGroupStatsResponse),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID")
    ),
    tag = "error-tracking"
)]
pub async fn get_error_stats(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
) -> Result<Json<ErrorGroupStatsResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let stats = state
        .error_tracking_service
        .get_error_stats(project_id, None)
        .await?;

    Ok(Json(ErrorGroupStatsResponse {
        total_groups: stats.total_groups,
        unresolved_groups: stats.unresolved_groups,
        resolved_groups: stats.resolved_groups,
        ignored_groups: stats.ignored_groups,
    }))
}

/// Get error dashboard statistics
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-dashboard-stats",
    responses(
        (status = 200, description = "Error dashboard statistics", body = ErrorDashboardStatsResponse),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ErrorDashboardStatsQuery
    ),
    tag = "error-tracking"
)]
pub async fn get_error_dashboard_stats(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
    Query(query): Query<ErrorDashboardStatsQuery>,
) -> Result<Json<ErrorDashboardStatsResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let stats = state
        .error_tracking_service
        .get_dashboard_stats(
            project_id,
            query.start_time.into(),
            query.end_time.into(),
            query.environment_id,
            query.compare_to_previous.unwrap_or(true),
        )
        .await?;

    Ok(Json(ErrorDashboardStatsResponse {
        total_errors: stats.total_errors,
        total_errors_previous_period: stats.total_errors_previous_period,
        total_errors_change_percent: stats.total_errors_change_percent,
        error_groups: stats.error_groups,
        error_groups_previous_period: stats.error_groups_previous_period,
        start_time: query.start_time,
        end_time: query.end_time,
        comparison_start_time: stats.comparison_start_time.map(|dt| dt.into()),
        comparison_end_time: stats.comparison_end_time.map(|dt| dt.into()),
    }))
}

/// Get error time series data for charts
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-time-series",
    responses(
        (status = 200, description = "Error time series data", body = Vec<ErrorTimeSeriesDataResponse>),
        (status = 400, description = "Range wider than 366 days, too many points, or a bucket that can't be read or is too wide"),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ErrorTimeSeriesQuery
    ),
    tag = "error-tracking"
)]
pub async fn get_error_time_series(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
    Query(query): Query<ErrorTimeSeriesQuery>,
) -> Result<Json<Vec<ErrorTimeSeriesDataResponse>>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let data = state
        .error_tracking_service
        .get_error_time_series(
            project_id,
            query.start_time.into(),
            query.end_time.into(),
            &query.bucket,
            query.environment_id,
        )
        .await?;

    let response: Vec<ErrorTimeSeriesDataResponse> = data
        .into_iter()
        .map(|item| ErrorTimeSeriesDataResponse {
            timestamp: item.timestamp.to_rfc3339(),
            count: item.count,
        })
        .collect();

    Ok(Json(response))
}

/// Check if project has any error groups
#[utoipa::path(
    get,
    path = "/projects/{project_id}/has-error-groups",
    responses(
        (status = 200, description = "Error groups existence check", body = HasErrorGroupsResponse),
        (status = 500, description = "Internal server error")
    ),
    params(
        ("project_id" = i32, Path, description = "Project ID")
    ),
    tag = "error-tracking"
)]
pub async fn has_error_groups(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
) -> Result<Json<HasErrorGroupsResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let has_error_groups = state
        .error_tracking_service
        .has_error_groups(project_id)
        .await?;

    Ok(Json(HasErrorGroupsResponse { has_error_groups }))
}

#[derive(Debug, Deserialize, ToSchema, IntoParams)]
pub struct GlobalErrorGroupsQuery {
    #[serde(default = "default_page")]
    pub page: u64,
    #[serde(default = "default_page_size")]
    pub page_size: u64,
    pub project_id: Option<i32>,
    pub status: Option<String>,
    pub search: Option<String>,
    pub start_date: Option<DateTime>,
    pub end_date: Option<DateTime>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GlobalErrorGroupResponse {
    pub id: i32,
    pub title: String,
    pub error_type: String,
    pub status: String,
    pub assigned_to: Option<String>,
    pub project_id: i32,
    pub project_name: String,
    pub project_slug: String,
    pub environment_name: Option<String>,
    pub first_seen: String,
    pub last_seen: String,
    pub total_count: i64,
    pub events_in_range: i64,
    pub affected_users: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GlobalErrorGroupsResponse {
    pub data: Vec<GlobalErrorGroupResponse>,
    pub pagination: PaginationMeta,
}

/// List issues across every project visible to the caller.
#[utoipa::path(get, path = "/error-groups", params(GlobalErrorGroupsQuery),
    responses((status = 200, body = GlobalErrorGroupsResponse, description = "Visible errors across projects"),
              (status = 400, description = "Invalid filters"), (status = 403, description = "Access denied")),
    tag = "error-tracking")]
pub async fn list_global_error_groups(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<GlobalErrorGroupsQuery>,
) -> Result<Json<GlobalErrorGroupsResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    if let Some(project_id) = query.project_id {
        project_scope_guard!(auth, project_id);
        project_access_guard!(auth, project_id, state.project_access_checker);
    }
    let project_id = auth.project_id().or(query.project_id);
    let mut hidden = Vec::new();
    if !auth.is_deployment_token() && !auth.is_instance_admin() {
        if let Some(checker) = state.project_access_checker.as_ref() {
            let user_id = auth.user_id_opt().ok_or_else(|| {
                temps_core::error_builder::forbidden()
                    .title("Project access denied")
                    .detail("Could not resolve the caller for the global errors list")
                    .build()
            })?;
            hidden = checker.hidden_project_ids(user_id).await.map_err(|error| {
                tracing::error!(user_id, %error, "Could not check project access for global errors");
                temps_core::error_builder::internal_server_error().title("Project access check failed").detail("Could not verify access to the global errors list").build()
            })?.unwrap_or_default();
        }
    }
    let end: chrono::DateTime<chrono::Utc> = query
        .end_date
        .map(Into::into)
        .unwrap_or_else(chrono::Utc::now);
    let start: chrono::DateTime<chrono::Utc> = query
        .start_date
        .map(Into::into)
        .unwrap_or(end - chrono::Duration::days(1));
    if query.page == 0
        || query.page_size == 0
        || query.page > i64::MAX as u64 / 100
        || start >= end
        || end - start > chrono::Duration::days(90)
        || query
            .status
            .as_deref()
            .is_some_and(|s| !["unresolved", "resolved", "ignored"].contains(&s))
        || query.search.as_ref().is_some_and(|s| s.len() > 500)
    {
        return Err(temps_core::error_builder::bad_request().title("Invalid error filters").detail("Use positive pagination, a supported status, a search up to 500 bytes and a time window up to 90 days").build());
    }
    let page_size = query.page_size.min(100);
    let (groups, total_count) = state
        .error_tracking_service
        .list_global_error_groups(
            project_id,
            &hidden,
            query.page,
            page_size,
            query.status.as_deref(),
            query.search.as_deref(),
            start,
            end,
        )
        .await?;
    Ok(Json(GlobalErrorGroupsResponse {
        data: groups
            .into_iter()
            .map(|g| GlobalErrorGroupResponse {
                id: g.id,
                title: g.title,
                error_type: g.error_type,
                status: g.status,
                assigned_to: g.assigned_to,
                project_id: g.project_id,
                project_name: g.project_name,
                project_slug: g.project_slug,
                environment_name: g.environment_name,
                first_seen: g
                    .first_seen
                    .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                last_seen: g
                    .last_seen
                    .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                total_count: g.total_count,
                events_in_range: g.events_in_range,
                affected_users: g.affected_users,
            })
            .collect(),
        pagination: PaginationMeta {
            page: query.page,
            page_size,
            total_count,
            total_pages: total_count.div_ceil(page_size),
        },
    }))
}

/// The status of an issue opened but not linked: a conflict when the group
/// filled up or already has the URL, an internal error otherwise.
fn issue_not_linked_status(source: &ErrorTrackingError) -> StatusCode {
    match source {
        ErrorTrackingError::IssueLinkLimit { .. }
        | ErrorTrackingError::IssueAlreadyLinked { .. } => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The HTTP status, problem type and title of a repository failure.
fn source_control_status(
    error: &temps_core::SourceControlError,
) -> (StatusCode, &'static str, &'static str) {
    use temps_core::SourceControlError as E;
    match error {
        E::NotConnected { .. } => (
            StatusCode::CONFLICT,
            "https://temps.sh/probs/source-control-not-connected",
            "No Repository Connected",
        ),
        E::Unsupported { .. } => (
            StatusCode::CONFLICT,
            "https://temps.sh/probs/source-control-unsupported",
            "Repository Provider Not Supported",
        ),
        E::NotFound { .. } => (
            StatusCode::NOT_FOUND,
            "https://temps.sh/probs/source-control-not-found",
            "Not Found In The Repository",
        ),
        E::Forbidden { .. } => (
            StatusCode::BAD_GATEWAY,
            "https://temps.sh/probs/source-control-forbidden",
            "Repository Refused The Request",
        ),
        E::MissingPermission { .. } => (
            StatusCode::BAD_GATEWAY,
            "https://temps.sh/probs/source-control-missing-permission",
            "Repository Connection Lacks A Permission",
        ),
        E::Provider { .. } => (
            StatusCode::BAD_GATEWAY,
            "https://temps.sh/probs/source-control-failed",
            "Repository Request Failed",
        ),
        E::Lookup { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "https://temps.sh/probs/source-control-lookup-failed",
            "Repository Lookup Failed",
        ),
        E::Ambiguous { .. } => (
            StatusCode::GATEWAY_TIMEOUT,
            "https://temps.sh/probs/source-control-unconfirmed",
            "Repository Did Not Confirm The Request",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::error_alert_service::ErrorAlertService;
    use crate::services::error_tracking_service::ErrorTrackingService;
    use async_trait::async_trait;
    use axum::http::HeaderMap;
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};
    use std::sync::Mutex;
    use temps_authz::{AuthContext, Role};
    use temps_entities::{error_groups, projects, users};
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    #[test]
    fn an_unconfirmed_repository_write_is_a_gateway_timeout() {
        let (status, kind, title) =
            source_control_status(&temps_core::SourceControlError::Ambiguous {
                project_id: 1,
                provider: "github".into(),
                repository: "acme/shop".into(),
                operation: "create an issue",
                reason: "operation timed out".into(),
            });
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(kind, "https://temps.sh/probs/source-control-unconfirmed");
        assert_eq!(title, "Repository Did Not Confirm The Request");
    }

    /// Audit logger that records every operation it receives so tests can
    /// assert exactly which audit events a handler emitted.
    #[derive(Default)]
    struct RecordingAuditLogger {
        entries: Mutex<Vec<(String, Option<i32>, serde_json::Value)>>,
    }

    #[async_trait]
    impl temps_core::AuditLogger for RecordingAuditLogger {
        async fn create_audit_log(
            &self,
            operation: &dyn temps_core::AuditOperation,
        ) -> temps_core::AuditResult<()> {
            let payload: serde_json::Value = serde_json::from_str(&operation.serialize()?)
                .expect("audit operation serializes to valid JSON");
            self.entries
                .lock()
                .map_err(|_| {
                    temps_core::AuditError::write(
                        operation.operation_type(),
                        "recording audit logger lock poisoned",
                    )
                })?
                .push((operation.operation_type(), operation.user_id(), payload));
            Ok(())
        }
    }

    fn test_user(id: i32) -> users::Model {
        let now = chrono::Utc::now();
        users::Model {
            id,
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

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "203.0.113.9".to_string(),
            user_agent: "audit-test".to_string(),
            headers: HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://temps.test".to_string(),
            scheme: "https".to_string(),
            host: "temps.test".to_string(),
            is_secure: true,
        }
    }

    async fn seed_group(db: &sea_orm::DatabaseConnection) -> (i32, i32) {
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("Audit Project".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set(format!("audit-project-{}", uuid::Uuid::new_v4())),
            preset: Set(temps_entities::preset::Preset::NextJs),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert project");
        let group = error_groups::ActiveModel {
            title: Set("TypeError: x is undefined".to_string()),
            error_type: Set("TypeError".to_string()),
            message_template: Set(None),
            embedding: Set(None),
            first_seen: Set(now),
            last_seen: Set(now),
            total_count: Set(1),
            status: Set("unresolved".to_string()),
            assigned_to: Set(None),
            project_id: Set(project.id),
            environment_id: Set(None),
            deployment_id: Set(None),
            visitor_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert error group");
        (project.id, group.id)
    }

    /// #2489: a read-only key scoped to one project reads that project's
    /// error groups, events and stats, and nothing of another project; it
    /// cannot change a group even with the key's own project.
    #[tokio::test]
    async fn project_key_reads_only_its_own_projects_errors() {
        use tower::ServiceExt;
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping project key error-tracking test: {error}");
                return;
            }
            Err(error) => panic!("project key error-tracking test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let (project_id, group_id) = seed_group(db.as_ref()).await;
        let state = Arc::new(AppState {
            error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
            alert_service: Arc::new(ErrorAlertService::new(db.clone())),
            audit_service: Arc::new(RecordingAuditLogger::default()),
            project_access_checker: None,
        });
        let key = |project_id| {
            AuthContext::new_api_key(
                test_user(5),
                Some(Role::Reader),
                None,
                "tkp_synthetic".to_string(),
                1,
            )
            .with_api_key_scope(Some(temps_authz::ApiKeyScope {
                project_id,
                environment_id: None,
            }))
        };
        let send = |auth: AuthContext, method: &'static str, uri: String| {
            let router = configure_routes().with_state(state.clone());
            async move {
                let mut request = axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(r#"{"status":"resolved"}"#))
                    .expect("request");
                request.extensions_mut().insert(auth);
                request.extensions_mut().insert(metadata());
                let response = router.oneshot(request).await.expect("router answers");
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("body");
                let body: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                (status, body)
            }
        };
        let reads = |project_id: i32| {
            [
                format!("/projects/{project_id}/error-groups"),
                format!("/projects/{project_id}/error-groups/{group_id}"),
                format!("/projects/{project_id}/error-groups/{group_id}/events"),
                format!("/projects/{project_id}/error-stats"),
            ]
        };
        for uri in reads(project_id) {
            let (status, body) = send(key(project_id), "GET", uri.clone()).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        }
        for uri in reads(project_id) {
            let (status, body) = send(key(project_id + 10_000), "GET", uri.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["type"], "https://temps.sh/probs/api-key-scope-denied");
        }
        let (status, body) = send(
            key(project_id),
            "PUT",
            format!("/projects/{project_id}/error-groups/{group_id}"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["type"], "https://temps.sh/probs/api-key-scope-denied");
    }

    /// #2489: the scope only checks the project in the path, so a key reading
    /// its own project's routes with another project's group or event ID must
    /// get nothing of that project: the neighbour's group is not listed, and
    /// its group, events and event are not found through the key's project.
    #[tokio::test]
    async fn project_key_cannot_read_a_neighbours_errors_through_its_own_project() {
        use crate::services::types::CreateErrorEventData;
        use tower::ServiceExt;
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping neighbour error-tracking test: {error}");
                return;
            }
            Err(error) => panic!("neighbour error-tracking test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let (project_id, _) = seed_group(db.as_ref()).await;
        let (other_project, _) = seed_group(db.as_ref()).await;
        let state = Arc::new(AppState {
            error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
            alert_service: Arc::new(ErrorAlertService::new(db.clone())),
            audit_service: Arc::new(RecordingAuditLogger::default()),
            project_access_checker: None,
        });
        let ingest = |project_id: i32| CreateErrorEventData {
            source: Some("sentry".to_string()),
            exception_type: Some("RangeError".to_string()),
            exception_value: Some("index out of range".to_string()),
            project_id,
            ..Default::default()
        };
        let own_group = state
            .error_tracking_service
            .process_error_event(ingest(project_id))
            .await
            .expect("ingest into the key's project");
        let other_group = state
            .error_tracking_service
            .process_error_event(ingest(other_project))
            .await
            .expect("ingest into the neighbour");
        let event_of = |group_id: i32, project_id: i32| {
            let state = state.clone();
            async move {
                let (events, _) = state
                    .error_tracking_service
                    .list_error_events_filtered(
                        group_id,
                        project_id,
                        Some(1),
                        Some(1),
                        &crate::services::ErrorEventFilter::default(),
                    )
                    .await
                    .expect("list events");
                events.first().expect("one event").id
            }
        };
        let own_event = event_of(own_group, project_id).await;
        let other_event = event_of(other_group, other_project).await;
        let send = |uri: String| {
            let router = configure_routes().with_state(state.clone());
            async move {
                let mut request = axum::http::Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .expect("request");
                request.extensions_mut().insert(
                    AuthContext::new_api_key(
                        test_user(5),
                        Some(Role::Reader),
                        None,
                        "tkp_synthetic".to_string(),
                        1,
                    )
                    .with_api_key_scope(Some(temps_authz::ApiKeyScope {
                        project_id,
                        environment_id: None,
                    })),
                );
                request.extensions_mut().insert(metadata());
                let response = router.oneshot(request).await.expect("router answers");
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("body");
                let body: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                (status, body)
            }
        };

        // The key's own data is readable, so the refusals below are about
        // the neighbour, not a broken route.
        let (status, body) = send(format!(
            "/projects/{project_id}/error-groups/{own_group}/events/{own_event}"
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = send(format!("/projects/{project_id}/error-groups")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let listed: Vec<i64> = body["data"]
            .as_array()
            .expect("a list of groups")
            .iter()
            .filter_map(|group| group["id"].as_i64())
            .collect();
        assert!(listed.contains(&i64::from(own_group)), "{body}");
        assert!(!listed.contains(&i64::from(other_group)), "{body}");

        for uri in [
            format!("/projects/{project_id}/error-groups/{other_group}"),
            format!("/projects/{project_id}/error-groups/{other_group}/events/{other_event}"),
            format!("/projects/{project_id}/error-groups/{own_group}/events/{other_event}"),
        ] {
            let (status, body) = send(uri.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        }

        let uri = format!("/projects/{project_id}/error-groups/{other_group}/events");
        let (status, body) = send(uri.clone()).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body["data"].as_array().map(Vec::len), Some(0), "{body}");
        assert_eq!(body["pagination"]["total_count"], 0, "{body}");
    }

    /// #2489: the aggregates and the SDK-ID lookup a project key reaches count
    /// and find only its own project, even when the neighbour has more of
    /// everything and the request names the neighbour's environment or SDK
    /// event ID.
    #[tokio::test]
    async fn project_key_aggregates_and_lookups_see_only_its_own_project() {
        use crate::services::types::CreateErrorEventData;
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        use tower::ServiceExt;
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping neighbour error aggregate test: {error}");
                return;
            }
            Err(error) => panic!("neighbour error aggregate test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let (project_id, _) = seed_group(db.as_ref()).await;
        let (other_project, _) = seed_group(db.as_ref()).await;
        let other_environment = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id,
                     is_preview, created_at, updated_at)
                   VALUES ('production', 'production', $1, $1, '[]'::json, $2, FALSE, NOW(), NOW())
                   RETURNING id"#,
                [
                    format!("neighbour-{}", uuid::Uuid::new_v4()).into(),
                    other_project.into(),
                ],
            ))
            .await
            .expect("insert the neighbour's environment")
            .expect("a returned row")
            .try_get::<i32>("", "id")
            .expect("environment id");
        let state = Arc::new(AppState {
            error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
            alert_service: Arc::new(ErrorAlertService::new(db.clone())),
            audit_service: Arc::new(RecordingAuditLogger::default()),
            project_access_checker: None,
        });
        const OWN_SDK_ID: &str = "11111111111111111111111111111111";
        const OTHER_SDK_ID: &str = "22222222222222222222222222222222";
        let ingest = |project_id: i32,
                      environment_id: Option<i32>,
                      error_type: &str,
                      sdk_id: String| CreateErrorEventData {
            source: Some("sentry".to_string()),
            exception_type: Some(error_type.to_string()),
            exception_value: Some("index out of range".to_string()),
            raw_sentry_event: Some(serde_json::json!({ "event_id": sdk_id })),
            project_id,
            environment_id,
            ..Default::default()
        };
        // One event in one new group for the key's project: with the seeded
        // group, two groups. Three events in three new groups for the
        // neighbour, all in its environment.
        state
            .error_tracking_service
            .process_error_event(ingest(
                project_id,
                None,
                "RangeError",
                OWN_SDK_ID.to_string(),
            ))
            .await
            .expect("ingest into the key's project");
        for (index, error_type) in ["RangeError", "TypeError", "SyntaxError"]
            .into_iter()
            .enumerate()
        {
            let sdk_id = if index == 0 {
                OTHER_SDK_ID.to_string()
            } else {
                format!("{index:032x}")
            };
            state
                .error_tracking_service
                .process_error_event(ingest(
                    other_project,
                    Some(other_environment),
                    error_type,
                    sdk_id,
                ))
                .await
                .expect("ingest into the neighbour");
        }
        let send = |uri: String| {
            let router = configure_routes().with_state(state.clone());
            async move {
                let mut request = axum::http::Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .expect("request");
                request.extensions_mut().insert(
                    AuthContext::new_api_key(
                        test_user(5),
                        Some(Role::Reader),
                        None,
                        "tkp_synthetic".to_string(),
                        1,
                    )
                    .with_api_key_scope(Some(temps_authz::ApiKeyScope {
                        project_id,
                        environment_id: None,
                    })),
                );
                request.extensions_mut().insert(metadata());
                let response = router.oneshot(request).await.expect("router answers");
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("body");
                let body: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                (status, body)
            }
        };

        let (status, body) = send(format!("/projects/{project_id}/error-stats")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total_groups"], 2, "{body}");
        assert_eq!(body["unresolved_groups"], 2, "{body}");

        let now = chrono::Utc::now();
        let window = format!(
            "start_time={}&end_time={}&bucket=1h",
            (now - chrono::Duration::hours(1)).format("%Y-%m-%dT%H:%M:%SZ"),
            (now + chrono::Duration::hours(1)).format("%Y-%m-%dT%H:%M:%SZ"),
        );
        let events_in = |body: &serde_json::Value| -> i64 {
            body.as_array()
                .expect("a list of buckets")
                .iter()
                .filter_map(|bucket| bucket["count"].as_i64())
                .sum()
        };
        let (status, body) =
            send(format!("/projects/{project_id}/error-time-series?{window}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(events_in(&body), 1, "{body}");
        let (status, body) = send(format!(
            "/projects/{project_id}/error-time-series?{window}&environment_id={other_environment}"
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(events_in(&body), 0, "{body}");

        let (status, body) = send(format!(
            "/projects/{project_id}/error-groups?environment_id={other_environment}"
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"].as_array().map(Vec::len), Some(0), "{body}");
        assert_eq!(body["pagination"]["total_count"], 0, "{body}");

        let (status, body) = send(format!(
            "/projects/{project_id}/errors/events/by-sentry-id/{OWN_SDK_ID}"
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(format!(
            "/projects/{project_id}/errors/events/by-sentry-id/{OTHER_SDK_ID}"
        ))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn update_error_group_emits_audit_event_only_on_success() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping error-group audit test: {error}");
                return;
            }
            Err(error) => panic!("error-group audit test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let (project_id, group_id) = seed_group(db.as_ref()).await;

        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = Arc::new(AppState {
            error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
            alert_service: Arc::new(ErrorAlertService::new(db.clone())),
            audit_service: recorder.clone(),
            project_access_checker: None,
        });
        let auth = AuthContext::new_session(test_user(5), Role::Admin);

        let status = update_error_group(
            State(state.clone()),
            RequireAuth(auth.clone()),
            Path((project_id, group_id)),
            Extension(metadata()),
            Json(UpdateErrorGroupRequest {
                ignore: None,
                in_next_release: false,
                in_current_release: false,
                in_release: None,
                status: "resolved".to_string(),
                assigned_to: Some(String::new()),
            }),
        )
        .await
        .expect("update succeeds");
        assert_eq!(status, StatusCode::OK);

        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("load group")
            .expect("group exists");
        assert_eq!(group.status, "resolved");

        {
            let entries = recorder.entries.lock().expect("lock");
            // The legacy assignee field is applied through the assignee
            // route, which audits it on its own.
            assert_eq!(entries.len(), 2, "the assignment, then the update");
            assert_eq!(entries[0].0, "ERROR_GROUP_ASSIGNED");
            let (op, user_id, payload) = &entries[1];
            assert_eq!(op, "ERROR_GROUP_UPDATED");
            assert_eq!(*user_id, Some(5));
            assert_eq!(payload["project_id"], project_id);
            assert_eq!(payload["group_id"], group_id);
            assert_eq!(payload["status"], "resolved");
            assert_eq!(payload["assigned_to"], "");
            assert_eq!(payload["context"]["ip_address"], "203.0.113.9");
        }

        // An email that is no user's is refused before anything is written.
        let unknown = update_error_group(
            State(state.clone()),
            RequireAuth(auth.clone()),
            Path((project_id, group_id)),
            Extension(metadata()),
            Json(UpdateErrorGroupRequest {
                ignore: None,
                in_next_release: false,
                in_current_release: false,
                in_release: None,
                status: "unresolved".to_string(),
                assigned_to: Some("nobody@example.com".to_string()),
            }),
        )
        .await
        .expect_err("an unknown email is refused");
        assert_eq!(
            axum::response::IntoResponse::into_response(unknown).status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(recorder.entries.lock().expect("lock").len(), 2);

        // A group from another project is not found: no write, no audit event.
        let missing = update_error_group(
            State(state),
            RequireAuth(auth),
            Path((project_id + 10_000, group_id)),
            Extension(metadata()),
            Json(UpdateErrorGroupRequest {
                ignore: None,
                in_next_release: false,
                in_current_release: false,
                in_release: None,
                status: "ignored".to_string(),
                assigned_to: None,
            }),
        )
        .await;
        assert!(missing.is_err(), "cross-project update must fail");
        assert_eq!(
            recorder.entries.lock().expect("lock").len(),
            2,
            "a failed update must not emit an audit event"
        );
    }

    #[tokio::test]
    async fn resolving_in_a_named_release_is_audited_and_conflicting_options_are_400() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping resolve-in-release handler test: {error}");
                return;
            }
            Err(error) => panic!("resolve-in-release handler test setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let (project_id, group_id) = seed_group(db.as_ref()).await;
        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = Arc::new(AppState {
            error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
            alert_service: Arc::new(ErrorAlertService::new(db.clone())),
            audit_service: recorder.clone(),
            project_access_checker: None,
        });
        let auth = AuthContext::new_session(test_user(5), Role::Admin);
        let request = |status: &str, next: bool, named: Option<&str>| UpdateErrorGroupRequest {
            ignore: None,
            in_next_release: next,
            in_current_release: false,
            in_release: named.map(str::to_string),
            status: status.to_string(),
            assigned_to: None,
        };

        for (body, what) in [
            (
                request("resolved", true, Some("2.1.0")),
                "two release options",
            ),
            (
                request("ignored", false, Some("2.1.0")),
                "a release with ignored",
            ),
        ] {
            let refused = update_error_group(
                State(state.clone()),
                RequireAuth(auth.clone()),
                Path((project_id, group_id)),
                Extension(metadata()),
                Json(body),
            )
            .await
            .expect_err(what);
            assert_eq!(refused.status_code, StatusCode::BAD_REQUEST, "{what}");
            assert!(
                refused.body.contains_key("detail"),
                "{what}: {:?}",
                refused.body
            );
        }
        assert!(recorder.entries.lock().expect("lock").is_empty());

        update_error_group(
            State(state),
            RequireAuth(auth),
            Path((project_id, group_id)),
            Extension(metadata()),
            Json(request("resolved", false, Some("2.1.0"))),
        )
        .await
        .expect("resolve in 2.1.0");
        let group = error_groups::Entity::find_by_id(group_id)
            .one(db.as_ref())
            .await
            .expect("load group")
            .expect("group exists");
        assert_eq!(group.status, "resolved");
        assert_eq!(group.resolved_in_release.as_deref(), Some("2.1.0"));
        let entries = recorder.entries.lock().expect("lock");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "ERROR_GROUP_UPDATED");
        assert_eq!(entries[0].2["in_release"], "2.1.0");
    }
}
