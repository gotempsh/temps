// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/insights/incident-impact` (ADR-126 D6).

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use chrono::Utc;
use temps_authz::{project_permission_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use super::InsightsAppState;
use crate::incidents::{
    BaselineVerdict, BaselineWeek, IncidentImpactQuery, IncidentImpactResponse, IncidentMetric,
    IncidentMetricKind, IncidentSource, IncidentUnavailable, IncidentWindow,
};

#[derive(OpenApi)]
#[openapi(
    paths(get_incident_impact),
    components(schemas(
        IncidentImpactResponse,
        IncidentWindow,
        IncidentSource,
        IncidentMetric,
        IncidentMetricKind,
        BaselineWeek,
        BaselineVerdict,
        IncidentUnavailable,
    ))
)]
pub struct IncidentsApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new().route(
        "/projects/{project_id}/insights/incident-impact",
        get(get_incident_impact),
    )
}

/// What did an incident cost in visitors, conversions and revenue?
///
/// Measures an alarm (`source=alarm&id=<alarm id>`, from when it fired until
/// it resolved), an uptime incident (`source=uptime_incident&id=<incident
/// id>`) or any window (`source=window&start=..&end=..`), at most 7 days and
/// cut at now while it is open, against the same weekday and hour of each
/// of the 4 weeks before. Per metric: the value during the incident, each
/// earlier week, their mean and range, the estimated shortfall (visitors,
/// conversions or revenue the incident likely cost) and a verdict:
/// `below_normal`, `within_normal`, `above_normal` or `not_enough_data` with
/// the reason. Revenue is reported per currency, in minor units. Example:
/// `GET /projects/12/insights/incident-impact?source=alarm&id=88`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/insights/incident-impact",
    operation_id = "get_incident_impact",
    params(("project_id" = i32, Path, description = "Project ID"), IncidentImpactQuery),
    responses(
        (status = 200, description = "The incident against the same hours of earlier weeks", body = IncidentImpactResponse),
        (status = 400, description = "Missing id, start or end; a window under 5 minutes or over 7 days"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read)"),
        (status = 404, description = "Project, alarm or uptime incident not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_incident_impact(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<IncidentImpactQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    Ok(Json(
        state
            .incidents
            .impact(project_id, &query, Utc::now())
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn incident_impact_requires_authentication() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/incident-impact?source=alarm&id=1",
            None,
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_credential_for_another_project_is_refused() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/2/insights/incident-impact?source=alarm&id=1",
            Some(deployment_token(1)),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["title"], "Cross-Project Access Denied");
    }

    #[tokio::test]
    async fn a_window_over_seven_days_is_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/incident-impact?source=window&start=2026-11-01T00:00:00Z&end=2026-11-20T00:00:00Z",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("7 days"));
    }

    #[tokio::test]
    async fn an_alarm_needs_its_id() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/insights/incident-impact?source=alarm",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("id is required"));
    }
}
