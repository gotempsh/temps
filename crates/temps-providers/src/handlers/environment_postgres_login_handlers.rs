// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether one environment deploys with a PostgreSQL login of its own.

use super::handlers::external_service_problem;
use super::project_postgres_login_handlers::{
    project_login_change_problem, ProjectPostgresLoginPreview,
};
use super::types::AppState;
use crate::services::{self, PostgresLoginScope};
use axum::{
    extract::{Extension, Path, State},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_auth::{
    deny_deployment_token, permission_guard, project_permission_guard, project_scope_guard,
    AuthContext, RequireAuth,
};
use temps_core::detached_write::run_to_completion;
use temps_core::{
    error_builder::forbidden, problemdetails::Problem, AuditContext, AuditOperation,
    RequestMetadata,
};
use utoipa::{OpenApi, ToSchema};

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct UpdateEnvironmentPostgresLoginRequest {
    /// Give the environment a login that opens its own databases only. Off
    /// follows the project's setting.
    pub enabled: bool,
}

/// Which PostgreSQL login the environment's next deployment uses.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EnvironmentPostgresLoginResponse {
    pub enabled: bool,
    pub login: PostgresLoginKind,
    /// Services where the previous login still has access, until a new
    /// deployment has replaced the containers using it.
    pub handing_over_service_ids: Vec<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PostgresLoginKind {
    /// The service administrator's login, which opens every database.
    Administrator,
    /// The project's login, which opens the databases of its environments.
    Project,
    /// A login that opens this environment's databases only.
    Environment,
}

impl From<services::EnvironmentPostgresLogin> for EnvironmentPostgresLoginResponse {
    fn from(login: services::EnvironmentPostgresLogin) -> Self {
        Self {
            enabled: login.enabled,
            login: match login.scope {
                PostgresLoginScope::Administrator => PostgresLoginKind::Administrator,
                PostgresLoginScope::Project => PostgresLoginKind::Project,
                PostgresLoginScope::Environment => PostgresLoginKind::Environment,
            },
            handing_over_service_ids: login.handing_over,
        }
    }
}

#[derive(Serialize)]
struct EnvironmentPostgresLoginChanged {
    context: AuditContext,
    project_id: i32,
    environment_id: i32,
    previously_enabled: bool,
    enabled: bool,
}

impl AuditOperation for EnvironmentPostgresLoginChanged {
    fn operation_type(&self) -> String {
        "ENVIRONMENT_POSTGRES_LOGIN_CHANGED".to_string()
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

fn require_instance_admin(auth: &AuthContext) -> Result<(), Problem> {
    if auth.is_instance_admin() {
        return Ok(());
    }
    Err(forbidden()
        .detail("Only an instance administrator can change an environment's PostgreSQL login")
        .build())
}

/// Show which PostgreSQL login an environment uses
#[utoipa::path(
    get,
    path = "/projects/{project_id}/environments/{environment_id}/postgres-login",
    tag = "External Services",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "The login of the next deployment", body = EnvironmentPostgresLoginResponse),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Insufficient permission"),
        (status = 404, description = "Environment not found in this project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn get_environment_postgres_login(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<Json<EnvironmentPostgresLoginResponse>, Problem> {
    project_permission_guard!(
        auth,
        ExternalServicesRead,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    let login = state
        .external_service_manager
        .environment_postgres_login(project_id, environment_id)
        .await
        .map_err(|error| external_service_problem(&error, error.to_string()))?;
    Ok(Json(login.into()))
}

/// Give an environment its own PostgreSQL login, or follow the project again
#[utoipa::path(
    put,
    path = "/projects/{project_id}/environments/{environment_id}/postgres-login",
    tag = "External Services",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    request_body = UpdateEnvironmentPostgresLoginRequest,
    responses(
        (status = 200, description = "Setting saved for the next deployment", body = EnvironmentPostgresLoginResponse),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Instance administrator required"),
        (status = 404, description = "Environment not found in this project"),
        (status = 409, description = "A linked database is shared with another environment or project, or its service is older than PostgreSQL 16"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn set_environment_postgres_login(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path((project_id, environment_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateEnvironmentPostgresLoginRequest>,
) -> Result<Json<EnvironmentPostgresLoginResponse>, Problem> {
    deny_deployment_token!(auth);
    permission_guard!(auth, ExternalServicesWrite);
    project_permission_guard!(
        auth,
        ExternalServicesWrite,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    require_instance_admin(&auth)?;
    let context = AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address),
        user_agent: metadata.user_agent,
    };
    // On its own task: a client that disconnects cannot stop it between the
    // change and its audit entry.
    let login = run_to_completion(
        format!("change the PostgreSQL login of environment {environment_id}"),
        set_and_audit(state, project_id, environment_id, request.enabled, context),
    )
    .await?;
    Ok(Json(login.into()))
}

async fn set_and_audit(
    state: Arc<AppState>,
    project_id: i32,
    environment_id: i32,
    enabled: bool,
    context: AuditContext,
) -> Result<services::EnvironmentPostgresLogin, Problem> {
    let manager = &state.external_service_manager;
    let previously_enabled = manager
        .set_environment_postgres_login_enabled(project_id, environment_id, enabled)
        .await
        .map_err(project_login_change_problem)?;
    let audit = EnvironmentPostgresLoginChanged {
        context,
        project_id,
        environment_id,
        previously_enabled,
        enabled,
    };
    if let Err(error) = state.audit_service.create_audit_log(&audit).await {
        tracing::error!(project_id, environment_id, %error, "Could not audit the environment PostgreSQL login change");
    }
    manager
        .environment_postgres_login(project_id, environment_id)
        .await
        .map_err(|error| external_service_problem(&error, error.to_string()))
}

/// Report what an environment login would change, without changing it
#[utoipa::path(
    get,
    path = "/projects/{project_id}/environments/{environment_id}/postgres-login/preview",
    tag = "External Services",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = i32, Path, description = "Environment ID")
    ),
    responses(
        (status = 200, description = "What the next deployment would do to each linked database", body = ProjectPostgresLoginPreview),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Instance administrator required"),
        (status = 404, description = "Environment not found in this project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
async fn preview_environment_postgres_login(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path((project_id, environment_id)): Path<(i32, i32)>,
) -> Result<Json<ProjectPostgresLoginPreview>, Problem> {
    deny_deployment_token!(auth);
    project_permission_guard!(
        auth,
        ExternalServicesRead,
        project_id,
        state.project_access_checker
    );
    project_scope_guard!(auth, project_id);
    require_instance_admin(&auth)?;
    let preview = state
        .external_service_manager
        .preview_environment_postgres_login(project_id, environment_id)
        .await
        .map_err(|error| external_service_problem(&error, error.to_string()))?;
    Ok(Json(preview.into()))
}

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{project_id}/environments/{environment_id}/postgres-login",
            get(get_environment_postgres_login).put(set_environment_postgres_login),
        )
        .route(
            "/projects/{project_id}/environments/{environment_id}/postgres-login/preview",
            get(preview_environment_postgres_login),
        )
}

#[derive(OpenApi)]
#[openapi(
    paths(
        get_environment_postgres_login,
        set_environment_postgres_login,
        preview_environment_postgres_login
    ),
    components(schemas(
        UpdateEnvironmentPostgresLoginRequest,
        EnvironmentPostgresLoginResponse,
        PostgresLoginKind
    ))
)]
pub struct EnvironmentPostgresLoginApiDoc;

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
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_auth::Role;
    use tower::ServiceExt;

    /// The status of an error, after checking that a client can read it: every
    /// one is Problem Details with a title and a detail.
    async fn problem_status(response: axum::response::Response) -> StatusCode {
        let status = response.status();
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "application/problem+json",
            "{status}"
        );
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        for field in ["title", "detail"] {
            assert!(
                body[field].as_str().is_some_and(|text| !text.is_empty()),
                "{field}: {body}"
            );
        }
        status
    }

    #[tokio::test]
    async fn every_route_requires_authentication() {
        let state = state(
            MockDatabase::new(DatabaseBackend::Postgres),
            RecordingAuditLogger::default(),
        );
        for (method, path, body) in [
            ("GET", "/projects/10/environments/20/postgres-login", ""),
            (
                "PUT",
                "/projects/10/environments/20/postgres-login",
                r#"{"enabled":true}"#,
            ),
            (
                "GET",
                "/projects/10/environments/20/postgres-login/preview",
                "",
            ),
        ] {
            let response = configure_routes()
                .layer(Extension(metadata()))
                .with_state(state.clone())
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                problem_status(response).await,
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn reading_it_needs_access_to_external_services() {
        let state = state(
            MockDatabase::new(DatabaseBackend::Postgres),
            RecordingAuditLogger::default(),
        );
        let other_key = temps_auth::AuthContext::new_api_key(
            auth(Role::Admin).require_user().unwrap().clone(),
            None,
            Some(vec![temps_auth::Permission::ProjectsRead]),
            "projects-only".to_string(),
            7,
        );
        let refused =
            get_environment_postgres_login(State(state), RequireAuth(other_key), Path((10, 20)))
                .await
                .unwrap_err()
                .into_response();
        assert_eq!(problem_status(refused).await, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn only_an_instance_administrator_switches_or_previews() {
        let audit = RecordingAuditLogger::default();
        let state = state(MockDatabase::new(DatabaseBackend::Postgres), audit.clone());
        for role in [Role::Reader, Role::User] {
            let switched = set_environment_postgres_login(
                State(state.clone()),
                RequireAuth(auth(role.clone())),
                Path((10, 20)),
                Extension(metadata()),
                Json(UpdateEnvironmentPostgresLoginRequest { enabled: true }),
            )
            .await
            .unwrap_err()
            .into_response();
            assert_eq!(problem_status(switched).await, StatusCode::FORBIDDEN);
            let previewed = preview_environment_postgres_login(
                State(state.clone()),
                RequireAuth(auth(role)),
                Path((10, 20)),
            )
            .await
            .unwrap_err()
            .into_response();
            assert_eq!(problem_status(previewed).await, StatusCode::FORBIDDEN);
        }
        assert!(audit.operations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_environment_of_another_project_is_not_found_and_not_audited() {
        let audit = RecordingAuditLogger::default();
        let database = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::environments::Model>::new()]);
        let response = set_environment_postgres_login(
            State(state(database, audit.clone())),
            RequireAuth(auth(Role::Admin)),
            Path((10, 20)),
            Extension(metadata()),
            Json(UpdateEnvironmentPostgresLoginRequest { enabled: true }),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(problem_status(response).await, StatusCode::NOT_FOUND);
        assert!(audit.operations.lock().unwrap().is_empty());
    }

    /// Switching it on answers with what is stored now, reading it answers the
    /// same, and the change is recorded with both sides.
    #[tokio::test]
    async fn a_switch_answers_with_the_new_login_and_is_audited() {
        use temps_entities::{
            environment_postgres_login_settings as settings, external_services,
            postgres_login_handovers as handovers, project_services,
        };
        let environment = || [crate::services::environment_model(20, 10, "preview")];
        let on = || {
            [settings::Model {
                environment_id: 20,
                enabled: true,
                legacy_databases: serde_json::json!({}),
                changed_at: chrono::Utc::now(),
            }]
        };
        let pending = || {
            [handovers::Model {
                service_id: 4,
                environment_id: 20,
                database_name: "shop_preview".into(),
                previous_login: uuid::Uuid::from_u128(1),
                current_login: Some(uuid::Uuid::from_u128(2)),
                switched_at: chrono::Utc::now(),
                recorded_at: chrono::Utc::now(),
            }]
        };
        let database = MockDatabase::new(DatabaseBackend::Postgres)
            // The switch: nothing stored yet, and no PostgreSQL service linked.
            .append_query_results([environment()])
            .append_query_results([Vec::<settings::Model>::new()])
            .append_query_results([Vec::<(
                project_services::Model,
                Option<external_services::Model>,
            )>::new()])
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            // Its answer, and the read after it.
            .append_query_results([environment()])
            .append_query_results([on()])
            .append_query_results([pending()])
            .append_query_results([environment()])
            .append_query_results([on()])
            .append_query_results([pending()]);
        let audit = RecordingAuditLogger::default();
        let router = configure_routes()
            .layer(Extension(auth(Role::Admin)))
            .layer(Extension(metadata()))
            .with_state(state(database, audit.clone()));
        for (method, body) in [("PUT", r#"{"enabled":true}"#), ("GET", "")] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/projects/10/environments/20/postgres-login")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let answer = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
            assert_eq!(status, StatusCode::OK, "{method}: {answer}");
            assert_eq!(
                answer,
                serde_json::json!({
                    "enabled": true,
                    "login": "environment",
                    "handing_over_service_ids": [4],
                }),
                "{method}"
            );
        }
        let recorded = audit.operations.lock().unwrap();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert_eq!(recorded[0].0, "ENVIRONMENT_POSTGRES_LOGIN_CHANGED");
        let change: serde_json::Value = serde_json::from_str(&recorded[0].1).unwrap();
        assert_eq!(change["previously_enabled"], false);
        assert_eq!(change["enabled"], true);
        assert_eq!(change["environment_id"], 20);
    }

    /// An audit log that waits, so the request can be dropped meanwhile.
    #[derive(Clone, Default)]
    struct SlowAudit {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        recorded: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl temps_core::AuditLogger for SlowAudit {
        async fn create_audit_log(&self, _: &dyn AuditOperation) -> temps_core::AuditResult<()> {
            self.entered.notify_one();
            self.release.notified().await;
            self.recorded.notify_one();
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_client_that_disconnects_does_not_stop_the_audit() {
        let database = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[crate::services::environment_model(20, 10, "preview")]])
            .append_query_results([Vec::<
                temps_entities::environment_postgres_login_settings::Model,
            >::new()]);
        let audit = SlowAudit::default();
        let mut request = tokio::spawn(set_environment_postgres_login(
            State(state(database, audit.clone())),
            RequireAuth(auth(Role::Admin)),
            Path((10, 20)),
            Extension(metadata()),
            Json(UpdateEnvironmentPostgresLoginRequest { enabled: false }),
        ));
        tokio::select! {
            () = audit.entered.notified() => {}
            early = &mut request => panic!("answered before the audit: {early:?}"),
        }
        request.abort();
        assert!(request.await.expect_err("aborted").is_cancelled());
        audit.release.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            audit.recorded.notified(),
        )
        .await
        .expect("the audit is still recorded");
    }
}
