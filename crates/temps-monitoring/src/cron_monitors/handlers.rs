// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;
use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::{
    problemdetails::{self, Problem},
    AuditContext, AuditOperation, RequestMetadata,
};
use tracing::Instrument;
use utoipa::{IntoParams, OpenApi};

pub struct CronMonitorsState {
    pub service: Arc<CronMonitorService>,
    pub alarms: Arc<crate::AlarmService>,
    pub audit: Arc<dyn temps_core::AuditLogger>,
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}
impl From<CronMonitorError> for Problem {
    fn from(error: CronMonitorError) -> Self {
        let status = match &error {
            CronMonitorError::Invalid { .. } => StatusCode::BAD_REQUEST,
            CronMonitorError::NotFound { .. } | CronMonitorError::ScopeNotFound { .. } => {
                StatusCode::NOT_FOUND
            }
            CronMonitorError::Conflict { .. } | CronMonitorError::AlreadyConfigured { .. } => {
                StatusCode::CONFLICT
            }
            CronMonitorError::Limit => StatusCode::TOO_MANY_REQUESTS,
            CronMonitorError::Database(_)
            | CronMonitorError::StoredConfiguration { .. }
            | CronMonitorError::Alarm(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if status.is_server_error() {
            tracing::error!(error = %error, "Cron monitor operation failed");
        }
        let detail = match &error {
            CronMonitorError::Database(_) | CronMonitorError::Alarm(_) => {
                "Cron monitor operation failed; check the server logs for details".into()
            }
            CronMonitorError::Invalid { .. }
            | CronMonitorError::Limit
            | CronMonitorError::NotFound { .. }
            | CronMonitorError::Conflict { .. }
            | CronMonitorError::AlreadyConfigured { .. }
            | CronMonitorError::ScopeNotFound { .. }
            | CronMonitorError::StoredConfiguration { .. } => error.to_string(),
        };
        problemdetails::new(status)
            .with_title("Cron monitor operation failed")
            .with_detail(detail)
    }
}
#[derive(Deserialize, IntoParams)]
pub struct CronMonitorQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}
#[derive(Serialize)]
struct CronAudit {
    context: AuditContext,
    project_id: i32,
    monitor_id: i32,
    operation: &'static str,
}
impl AuditOperation for CronAudit {
    fn operation_type(&self) -> String {
        self.operation.into()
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
async fn audit(
    state: &CronMonitorsState,
    user_id: i32,
    metadata: RequestMetadata,
    project_id: i32,
    monitor_id: i32,
    operation: &'static str,
) {
    let event = CronAudit {
        context: AuditContext {
            user_id,
            ip_address: Some(metadata.ip_address),
            user_agent: metadata.user_agent,
        },
        project_id,
        monitor_id,
        operation,
    };
    if let Err(error) = state.audit.create_audit_log(&event).await {
        tracing::error!(project_id,monitor_id,operation,error=%error,"Could not record cron monitor audit event");
    }
}

/// List a project's cron monitors.
///
/// Cron monitors are governed by the environments permissions: reading needs
/// `environments:read`, changing them `environments:write`. The `crons:*`
/// permissions govern deployment cron jobs, not these monitors.
#[utoipa::path(get,path="/projects/{project_id}/cron-monitors",tag="Cron Monitors",operation_id="listCronMonitors",params(("project_id"=i32,Path,description="Project ID"),CronMonitorQuery),
responses((status=200,description="Success",body=CronMonitorList),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Already exists"),(status=429,description="Monitor limit reached"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn list(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<CronMonitorsState>>,
    Path(project_id): Path<i32>,
    Query(query): Query<CronMonitorQuery>,
) -> Result<Json<CronMonitorList>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state
        .service
        .list_monitors(
            project_id,
            query.page.unwrap_or(1),
            temps_core::pagination::clamp_page_size(query.page_size),
        )
        .await?;
    Ok(Json(result))
}

/// Create a cron monitor. Requires `environments:write` (see `listCronMonitors`).
#[utoipa::path(post,path="/projects/{project_id}/cron-monitors",tag="Cron Monitors",operation_id="createCronMonitor",params(("project_id"=i32,Path,description="Project ID")),
request_body=CreateCronMonitor,
responses((status=201,description="Success",body=CronMonitorView),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Already exists"),(status=429,description="Monitor limit reached"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn create(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<CronMonitorsState>>,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(input): Json<CreateCronMonitor>,
) -> Result<(StatusCode, Json<CronMonitorView>), Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state.service.create_monitor(project_id, input).await?;
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        result.id,
        "CRON_MONITOR_CREATED",
    )
    .await;
    Ok((StatusCode::CREATED, Json(result)))
}

/// Get one cron monitor. Requires `environments:read` (see `listCronMonitors`).
#[utoipa::path(get,path="/projects/{project_id}/cron-monitors/{monitor_id}",tag="Cron Monitors",operation_id="getCronMonitor",params(("project_id"=i32,Path,description="Project ID"),("monitor_id"=i32,Path,description="Monitor ID")),
responses((status=200,description="Success",body=CronMonitorView),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Already exists"),(status=429,description="Monitor limit reached"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn get_one(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<CronMonitorsState>>,
    Path((project_id, monitor_id)): Path<(i32, i32)>,
) -> Result<Json<CronMonitorView>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state.service.get_monitor(project_id, monitor_id).await?;
    Ok(Json(result))
}

/// Change a cron monitor. The `config` fields given replace the stored ones and
/// the omitted ones are kept. Requires `environments:write` (see `listCronMonitors`).
#[utoipa::path(patch,path="/projects/{project_id}/cron-monitors/{monitor_id}",tag="Cron Monitors",operation_id="updateCronMonitor",params(("project_id"=i32,Path,description="Project ID"),("monitor_id"=i32,Path,description="Monitor ID")),
request_body=UpdateCronMonitor,
responses((status=200,description="Success",body=CronMonitorView),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Configured since it was read, with `expect_unconfigured`"),(status=429,description="Monitor limit reached"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn update(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<CronMonitorsState>>,
    Path((project_id, monitor_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(input): Json<UpdateCronMonitor>,
) -> Result<Json<CronMonitorView>, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state
        .service
        .update_monitor(project_id, monitor_id, input)
        .await?;
    audit(
        &state,
        auth.user_id(),
        metadata,
        project_id,
        monitor_id,
        "CRON_MONITOR_UPDATED",
    )
    .await;
    Ok(Json(result))
}

/// Delete a cron monitor. Requires `environments:write` (see `listCronMonitors`).
#[utoipa::path(delete,path="/projects/{project_id}/cron-monitors/{monitor_id}",tag="Cron Monitors",operation_id="deleteCronMonitor",params(("project_id"=i32,Path,description="Project ID"),("monitor_id"=i32,Path,description="Monitor ID")),
responses((status=204,description="Success"),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Already exists"),(status=429,description="Monitor limit reached"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn delete(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<CronMonitorsState>>,
    Path((project_id, monitor_id)): Path<(i32, i32)>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<StatusCode, Problem> {
    permission_guard!(auth, EnvironmentsWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    // In a task of its own: a client that disconnects drops this handler, and
    // a committed deletion must still be audited. A failure is logged in the
    // task too, since by then nobody may be waiting for its result.
    let user_id = auth.user_id();
    let deletion = tokio::spawn(
        async move {
            state
                .service
                .delete_monitor(project_id, monitor_id, &state.alarms)
                .await
                .inspect_err(|error| {
                    tracing::error!(project_id, monitor_id, %error, "Failed to delete cron monitor");
                })?;
            audit(
                &state,
                user_id,
                metadata,
                project_id,
                monitor_id,
                "CRON_MONITOR_DELETED",
            )
            .await;
            Ok::<(), CronMonitorError>(())
        }
        .in_current_span(),
    );
    deletion.await.map_err(|error| {
        tracing::error!(project_id, monitor_id, %error, "Cron monitor deletion task failed");
        temps_core::error_builder::internal_server_error()
            .title("Cron monitor operation failed")
            .detail(format!("Deleting cron monitor {monitor_id} of project {project_id} did not finish; check the server logs for details"))
            .build()
    })??;
    Ok(StatusCode::NO_CONTENT)
}

/// List a cron monitor's runs. Requires `environments:read` (see `listCronMonitors`).
#[utoipa::path(get,path="/projects/{project_id}/cron-monitors/{monitor_id}/runs",tag="Cron Monitors",operation_id="listCronMonitorRuns",params(("project_id"=i32,Path,description="Project ID"),("monitor_id"=i32,Path,description="Monitor ID"),CronMonitorQuery),
responses((status=200,description="Success",body=CronMonitorRunList),(status=400,description="Invalid configuration"),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Not found"),(status=409,description="Already exists"),(status=429,description="Monitor limit reached"),(status=500,description="Internal error")),security(("bearer_auth"=[])))]
pub async fn runs(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<CronMonitorsState>>,
    Path((project_id, monitor_id)): Path<(i32, i32)>,
    Query(query): Query<CronMonitorQuery>,
) -> Result<Json<CronMonitorRunList>, Problem> {
    permission_guard!(auth, EnvironmentsRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let result = state
        .service
        .list_monitor_runs(
            project_id,
            monitor_id,
            query.page.unwrap_or(1),
            temps_core::pagination::clamp_page_size(query.page_size),
        )
        .await?;
    Ok(Json(result))
}

pub fn routes() -> Router<Arc<CronMonitorsState>> {
    Router::new()
        .route(
            "/projects/{project_id}/cron-monitors",
            get(list).post(create),
        )
        .route(
            "/projects/{project_id}/cron-monitors/{monitor_id}",
            get(get_one).patch(update).delete(delete),
        )
        .route(
            "/projects/{project_id}/cron-monitors/{monitor_id}/runs",
            get(runs),
        )
}
#[derive(OpenApi)]
#[openapi(
    paths(list, create, get_one, update, delete, runs),
    components(schemas(
        CreateCronMonitor,
        UpdateCronMonitor,
        CronMonitorView,
        CronMonitorList,
        CronMonitorRunList,
        CronMonitorRun,
        MonitorConfig,
        MonitorConfigPatch,
        MonitorSchedule,
        MonitorSeverity
    ))
)]
pub struct CronMonitorsApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use tower::ServiceExt;
    #[test]
    fn caller_facing_errors_keep_their_status_and_message() {
        for (error, status, expected) in [
            (
                CronMonitorError::Invalid {
                    reason: "schedule is empty".into(),
                },
                StatusCode::BAD_REQUEST,
                "Invalid cron monitor: schedule is empty",
            ),
            (
                CronMonitorError::Limit,
                StatusCode::TOO_MANY_REQUESTS,
                "Cron monitor limit reached",
            ),
            (
                CronMonitorError::NotFound {
                    project_id: 3,
                    monitor_id: 9,
                },
                StatusCode::NOT_FOUND,
                "Cron monitor 9 was not found in project 3",
            ),
            (
                CronMonitorError::Conflict {
                    slug: "nightly".into(),
                    project_id: 3,
                    environment_id: Some(5),
                },
                StatusCode::CONFLICT,
                "Cron monitor 'nightly' already exists in project 3 for environment 5",
            ),
            (
                CronMonitorError::Conflict {
                    slug: "nightly".into(),
                    project_id: 3,
                    environment_id: None,
                },
                StatusCode::CONFLICT,
                "Cron monitor 'nightly' already exists in project 3 with no environment",
            ),
            (
                CronMonitorError::AlreadyConfigured {
                    project_id: 3,
                    monitor_id: 9,
                },
                StatusCode::CONFLICT,
                "Cron monitor 9 in project 3 was configured since it was read; review its configuration before changing it",
            ),
            (
                CronMonitorError::ScopeNotFound {
                    project_id: 3,
                    environment_id: Some(5),
                },
                StatusCode::NOT_FOUND,
                "Environment 5 not found in project 3",
            ),
            (
                CronMonitorError::ScopeNotFound {
                    project_id: 3,
                    environment_id: None,
                },
                StatusCode::NOT_FOUND,
                "Project 3 not found",
            ),
            (
                CronMonitorError::StoredConfiguration { monitor_id: 9 },
                StatusCode::INTERNAL_SERVER_ERROR,
                "Stored cron monitor 9 has invalid configuration",
            ),
        ] {
            let problem = Problem::from(error);
            assert_eq!(problem.status_code, status);
            assert_eq!(problem.body["detail"].as_str(), Some(expected));
        }
    }
    #[tokio::test]
    async fn storage_and_alarm_causes_do_not_escape_http_problems() {
        use axum::response::IntoResponse;
        for error in [
            CronMonitorError::from(DbErr::Custom("synthetic internal storage detail".into())),
            CronMonitorError::from(crate::AlarmError::Database {
                operation: "synthetic internal alarm operation".into(),
                reason: "synthetic internal alarm detail".into(),
            }),
        ] {
            let response = Problem::from(error).into_response();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let detail = body["detail"].as_str().unwrap();
            assert!(detail.contains("server logs"));
            assert!(!detail.contains("synthetic internal"));
        }
    }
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
    #[async_trait::async_trait]
    impl temps_core::AuditLogger for NoAudit {
        async fn create_audit_log(&self, _: &dyn AuditOperation) -> temps_core::AuditResult<()> {
            Ok(())
        }
    }
    struct Denied;
    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for Denied {
        async fn user_can_access_project(
            &self,
            _: i32,
            _: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(false)
        }
    }
    async fn call(auth: Option<temps_authz::AuthContext>, method: &str, uri: &str) -> StatusCode {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let state = Arc::new(CronMonitorsState {
            service: Arc::new(CronMonitorService::new(db.clone())),
            alarms: Arc::new(crate::AlarmService::new(
                db,
                Arc::new(super::super::tests::Notifications),
                Arc::new(super::super::tests::Queue),
            )),
            audit: Arc::new(NoAudit),
            project_access_checker: Some(Arc::new(Denied)),
        });
        let body = if method == "POST" {
            r#"{"slug":"synthetic-job","config":{"schedule":{"type":"interval","value":1,"unit":"hour"}}}"#
        } else {
            r#"{"enabled":false}"#
        };
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        request.extensions_mut().insert(RequestMetadata {
            ip_address: "127.0.0.1".into(),
            user_agent: "test".into(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".into(),
            scheme: "http".into(),
            host: "localhost".into(),
            is_secure: false,
        });
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        routes()
            .with_state(state)
            .oneshot(request)
            .await
            .unwrap()
            .status()
    }
    #[tokio::test]
    async fn management_routes_require_auth_permissions_and_project_access() {
        for (method, uri) in [
            ("GET", "/projects/1/cron-monitors"),
            ("POST", "/projects/1/cron-monitors"),
            ("GET", "/projects/1/cron-monitors/2"),
            ("PATCH", "/projects/1/cron-monitors/2"),
            ("DELETE", "/projects/1/cron-monitors/2"),
            ("GET", "/projects/1/cron-monitors/2/runs"),
        ] {
            assert_eq!(
                call(None, method, uri).await,
                StatusCode::UNAUTHORIZED,
                "{method} {uri}"
            );
            assert_eq!(
                call(Some(session(temps_authz::Role::Reader)), method, uri).await,
                StatusCode::FORBIDDEN,
                "{method} {uri}"
            );
            assert_eq!(
                call(Some(session(temps_authz::Role::User)), method, uri).await,
                StatusCode::FORBIDDEN,
                "project membership: {method} {uri}"
            );
        }
        let auth = temps_authz::AuthContext::new_deployment_token(
            2,
            None,
            None,
            1,
            "synthetic".into(),
            vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
        );
        assert_eq!(
            call(Some(auth), "GET", "/projects/1/cron-monitors").await,
            StatusCode::FORBIDDEN
        );
    }
    /// #2489: a read-only key scoped to one project lists that project's
    /// check-in monitors, and cannot read another project or change one.
    #[tokio::test]
    async fn project_key_reads_only_its_own_projects_cron_monitors() {
        use sea_orm::Value;
        use std::collections::BTreeMap;
        let key = |project_id| {
            let user = session(temps_authz::Role::Reader)
                .user
                .expect("a session has a user");
            temps_authz::AuthContext::new_api_key(
                user,
                Some(temps_authz::Role::Reader),
                None,
                "tkp_synthetic".into(),
                1,
            )
            .with_api_key_scope(Some(temps_authz::ApiKeyScope {
                project_id,
                environment_id: None,
            }))
        };
        let send = |method: &'static str, uri: &'static str| async move {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![BTreeMap::from([(
                        "id".to_string(),
                        Value::Int(Some(1)),
                    )])]])
                    .append_query_results([vec![BTreeMap::from([(
                        "n".to_string(),
                        Value::BigInt(Some(0)),
                    )])]])
                    .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
                    .into_connection(),
            );
            let state = Arc::new(CronMonitorsState {
                service: Arc::new(CronMonitorService::new(db.clone())),
                alarms: Arc::new(crate::AlarmService::new(
                    db,
                    Arc::new(super::super::tests::Notifications),
                    Arc::new(super::super::tests::Queue),
                )),
                audit: Arc::new(NoAudit),
                project_access_checker: None,
            });
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":false}"#))
                .unwrap();
            request.extensions_mut().insert(key(1));
            let response = routes().with_state(state).oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            (status, body)
        };
        let (status, body) = send("GET", "/projects/1/cron-monitors").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for (method, uri) in [
            ("GET", "/projects/2/cron-monitors"),
            ("GET", "/projects/2/cron-monitors/3/runs"),
            ("PATCH", "/projects/1/cron-monitors/3"),
            ("DELETE", "/projects/1/cron-monitors/3"),
        ] {
            let (status, body) = send(method, uri).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_eq!(
                body["type"], "https://temps.sh/probs/api-key-scope-denied",
                "{method} {uri}"
            );
        }
    }
    /// #2489: the scope checks only the project in the path, so a key reading
    /// its own project's check-in monitors with a neighbour's monitor ID gets
    /// nothing of the neighbour: its monitor is not listed, and neither it nor
    /// its runs are found through the key's project.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn project_key_cannot_read_a_neighbours_cron_monitors_through_its_own_project() {
        use sea_orm::{ActiveModelTrait, Set};
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
                eprintln!("Skipping neighbour cron monitor test: {e}");
                return;
            }
            Err(e) => panic!("neighbour cron monitor test database setup failed: {e}"),
        };
        let mut projects = Vec::new();
        for _ in 0..2 {
            let project = temps_entities::projects::ActiveModel {
                name: Set("Synthetic monitors".into()),
                slug: Set(uuid::Uuid::new_v4().to_string()),
                repo_name: Set("synthetic".into()),
                repo_owner: Set("synthetic".into()),
                directory: Set("/synthetic".into()),
                main_branch: Set("main".into()),
                preset: Set(temps_entities::preset::Preset::NextJs),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.connection())
            .await
            .expect("insert project");
            projects.push(project.id);
        }
        let (project_id, other_project) = (projects[0], projects[1]);
        let service = Arc::new(CronMonitorService::new(db.connection_arc()));
        let mut monitor_of = std::collections::HashMap::new();
        for (project, slug, id) in [
            (project_id, "own-nightly", '1'),
            (other_project, "neighbour-nightly", '2'),
        ] {
            let check_in = super::super::MonitorCheckIn {
                id: id.to_string().repeat(32),
                slug: slug.into(),
                status: "ok".into(),
                duration: None,
                config: Some(
                    serde_json::from_value(serde_json::json!({
                        "schedule": {"type": "crontab", "value": "0 3 * * *"},
                    }))
                    .expect("a monitor config"),
                ),
                release: None,
                environment: None,
                trace_id: None,
                span_id: None,
            };
            service
                .ingest_at(project, None, None, vec![check_in], Utc::now())
                .await
                .expect("check in");
            let listed = service
                .list_monitors(project, 1, 20)
                .await
                .expect("list monitors");
            monitor_of.insert(project, listed.items[0].id);
        }
        let (own_monitor, other_monitor) = (monitor_of[&project_id], monitor_of[&other_project]);
        let state = Arc::new(CronMonitorsState {
            service,
            alarms: Arc::new(crate::AlarmService::new(
                db.connection_arc(),
                Arc::new(super::super::tests::Notifications),
                Arc::new(super::super::tests::Queue),
            )),
            audit: Arc::new(NoAudit),
            project_access_checker: None,
        });
        let user = session(temps_authz::Role::Reader)
            .user
            .expect("a session has a user");
        let key = temps_authz::AuthContext::new_api_key(
            user,
            Some(temps_authz::Role::Reader),
            None,
            "tkp_synthetic".into(),
            1,
        )
        .with_api_key_scope(Some(temps_authz::ApiKeyScope {
            project_id,
            environment_id: None,
        }));
        let send = |uri: String| {
            let router = routes().with_state(state.clone());
            let key = key.clone();
            async move {
                let mut request = Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .expect("request");
                request.extensions_mut().insert(key);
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

        // The key's own monitor and its run are readable, so the refusals
        // below are about the neighbour, not a broken route.
        let (status, body) = send(format!("/projects/{project_id}/cron-monitors")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let listed: Vec<i64> = body["items"]
            .as_array()
            .expect("a list of monitors")
            .iter()
            .filter_map(|monitor| monitor["id"].as_i64())
            .collect();
        assert_eq!(listed, vec![i64::from(own_monitor)], "{body}");
        assert_eq!(body["total"], 1, "{body}");
        let (status, body) = send(format!(
            "/projects/{project_id}/cron-monitors/{own_monitor}"
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], own_monitor, "{body}");
        assert_eq!(body["project_id"], project_id, "{body}");
        let (status, body) = send(format!(
            "/projects/{project_id}/cron-monitors/{own_monitor}/runs"
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 1, "{body}");

        for uri in [
            format!("/projects/{project_id}/cron-monitors/{other_monitor}"),
            format!("/projects/{project_id}/cron-monitors/{other_monitor}/runs"),
        ] {
            let (status, body) = send(uri.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        }
    }
    /// #2435: the list serves and echoes the clamped page size (the service
    /// itself rejects a size outside 1-100, so the handler must clamp first).
    #[tokio::test]
    async fn the_list_serves_and_echoes_the_clamped_page_size() {
        use axum::response::IntoResponse;
        use sea_orm::Value;
        use std::collections::BTreeMap;
        for (requested, served) in [(0u64, 1u64), (101, 100)] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![BTreeMap::from([(
                        "id".to_string(),
                        Value::Int(Some(1)),
                    )])]])
                    .append_query_results([vec![BTreeMap::from([(
                        "n".to_string(),
                        Value::BigInt(Some(0)),
                    )])]])
                    .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
                    .into_connection(),
            );
            let state = Arc::new(CronMonitorsState {
                service: Arc::new(CronMonitorService::new(db.clone())),
                alarms: Arc::new(crate::AlarmService::new(
                    db,
                    Arc::new(super::super::tests::Notifications),
                    Arc::new(super::super::tests::Queue),
                )),
                audit: Arc::new(NoAudit),
                project_access_checker: None,
            });
            let response = list(
                RequireAuth(session(temps_authz::Role::Admin)),
                State(state),
                Path(1),
                Query(CronMonitorQuery {
                    page: None,
                    page_size: Some(requested),
                }),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK, "requested {requested}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["page_size"], served, "requested {requested}");
        }
    }
    /// Refuses the recovery it is given, or takes it once told to.
    enum Recovery {
        Fails,
        Waits(Arc<tokio::sync::Notify>),
    }
    #[async_trait::async_trait]
    impl temps_core::notifications::NotificationService for Recovery {
        async fn send_notification(
            &self,
            _: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            match self {
                Self::Fails => Err(temps_core::notifications::NotificationError::SendError(
                    "synthetic refusal".into(),
                )),
                Self::Waits(answer) => {
                    answer.notified().await;
                    Ok(())
                }
            }
        }
        async fn send_email(
            &self,
            _: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(true)
        }
    }
    /// Sends the operations it is given on, after yielding as a write to a
    /// database does.
    struct Audited(tokio::sync::mpsc::Sender<String>);
    #[async_trait::async_trait]
    impl temps_core::AuditLogger for Audited {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            tokio::task::yield_now().await;
            self.0.try_send(operation.operation_type()).unwrap();
            Ok(())
        }
    }
    /// A monitor whose open alarm announced its failure, ready to delete.
    /// The database refuses the deletion itself unless it is `deleted`.
    fn deletable(
        recovery: Recovery,
        deleted: bool,
    ) -> (Arc<CronMonitorsState>, tokio::sync::mpsc::Receiver<String>) {
        use sea_orm::Value;
        use std::collections::BTreeMap;
        type Row = BTreeMap<&'static str, Value>;
        let now = Utc::now();
        let monitor: Row = [
            ("id", 2.into()),
            ("project_id", 1.into()),
            ("environment_id", None::<i32>.into()),
            ("slug", "synthetic-job".into()),
            ("config", serde_json::Value::Null.into()),
            ("alarm_severity", None::<String>.into()),
            ("status", "failing".into()),
            ("consecutive_failures", 1.into()),
            ("consecutive_successes", 0.into()),
            ("next_expected_at", now.into()),
            ("next_check_at", now.into()),
            ("last_check_in_at", None::<DateTime<Utc>>.into()),
            ("enabled", true.into()),
            ("managed_config", false.into()),
            ("alarm_id", 7.into()),
        ]
        .into();
        let alarm = temps_entities::alarms::Model {
            id: 7,
            project_id: Some(1),
            environment_id: None,
            deployment_id: None,
            container_id: None,
            service_id: None,
            alarm_type: "cron_job_failed".into(),
            severity: "warning".into(),
            status: "firing".into(),
            title: "Synthetic".into(),
            message: None,
            metadata: None,
            fired_at: now,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            silenced_until: None,
            created_at: now,
            updated_at: now,
        };
        let done = sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![Row::from([("live", 1.into())])], vec![monitor]])
            .append_query_results([[alarm.clone()], [alarm]])
            .append_query_results([Vec::<Row>::new()])
            .append_exec_results([done.clone()]);
        let db = if deleted {
            db.append_exec_results([done])
        } else {
            db.append_exec_errors([DbErr::Custom("synthetic refusal".into())])
        };
        let db = Arc::new(db.into_connection());
        let (audited, operations) = tokio::sync::mpsc::channel(4);
        let state = Arc::new(CronMonitorsState {
            service: Arc::new(CronMonitorService::new(db.clone())),
            alarms: Arc::new(crate::AlarmService::new(
                db,
                Arc::new(recovery),
                Arc::new(super::super::tests::Queue),
            )),
            audit: Arc::new(Audited(audited)),
            project_access_checker: None,
        });
        (state, operations)
    }
    fn delete_request(
        state: Arc<CronMonitorsState>,
    ) -> impl std::future::Future<Output = Result<StatusCode, Problem>> {
        delete(
            RequireAuth(session(temps_authz::Role::Admin)),
            State(state),
            Path((1, 2)),
            Extension(RequestMetadata {
                ip_address: "127.0.0.1".into(),
                user_agent: "test".into(),
                headers: Default::default(),
                visitor_id_cookie: None,
                session_id_cookie: None,
                base_url: "http://localhost".into(),
                scheme: "http".into(),
                host: "localhost".into(),
                is_secure: false,
            }),
        )
    }
    /// A deletion is audited and answered when the recovery of the alarm it
    /// closes cannot be sent.
    #[tokio::test]
    async fn a_deletion_is_audited_when_its_recovery_fails() {
        let (state, mut audited) = deletable(Recovery::Fails, true);
        let status = delete_request(state).await;
        assert!(matches!(status, Ok(StatusCode::NO_CONTENT)));
        assert_eq!(audited.try_recv().as_deref(), Ok("CRON_MONITOR_DELETED"));
    }
    /// A client that disconnects while the recovery is sent drops the
    /// handler, but not the deletion it started nor the audit of it.
    #[tokio::test]
    async fn a_deletion_is_audited_when_its_client_disconnects() {
        let answer = Arc::new(tokio::sync::Notify::new());
        let (state, mut audited) = deletable(Recovery::Waits(answer.clone()), true);
        let mut request = Box::pin(delete_request(state));
        assert!(futures::poll!(&mut request).is_pending());
        drop(request);
        answer.notify_one();
        let operation = tokio::time::timeout(std::time::Duration::from_secs(5), audited.recv());
        assert_eq!(
            operation.await.expect("audited in time").as_deref(),
            Some("CRON_MONITOR_DELETED")
        );
    }
    /// Collects what the log writes, and tells when a line arrives.
    #[derive(Clone)]
    struct Logged(tokio::sync::mpsc::Sender<String>);
    impl std::io::Write for Logged {
        fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
            self.0
                .try_send(String::from_utf8_lossy(line).into_owned())
                .unwrap();
            Ok(line.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    /// A deletion that fails once its client is gone says so in the log, with
    /// the monitor it was for, and is not audited as done.
    #[tokio::test]
    async fn a_deletion_that_fails_after_its_client_disconnects_is_logged() {
        let (lines, mut logged) = tokio::sync::mpsc::channel(64);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .with_ansi(false)
            .with_writer(move || Logged(lines.clone()))
            .finish();
        let _log = tracing::subscriber::set_default(subscriber);
        let answer = Arc::new(tokio::sync::Notify::new());
        let (state, mut audited) = deletable(Recovery::Waits(answer.clone()), false);
        let mut request = Box::pin(delete_request(state));
        assert!(futures::poll!(&mut request).is_pending());
        drop(request);
        answer.notify_one();
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), logged.recv());
        let line = line.await.expect("logged in time").expect("a line");
        for part in [
            "ERROR",
            "Failed to delete cron monitor",
            "project_id=1",
            "monitor_id=2",
            "synthetic refusal",
        ] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert!(audited.recv().await.is_none(), "nothing was deleted");
    }
}
