// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::{handlers::external_service_problem, types::AppState};
use crate::services::ExternalServiceError;
use axum::{
    extract::{Extension, Path, State},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_auth::{
    deny_deployment_token, permission_guard, project_permission_guard, project_scope_guard,
    RequireAuth,
};
use temps_core::{
    error_builder::{conflict, forbidden},
    problemdetails::Problem,
    AuditContext, AuditOperation, RequestMetadata,
};
use utoipa::{OpenApi, ToSchema};

/// Whether future deployments use the project's PostgreSQL login.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct ProjectPostgresLoginSettings {
    pub enabled: bool,
}

#[derive(Serialize)]
struct ProjectPostgresLoginChanged {
    context: AuditContext,
    project_id: i32,
    previously_enabled: bool,
    enabled: bool,
}

impl AuditOperation for ProjectPostgresLoginChanged {
    fn operation_type(&self) -> String {
        "PROJECT_POSTGRES_LOGIN_CHANGED".to_string()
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

#[utoipa::path(
    get,
    path = "/projects/{project_id}/postgres-login",
    tag = "External Services",
    params(("project_id" = i32, Path, description = "Project ID")),
    responses(
        (status = 200, description = "Project PostgreSQL login setting", body = ProjectPostgresLoginSettings),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Insufficient permission"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn get_project_postgres_login(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
) -> Result<Json<ProjectPostgresLoginSettings>, Problem> {
    project_permission_guard!(
        auth,
        ExternalServicesRead,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let enabled = state
        .external_service_manager
        .project_postgres_login_enabled(project_id)
        .await
        .map_err(|error| external_service_problem(&error, error.to_string()))?;
    Ok(Json(ProjectPostgresLoginSettings { enabled }))
}

#[utoipa::path(
    put,
    path = "/projects/{project_id}/postgres-login",
    tag = "External Services",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = ProjectPostgresLoginSettings,
    responses(
        (status = 200, description = "Setting saved for future deployments", body = ProjectPostgresLoginSettings),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Instance administrator required"),
        (status = 404, description = "Project not found"),
        (status = 409, description = "A linked database is shared by multiple projects"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn set_project_postgres_login(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<ProjectPostgresLoginSettings>,
) -> Result<Json<ProjectPostgresLoginSettings>, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, ExternalServicesWrite);
    project_permission_guard!(
        auth,
        ExternalServicesWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    if !auth.is_instance_admin() {
        return Err(forbidden()
            .detail("Only an instance administrator can change the project PostgreSQL login")
            .build());
    }
    let previously_enabled = state
        .external_service_manager
        .set_project_postgres_login_enabled(project_id, request.enabled)
        .await
        .map_err(project_login_change_problem)?;
    let audit = ProjectPostgresLoginChanged {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address),
            user_agent: metadata.user_agent,
        },
        project_id,
        previously_enabled,
        enabled: request.enabled,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(project_id, %error, "Could not audit the project PostgreSQL login change");
    }
    Ok(Json(request))
}

fn project_login_change_problem(error: ExternalServiceError) -> Problem {
    if matches!(
        error,
        ExternalServiceError::InvalidDatabaseProvisioning { .. }
    ) {
        return conflict().detail(error.to_string()).build();
    }
    external_service_problem(&error, error.to_string())
}

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/projects/{project_id}/postgres-login",
        get(get_project_postgres_login).put(set_project_postgres_login),
    )
}

#[derive(OpenApi)]
#[openapi(
    paths(get_project_postgres_login, set_project_postgres_login),
    components(schemas(ProjectPostgresLoginSettings))
)]
pub struct ProjectPostgresLoginApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::link_database_handlers::tests::{
        auth, metadata, state, RecordingAuditLogger,
    };
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        response::IntoResponse,
    };
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use temps_auth::Role;
    use temps_entities::project_postgres_login_settings;
    use tower::ServiceExt;

    #[test]
    fn shared_database_blocks_opt_in_with_a_conflict() {
        let problem =
            project_login_change_problem(ExternalServiceError::InvalidDatabaseProvisioning {
                service_id: 3,
                project_id: 10,
                reason: "Database 'application' is also linked to another project".into(),
            });
        assert_eq!(problem.into_response().status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn project_login_requires_authentication() {
        let state = state(
            MockDatabase::new(DatabaseBackend::Postgres),
            RecordingAuditLogger::default(),
        );
        let response = configure_routes()
            .with_state(state)
            .oneshot(
                Request::builder()
                    .uri("/projects/10/postgres-login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_project_reader_cannot_adopt_database_ownership() {
        let state = state(
            MockDatabase::new(DatabaseBackend::Postgres),
            RecordingAuditLogger::default(),
        );
        let response = set_project_postgres_login(
            State(state),
            RequireAuth(auth(Role::Reader)),
            Path(10),
            Extension(metadata()),
            Json(ProjectPostgresLoginSettings { enabled: true }),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_project_without_a_setting_keeps_using_the_service_login() {
        let database = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![crate::services::environment_preview_project(10)]])
            .append_query_results([Vec::<project_postgres_login_settings::Model>::new()]);
        let state = state(database, RecordingAuditLogger::default());
        let Json(settings) =
            get_project_postgres_login(State(state), RequireAuth(auth(Role::Admin)), Path(10))
                .await
                .unwrap();
        assert!(!settings.enabled);
    }

    #[tokio::test]
    async fn an_instance_administrator_can_switch_to_or_from_the_project_login() {
        for enabled in [true, false] {
            let current = project_postgres_login_settings::Model {
                project_id: 10,
                enabled: !enabled,
                legacy_databases: serde_json::json!({}),
            };
            let database = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![crate::services::environment_preview_project(10)]])
                .append_query_results([vec![current]]);
            let database = if enabled {
                database
                    .append_query_results([Vec::<temps_entities::project_services::Model>::new()])
            } else {
                database
            };
            let database = database.append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }]);
            let audit = RecordingAuditLogger::default();
            let Json(response) = set_project_postgres_login(
                State(state(database, audit.clone())),
                RequireAuth(auth(Role::Admin)),
                Path(10),
                Extension(metadata()),
                Json(ProjectPostgresLoginSettings { enabled }),
            )
            .await
            .unwrap();
            assert_eq!(response.enabled, enabled);
            let operations = audit.operations.lock().unwrap();
            assert_eq!(operations.len(), 1);
            assert_eq!(operations[0].0, "PROJECT_POSTGRES_LOGIN_CHANGED");
            let event: serde_json::Value = serde_json::from_str(&operations[0].1).unwrap();
            assert_eq!(event["previously_enabled"], !enabled);
            assert_eq!(event["enabled"], enabled);
        }
    }
}
