// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! CSV export: `/projects/{project_id}/exports/...` (ADR-126 D10).
//!
//! Each export needs the permission of the view it exports
//! (`analytics:read`) and refuses deployment tokens: a token an app ships
//! with has no reason to pull the project's whole event history.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderValue},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use chrono::Utc;
use temps_authz::{
    deny_deployment_token, project_permission_guard, project_scope_guard, RequireAuth,
};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use super::InsightsAppState;
use crate::exports::service::CsvExport;
use crate::exports::{BreakdownExportQuery, EventExportQuery, FunnelExportQuery};

#[derive(OpenApi)]
#[openapi(paths(export_events_csv, export_breakdown_csv, export_funnel_csv))]
pub struct ExportsApiDoc;

pub fn routes() -> Router<Arc<InsightsAppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/exports/events.csv",
            get(export_events_csv),
        )
        .route(
            "/projects/{project_id}/exports/breakdown.csv",
            get(export_breakdown_csv),
        )
        .route(
            "/projects/{project_id}/exports/funnels/{funnel_id}",
            get(export_funnel_csv),
        )
}

/// Whether `max_rows` left matching events out of an event export.
pub const TRUNCATED_HEADER: &str = "x-temps-export-truncated";

fn csv_response(export: CsvExport) -> Response {
    let mut response = Body::from_stream(export.body).into_response();
    let headers = response.headers_mut();
    if let Some(truncated) = export.truncated {
        headers.insert(
            TRUNCATED_HEADER,
            HeaderValue::from_static(if truncated { "true" } else { "false" }),
        );
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // The file name is built from numbers and a property column name only.
    if let Ok(value) =
        HeaderValue::from_str(&format!("attachment; filename=\"{}\"", export.file_name))
    {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

/// Download the project's events as CSV, streamed.
///
/// One row per event, oldest first, in pages of 5,000, over at most 366
/// days (default the last 30) and at most `max_rows` events (default and
/// most 1,000,000). When `max_rows` leaves matching events out, the
/// `X-Temps-Export-Truncated` header is `true` and the last row's first
/// cell starts with `#truncated` and names the `start` and `after_id` to
/// resume with; otherwise the header is `false`. Columns: id,
/// timestamp, environment_id, session_id, visitor_id, event_type,
/// event_name, pathname, page_title, referrer_hostname, channel,
/// utm_source, utm_medium, utm_campaign, browser, operating_system,
/// device_type, country, language, properties (JSON). Query strings, full
/// URLs and user agents are left out. Text a spreadsheet would run as a
/// formula is prefixed with `'`. Two exports run at once per server; a
/// third gets 429. A client that takes no data for 60 seconds, or an
/// export running over 30 minutes, is cut off and frees its slot. A
/// failure after the first page ends the body early instead of finishing
/// it. Example:
/// `GET /projects/12/exports/events.csv?start=2026-11-01T00:00:00Z&event_name=signup`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/exports/events.csv",
    operation_id = "export_events_csv",
    params(("project_id" = i32, Path, description = "Project ID"), EventExportQuery),
    responses(
        (status = 200, description = "The events, as CSV", content_type = "text/csv", body = String,
            headers(("X-Temps-Export-Truncated" = String, description = "`true` when max_rows left matching events out (the last row is then a `#truncated` marker), else `false`"))),
        (status = 400, description = "Invalid window, max_rows or event_name, or after_id without start"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 404, description = "Project not found"),
        (status = 429, description = "Two event exports are already running on this server; a stalled one frees its slot within a minute. `Retry-After` says how many seconds to wait"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn export_events_csv(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<EventExportQuery>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let export = state.exports.events(project_id, &query, Utc::now()).await?;
    Ok(csv_response(export))
}

/// Download a property breakdown as CSV.
///
/// The top values (1 to 100, default 100) of one property over at most 366
/// days (default the last 30), with their count and percentage: the same
/// numbers as `get_property_breakdown`. Example:
/// `GET /projects/12/exports/breakdown.csv?group_by=country&aggregation_level=visitors`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/exports/breakdown.csv",
    operation_id = "export_breakdown_csv",
    params(("project_id" = i32, Path, description = "Project ID"), BreakdownExportQuery),
    responses(
        (status = 200, description = "The breakdown, as CSV", content_type = "text/csv", body = String),
        (status = 400, description = "Invalid window or limit"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn export_breakdown_csv(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<BreakdownExportQuery>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let export = state
        .exports
        .breakdown(project_id, &query, Utc::now())
        .await?;
    Ok(csv_response(export))
}

/// Download a funnel's steps as CSV.
///
/// One row per step over at most 366 days (default the last 30):
/// completions, conversion from the previous step, drop-off and average
/// time to complete. Example: `GET /projects/12/exports/funnels/3`.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/projects/{project_id}/exports/funnels/{funnel_id}",
    operation_id = "export_funnel_csv",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("funnel_id" = i32, Path, description = "Funnel ID"),
        FunnelExportQuery
    ),
    responses(
        (status = 200, description = "The funnel's steps, as CSV", content_type = "text/csv", body = String),
        (status = 400, description = "Invalid window"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions (requires analytics:read; deployment tokens are refused)"),
        (status = 404, description = "No funnel with this id in the project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn export_funnel_csv(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<InsightsAppState>>,
    Path((project_id, funnel_id)): Path<(i32, i32)>,
    Query(query): Query<FunnelExportQuery>,
) -> Result<impl IntoResponse, Problem> {
    deny_deployment_token!(auth);
    project_scope_guard!(auth, project_id);
    project_permission_guard!(
        auth,
        AnalyticsRead,
        project_id,
        &state.project_access_checker
    );
    let export = state
        .exports
        .funnel(project_id, funnel_id, &query, Utc::now())
        .await?;
    Ok(csv_response(export))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn exports_require_authentication() {
        let (status, _) = send(
            state(empty_db()),
            "GET",
            "/projects/1/exports/events.csv",
            None,
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_deployment_token_cannot_export() {
        for uri in [
            "/projects/1/exports/events.csv",
            "/projects/1/exports/breakdown.csv?group_by=country",
            "/projects/1/exports/funnels/3",
        ] {
            let (status, body) = send(
                state(empty_db()),
                "GET",
                uri,
                Some(deployment_token(1)),
                None,
                false,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        }
    }

    #[tokio::test]
    async fn a_period_over_a_year_is_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/exports/events.csv?start=2025-01-01T00:00:00Z&end=2026-06-01T00:00:00Z",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("366 days"));
    }

    #[tokio::test]
    async fn too_many_rows_are_refused_before_any_query() {
        let (status, body) = send(
            state(empty_db()),
            "GET",
            "/projects/1/exports/events.csv?max_rows=1000001",
            Some(reader()),
            None,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["detail"].as_str().unwrap().contains("max_rows"));
    }

    #[test]
    fn an_event_export_says_whether_max_rows_cut_it() {
        let export = |truncated| super::CsvExport {
            file_name: "events-1.csv".into(),
            body: Box::pin(futures_util::stream::empty()),
            truncated,
        };
        let header = |truncated| {
            super::csv_response(export(truncated))
                .headers()
                .get(super::TRUNCATED_HEADER)
                .map(|v| v.to_str().unwrap().to_owned())
        };
        assert_eq!(header(Some(true)).as_deref(), Some("true"));
        assert_eq!(header(Some(false)).as_deref(), Some("false"));
        // Breakdowns and funnels are never cut and carry no header.
        assert_eq!(header(None), None);
    }
}
