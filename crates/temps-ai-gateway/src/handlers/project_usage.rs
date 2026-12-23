// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A project's own AI usage and limits, for the people who work on it.
//!
//! `/ai/usage/*?project_id=` and `/ai/limits/projects/{id}` are operator views
//! over every project's spend and need an instance administrator. A project's
//! members still need to see what their app uses and what it may use, without
//! seeing any other project: `GET /projects/{project_id}/ai/usage` answers
//! that for one project, to anybody who may read it.
//!
//! It is for the project's people: their sessions and their API keys. Two
//! kinds of credential are refused, even for their own project, because
//! admitting them would change what they may reach, a change to be made
//! deliberately and on its own: deployment tokens hold no `projects:read`,
//! and project-scoped API keys are confined by `ApiKeyScope::allows_request`,
//! which does not list this path.

use axum::{
    extract::{Path, Query, State},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_authz::{project_permission_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::{Problem, ProblemDetails};
use utoipa::{OpenApi, ToSchema};

use crate::error::AiGatewayError;
use crate::handlers::limits::{read_project_limits, ProjectLimitsResponse};
use crate::handlers::types::AiGatewayAppState;
use crate::handlers::usage::parse_time_range;
use crate::services::usage_service::{UsageFilter, UsageSummary};

#[derive(OpenApi)]
#[openapi(
    paths(get_project_ai_usage),
    components(schemas(ProjectAiUsageResponse, ProjectAiUsageQuery)),
    tags((name = "AI Gateway Usage", description = "Usage analytics and reporting endpoints"))
)]
pub struct ProjectAiUsageApiDoc;

pub fn configure_project_usage_routes() -> Router<Arc<AiGatewayAppState>> {
    Router::new().route("/projects/{project_id}/ai/usage", get(get_project_ai_usage))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ProjectAiUsageQuery {
    /// ISO 8601 start time (defaults to 24h ago)
    pub from: Option<String>,
    /// ISO 8601 end time (defaults to now)
    pub to: Option<String>,
}

/// What one project's apps used through the AI gateway, and the limits that
/// apply to it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectAiUsageResponse {
    pub project_id: i32,
    /// Start of the window `usage` covers.
    pub from: DateTime<Utc>,
    /// End of the window `usage` covers.
    pub to: DateTime<Utc>,
    /// Requests made with the project's deployment tokens in the window.
    pub usage: UsageSummary,
    /// The project's limits as stored and as enforced, and its spend so far
    /// this UTC month.
    pub limits: ProjectLimitsResponse,
}

#[utoipa::path(
    tag = "AI Gateway Usage",
    get,
    path = "/projects/{project_id}/ai/usage",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("from" = Option<String>, Query, description = "ISO 8601 start time (defaults to 24h ago)"),
        ("to" = Option<String>, Query, description = "ISO 8601 end time (defaults to now)"),
    ),
    responses(
        (status = 200, description = "The project's AI usage in the window, its limits and this month's spend", body = ProjectAiUsageResponse),
        (status = 400, description = "Invalid time range", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "The caller may not read this project", body = ProblemDetails),
        (status = 500, description = "Usage or limits could not be read", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
async fn get_project_ai_usage(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AiGatewayAppState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<ProjectAiUsageQuery>,
) -> Result<impl IntoResponse, Problem> {
    project_permission_guard!(
        auth,
        ProjectsRead,
        project_id,
        app_state.project_access_checker
    );
    project_scope_guard!(auth, project_id);

    let (from, to) = parse_time_range(query.from.as_deref(), query.to.as_deref())?;
    if from > to {
        return Err(AiGatewayError::Validation {
            message: format!(
                "Invalid time range for project {project_id}: 'from' ({}) is later than 'to' ({})",
                from.to_rfc3339(),
                to.to_rfc3339()
            ),
        }
        .into());
    }
    let limits = read_project_limits(&app_state, project_id)
        .await
        .map_err(|error| read_failed(project_id, "limits", &error))?;
    let filter = UsageFilter {
        project_id: Some(project_id),
        ..Default::default()
    };
    let usage = app_state
        .usage_service
        .get_summary_filtered(from, to, &filter)
        .await
        .map_err(|error| read_failed(project_id, "usage", &error))?;
    Ok(Json(ProjectAiUsageResponse {
        project_id,
        from,
        to,
        usage,
        limits,
    }))
}

/// A failed read, logged in full and answered without its diagnostics:
/// this route serves project members, not operators, so database and
/// internal detail stays in the server's log.
fn read_failed(project_id: i32, what: &str, error: &AiGatewayError) -> Problem {
    tracing::error!(project_id, what, %error, "Reading a project's AI {what} failed");
    temps_core::error_builder::internal_server_error()
        .detail(format!(
            "Project {project_id}'s AI {what} could not be read; the server's log has the cause"
        ))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, http::StatusCode, Extension};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::collections::BTreeMap;
    use temps_authz::permissions::Role;
    use temps_authz::AuthContext;
    use temps_entities::{ai_gateway_config, deployment_tokens::DeploymentTokenPermission, users};
    use tower::ServiceExt;

    const PROJECT: i32 = 42;
    const MEMBER: i32 = 7;
    const OUTSIDER: i32 = 8;

    /// Only `MEMBER` is on `PROJECT`.
    struct Members;

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for Members {
        async fn user_can_access_project(
            &self,
            user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(user_id == MEMBER && project_id == PROJECT)
        }
    }

    fn session(id: i32, role: Role) -> AuthContext {
        let now = chrono::Utc::now();
        AuthContext::new_session(
            users::Model {
                id,
                name: format!("User {id}"),
                email: format!("user-{id}@example.com"),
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
            },
            role,
        )
    }

    fn row(values: &[(&str, sea_orm::Value)]) -> BTreeMap<String, sea_orm::Value> {
        values
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    /// What the database answers, in order: the project's stored limits (none),
    /// the limits it inherits (none), this month's spend, the window's usage.
    fn answering() -> Arc<sea_orm::DatabaseConnection> {
        let count = |n: i64| sea_orm::Value::BigInt(Some(n));
        Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<ai_gateway_config::Model>::new()])
                .append_query_results([Vec::<ai_gateway_config::Model>::new()])
                .append_query_results([vec![row(&[("spend", count(1_234))])]])
                .append_query_results([vec![row(&[
                    ("total_requests", count(5)),
                    ("total_input_tokens", count(100)),
                    ("total_output_tokens", count(50)),
                    ("total_tokens", count(150)),
                    ("avg_latency_ms", sea_orm::Value::Double(Some(12.5))),
                    ("total_cost_microcents", count(900)),
                    ("error_count", count(1)),
                    ("streaming_count", count(2)),
                    ("byok_count", count(0)),
                    ("unpriced_requests", count(0)),
                    ("priced_requests", count(4)),
                ])]])
                .into_connection(),
        )
    }

    fn app(db: Arc<sea_orm::DatabaseConnection>, auth: Option<AuthContext>) -> Router {
        let mut state =
            crate::handlers::types::test_app_state(db, Arc::new(temps_core::NoopAuditLogger));
        Arc::get_mut(&mut state)
            .expect("the state is not shared yet")
            .project_access_checker = Some(Arc::new(Members));
        let router = configure_project_usage_routes().with_state(state);
        match auth {
            Some(auth) => router.layer(Extension(auth)),
            None => router,
        }
    }

    async fn get(app: Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    fn disconnected() -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(sea_orm::DatabaseConnection::Disconnected)
    }

    #[tokio::test]
    async fn it_needs_a_signed_in_caller() {
        let (status, _) = get(app(disconnected(), None), "/projects/42/ai/usage").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_member_of_the_project_reads_its_usage_limits_and_spend() {
        let (status, body) = get(
            app(answering(), Some(session(MEMBER, Role::User))),
            "/projects/42/ai/usage?from=2026-12-01T00:00:00Z&to=2026-12-08T00:00:00Z",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["project_id"], PROJECT);
        assert_eq!(body["from"], "2026-12-01T00:00:00Z");
        assert_eq!(body["to"], "2026-12-08T00:00:00Z");
        assert_eq!(body["usage"]["total_requests"], 5);
        assert_eq!(body["usage"]["total_cost_microcents"], 900);
        assert_eq!(body["limits"]["project_id"], PROJECT);
        assert_eq!(body["limits"]["month_spend_microcents"], 1_234);
        assert!(body["limits"]["effective"].is_object(), "{body}");
    }

    #[tokio::test]
    async fn someone_who_is_not_on_the_project_is_refused_before_anything_is_read() {
        for role in [Role::User, Role::Reader] {
            let (status, body) = get(
                app(disconnected(), Some(session(OUTSIDER, role.clone()))),
                "/projects/42/ai/usage",
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role:?}: {body}");
            assert_eq!(
                body["type"], "https://temps.sh/probs/project-access-denied",
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn another_projects_deployment_token_is_refused() {
        let token = AuthContext::new_deployment_token(
            PROJECT + 1,
            None,
            None,
            3,
            "app".to_string(),
            vec![DeploymentTokenPermission::FullAccess],
        );
        let (status, body) = get(app(disconnected(), Some(token)), "/projects/42/ai/usage").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn a_deployment_token_is_refused_even_for_its_own_project() {
        let token = AuthContext::new_deployment_token(
            PROJECT,
            None,
            None,
            3,
            "app".to_string(),
            vec![DeploymentTokenPermission::FullAccess],
        );
        let (status, body) = get(app(disconnected(), Some(token)), "/projects/42/ai/usage").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn a_failed_read_is_a_500_without_the_databases_words() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom(
                    "relation ai_gateway_config: connection refused".into(),
                )])
                .into_connection(),
        );
        let (status, body) = get(
            app(db, Some(session(MEMBER, Role::User))),
            "/projects/42/ai/usage",
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("Project 42"), "{body}");
        assert!(!body.to_string().contains("connection refused"), "{body}");
        assert!(!body.to_string().contains("ai_gateway_config"), "{body}");
    }

    #[tokio::test]
    async fn a_range_that_ends_before_it_starts_is_a_bad_request() {
        let (status, body) = get(
            app(disconnected(), Some(session(MEMBER, Role::User))),
            "/projects/42/ai/usage?from=2026-12-02T00:00:00Z&to=2026-12-01T00:00:00Z",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("project 42"), "{body}");
        assert!(detail.contains("later than 'to'"), "{body}");
    }

    fn api_key(scope: Option<temps_authz::ApiKeyScope>) -> AuthContext {
        let AuthContext {
            user: Some(user), ..
        } = session(MEMBER, Role::User)
        else {
            panic!("a session has a user");
        };
        AuthContext::new_api_key(user, Some(Role::User), None, "ci".to_string(), 9)
            .with_api_key_scope(scope)
    }

    #[tokio::test]
    async fn a_members_api_key_reads_the_usage() {
        let (status, body) = get(
            app(answering(), Some(api_key(None))),
            "/projects/42/ai/usage",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["project_id"], PROJECT);
    }

    #[tokio::test]
    async fn a_key_scoped_to_the_project_is_refused_by_its_path_scope() {
        let scoped = api_key(Some(temps_authz::ApiKeyScope {
            project_id: PROJECT,
            environment_id: None,
        }));
        let (status, body) = get(app(disconnected(), Some(scoped)), "/projects/42/ai/usage").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("outside that scope"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_time_that_is_not_iso_8601_is_a_bad_request_naming_it() {
        let (status, body) = get(
            app(disconnected(), Some(session(MEMBER, Role::User))),
            "/projects/42/ai/usage?from=yesterday",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("yesterday"),
            "{body}"
        );
    }
}
