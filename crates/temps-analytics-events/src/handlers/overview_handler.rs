// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/analytics/overview-summary`: the analytics
//! overview's headline numbers with the previous period, in one request.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Json,
    routing::get,
    Router,
};
use serde::Deserialize;
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_core::DateTime;
use tracing::error;
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::services::{OverviewSummaryError, OverviewSummaryService};
use crate::types::{OverviewSummaryCounts, OverviewSummaryResponse, OverviewSummaryWindow};

pub struct OverviewSummaryAppState {
    pub service: Arc<OverviewSummaryService>,
    /// Optional checker for team-based project access (human sessions only).
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

/// Query parameters of the overview summary.
#[derive(Debug, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OverviewSummaryQuery {
    /// Start of the window (inclusive), ISO 8601.
    #[param(value_type = String)]
    #[schema(value_type = String)]
    pub start_date: DateTime,
    /// End of the window (exclusive), ISO 8601. At most 366 days after
    /// `start_date`.
    #[param(value_type = String)]
    #[schema(value_type = String)]
    pub end_date: DateTime,
    /// Only this environment of the project.
    pub environment_id: Option<i32>,
}

impl From<OverviewSummaryError> for Problem {
    fn from(error: OverviewSummaryError) -> Self {
        match error {
            OverviewSummaryError::InvalidRange { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Time Window")
                    .with_detail(error.to_string())
            }
            OverviewSummaryError::RangeTooLong { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Time Window Too Long")
                    .with_detail(error.to_string())
            }
            OverviewSummaryError::Query { .. } => {
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Overview Summary Failed")
                    .with_detail(error.to_string())
            }
        }
    }
}

/// Visitors, sessions, page views and bounce rate in a window and in the
/// window of the same length before it
#[utoipa::path(
    get,
    path = "/projects/{project_id}/analytics/overview-summary",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        OverviewSummaryQuery
    ),
    responses(
        (status = 200, description = "The window's numbers and the previous window's", body = OverviewSummaryResponse),
        (status = 400, description = "The window ends before it starts or is longer than 366 days"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "No analytics:read permission, or no access to the project"),
        (status = 500, description = "A count failed")
    ),
    tag = "Events",
    security(
        ("bearer_auth" = [])
    )
)]
pub async fn get_analytics_overview_summary(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<OverviewSummaryAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<OverviewSummaryQuery>,
) -> Result<Json<OverviewSummaryResponse>, Problem> {
    permission_guard!(auth, AnalyticsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let summary = state
        .service
        .summary(
            project_id,
            query.environment_id,
            query.start_date.into(),
            query.end_date.into(),
        )
        .await
        .inspect_err(|e| {
            if matches!(e, OverviewSummaryError::Query { .. }) {
                error!(project_id, error = %e, "analytics overview summary failed");
            }
        })?;
    Ok(Json(summary))
}

pub fn configure_overview_routes() -> Router<Arc<OverviewSummaryAppState>> {
    Router::new().route(
        "/projects/{project_id}/analytics/overview-summary",
        get(get_analytics_overview_summary),
    )
}

#[derive(OpenApi)]
#[openapi(
    paths(get_analytics_overview_summary),
    components(schemas(
        OverviewSummaryQuery,
        OverviewSummaryResponse,
        OverviewSummaryCounts,
        OverviewSummaryWindow,
    ))
)]
pub struct OverviewSummaryApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::overview_summary::test_support::FakeEvents;
    use crate::services::EventsError;
    use axum::body::Body;
    use axum::http::Request;
    use temps_authz::{ApiKeyScope, AuthContext, Permission, Role};
    use tower::ServiceExt;

    const QUERY: &str = "start_date=2026-01-02T00:00:00Z&end_date=2026-01-03T00:00:00Z";

    fn user() -> temps_entities::users::Model {
        temps_entities::users::Model {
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    struct DeniesEveryProject;

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for DeniesEveryProject {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(false)
        }
    }

    fn app(
        events: FakeEvents,
        auth: Option<AuthContext>,
        checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    ) -> Router {
        let state = Arc::new(OverviewSummaryAppState {
            service: Arc::new(OverviewSummaryService::new(Arc::new(events))),
            project_access_checker: checker,
        });
        let router = configure_overview_routes().with_state(state);
        match auth {
            Some(auth) => router.layer(axum::middleware::from_fn(
                move |mut request: Request<Body>, next: axum::middleware::Next| {
                    let auth = auth.clone();
                    async move {
                        request.extensions_mut().insert(auth);
                        next.run(request).await
                    }
                },
            )),
            None => router,
        }
    }

    async fn get(app: Router, query: &str) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/projects/7/analytics/overview-summary?{query}"))
                    .body(Body::empty())
                    .expect("a valid request"),
            )
            .await
            .expect("the router answers");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a readable body");
        let body = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("a JSON body")
        };
        (status, body)
    }

    fn admin() -> Option<AuthContext> {
        Some(AuthContext::new_session(user(), Role::Admin))
    }

    #[tokio::test]
    async fn without_credentials_it_is_unauthorized() {
        let (status, _) = get(app(FakeEvents::new(|_| Ok(1)), None, None), QUERY).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn without_analytics_read_it_is_forbidden() {
        let key = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::ProjectsRead]),
            "no analytics".to_string(),
            1,
        );
        let events = FakeEvents::new(|_| Ok(1));
        let (status, body) = get(app(events, Some(key), None), QUERY).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body["detail"].is_string());
    }

    #[tokio::test]
    async fn a_key_scoped_to_another_project_is_forbidden() {
        let key = AuthContext::new_api_key(
            user(),
            None,
            Some(vec![Permission::AnalyticsRead]),
            "other project".to_string(),
            1,
        )
        .with_api_key_scope(Some(ApiKeyScope {
            project_id: 99,
            environment_id: None,
        }));
        let (status, body) = get(app(FakeEvents::new(|_| Ok(1)), Some(key), None), QUERY).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["type"], "https://temps.sh/probs/api-key-scope-denied");
    }

    #[tokio::test]
    async fn a_member_without_access_to_the_project_is_forbidden() {
        let member = AuthContext::new_session(user(), Role::Reader);
        let (status, body) = get(
            app(
                FakeEvents::new(|_| Ok(1)),
                Some(member),
                Some(Arc::new(DeniesEveryProject)),
            ),
            QUERY,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["type"], "https://temps.sh/probs/project-access-denied");
    }

    #[tokio::test]
    async fn it_returns_both_windows() {
        let events = FakeEvents::new(|asked| {
            let current = asked.start.to_rfc3339().starts_with("2026-01-02");
            Ok(match (asked.metric.as_str(), current) {
                ("bounced_sessions", true) => 1,
                ("bounced_sessions", false) => 0,
                (_, true) => 4,
                (_, false) => 0,
            })
        });
        let (status, body) = get(
            app(events, admin(), None),
            &format!("{QUERY}&environment_id=3"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["window"]["start"], "2026-01-02T00:00:00Z");
        assert_eq!(body["window"]["end"], "2026-01-03T00:00:00Z");
        assert_eq!(body["previous_window"]["start"], "2026-01-01T00:00:00Z");
        assert_eq!(body["previous_window"]["end"], "2026-01-02T00:00:00Z");
        assert_eq!(body["current"]["visitors"], 4);
        assert_eq!(body["current"]["sessions"], 4);
        assert_eq!(body["current"]["page_views"], 4);
        assert_eq!(body["current"]["bounce_rate"], 25.0);
        assert_eq!(body["previous"]["visitors"], 0);
        assert!(body["previous"]["bounce_rate"].is_null());
        assert_eq!(body["returning_visitors"], 4);
    }

    #[tokio::test]
    async fn a_reversed_window_is_a_bad_request() {
        let (status, body) = get(
            app(FakeEvents::new(|_| Ok(1)), admin(), None),
            "start_date=2026-01-03T00:00:00Z&end_date=2026-01-02T00:00:00Z",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["title"], "Invalid Time Window");
        assert!(body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("project 7")));
    }

    #[tokio::test]
    async fn a_window_past_366_days_is_a_bad_request() {
        let (status, body) = get(
            app(FakeEvents::new(|_| Ok(1)), admin(), None),
            "start_date=2025-01-01T00:00:00Z&end_date=2026-01-03T00:00:00Z",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["title"], "Time Window Too Long");
        assert!(body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("366 days")));
    }

    #[tokio::test]
    async fn a_failed_count_is_a_problem_naming_the_metric() {
        let events = FakeEvents::new(|asked| {
            if asked.metric == "sessions" {
                Err(EventsError::Validation("backend unavailable".to_string()))
            } else {
                Ok(1)
            }
        });
        let (status, body) = get(app(events, admin(), None), QUERY).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["title"], "Overview Summary Failed");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("sessions"), "{detail}");
        assert!(detail.contains("project 7"), "{detail}");
    }
}
