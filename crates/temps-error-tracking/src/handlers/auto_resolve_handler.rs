// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A project's auto-resolve setting: resolve issues that have had no event
//! for a number of hours, and how many issues that would resolve now.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    routing::get,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use temps_authz::{permission_guard, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::{AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::{IntoParams, OpenApi, ToSchema};

use super::audit::AuditContext;
use super::types::AppState;
use crate::services::group_workflow::{
    AutoResolveSetting, MAX_AUTO_RESOLVE_HOURS, MIN_AUTO_RESOLVE_HOURS,
};

#[derive(OpenApi)]
#[openapi(
    paths(get_error_auto_resolve, update_error_auto_resolve),
    components(schemas(AutoResolveResponse, UpdateAutoResolveRequest)),
    tags((name = "error-tracking", description = "Error tracking auto-resolve"))
)]
pub struct AutoResolveApiDoc;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/projects/{project_id}/error-auto-resolve",
        get(get_error_auto_resolve).put(update_error_auto_resolve),
    )
}

/// A project's auto-resolve setting.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AutoResolveResponse {
    /// Resolve unresolved issues without an event for this many hours;
    /// `null` when auto-resolve is off.
    pub after_hours: Option<i32>,
    /// Unresolved issues a pass would resolve now with `preview_hours`.
    pub would_resolve: u64,
    /// The window `would_resolve` was counted for: the one asked for, else
    /// `after_hours`; `null` when off and none was asked for.
    pub preview_hours: Option<i32>,
    /// Shortest allowed window, in hours.
    pub min_hours: i32,
    /// Longest allowed window, in hours (30 days).
    pub max_hours: i32,
}

impl From<AutoResolveSetting> for AutoResolveResponse {
    fn from(setting: AutoResolveSetting) -> Self {
        Self {
            after_hours: setting.after_hours,
            would_resolve: setting.would_resolve,
            preview_hours: setting.preview_hours,
            min_hours: MIN_AUTO_RESOLVE_HOURS,
            max_hours: MAX_AUTO_RESOLVE_HOURS,
        }
    }
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct AutoResolveQuery {
    /// Count the issues this window would resolve instead of the saved one.
    pub preview_hours: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateAutoResolveRequest {
    /// Hours without an event before an issue is resolved, 1 to 720;
    /// `null` turns auto-resolve off.
    pub after_hours: Option<i32>,
}

/// Audit event for a change to a project's auto-resolve setting.
#[derive(Debug, Clone, Serialize)]
pub struct AutoResolveAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub after_hours: Option<i32>,
}

impl AuditOperation for AutoResolveAudit {
    fn operation_type(&self) -> String {
        "ERROR_AUTO_RESOLVE_UPDATED".to_string()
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

/// Read the project's auto-resolve setting and how many issues it would
/// resolve now.
#[utoipa::path(
    get,
    path = "/projects/{project_id}/error-auto-resolve",
    tag = "error-tracking",
    operation_id = "getErrorAutoResolve",
    params(("project_id" = i32, Path, description = "Project ID"), AutoResolveQuery),
    responses(
        (status = 200, description = "The setting and its effect now", body = AutoResolveResponse),
        (status = 400, description = "preview_hours is outside 1 to 720"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_error_auto_resolve(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
    Query(query): Query<AutoResolveQuery>,
) -> Result<Json<AutoResolveResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingRead);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let setting = state
        .error_tracking_service
        .workflow
        .auto_resolve_setting(project_id, query.preview_hours)
        .await?;
    Ok(Json(setting.into()))
}

/// Turn auto-resolve on with a window, change the window, or turn it off.
/// The next background pass, within ten minutes, applies it.
#[utoipa::path(
    put,
    path = "/projects/{project_id}/error-auto-resolve",
    tag = "error-tracking",
    operation_id = "updateErrorAutoResolve",
    params(("project_id" = i32, Path, description = "Project ID")),
    request_body = UpdateAutoResolveRequest,
    responses(
        (status = 200, description = "The saved setting", body = AutoResolveResponse),
        (status = 400, description = "after_hours is outside 1 to 720"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "No such project"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_error_auto_resolve(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(project_id): Path<i32>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<UpdateAutoResolveRequest>,
) -> Result<Json<AutoResolveResponse>, Problem> {
    permission_guard!(auth, ErrorTrackingWrite);
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);
    let setting = state
        .error_tracking_service
        .workflow
        .set_auto_resolve(project_id, request.after_hours)
        .await?;
    let entry = AutoResolveAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        project_id,
        after_hours: setting.after_hours,
    };
    if let Err(e) = state.audit_service.create_audit_log(&entry).await {
        error!(
            project_id,
            "Failed to create audit log for ERROR_AUTO_RESOLVE_UPDATED: {e}"
        );
    }
    Ok(Json(setting.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::group_workflow_handler::tests::{
        app_state, metadata, seed, test_user, RecordingAuditLogger,
    };
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use temps_authz::Role;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    #[tokio::test]
    async fn without_a_token_the_setting_is_401() {
        use tower::ServiceExt;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let state = app_state(&db, Arc::new(RecordingAuditLogger::default()));
        for method in ["GET", "PUT"] {
            let response = routes()
                .with_state(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri("/projects/1/error-auto-resolve")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(r#"{"after_hours":24}"#))
                        .expect("request"),
                )
                .await
                .expect("the router answers");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
        }
    }

    #[tokio::test]
    async fn a_reader_cannot_change_the_setting() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = app_state(&db, recorder.clone());
        let problem = update_error_auto_resolve(
            State(state),
            RequireAuth(test_user(9, Role::Reader)),
            Path(1),
            Extension(metadata()),
            Json(UpdateAutoResolveRequest {
                after_hours: Some(24),
            }),
        )
        .await
        .expect_err("a reader must be refused");
        let response = problem.into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(recorder.entries.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn the_setting_is_saved_audited_and_refused_with_problem_details() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping auto-resolve handler test: {error}");
                return;
            }
            Err(error) => panic!("auto-resolve handler test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let (project_id, _, _) = seed(db.as_ref()).await;
        let recorder = Arc::new(RecordingAuditLogger::default());
        let state = app_state(&db, recorder.clone());
        let update = |after_hours| {
            update_error_auto_resolve(
                State(state.clone()),
                RequireAuth(test_user(7, Role::Admin)),
                Path(project_id),
                Extension(metadata()),
                Json(UpdateAutoResolveRequest { after_hours }),
            )
        };

        let saved = update(Some(48)).await.expect("save").0;
        assert_eq!(saved.after_hours, Some(48));
        assert_eq!(saved.min_hours, 1);
        assert_eq!(saved.max_hours, 720);

        let invalid = update(Some(0)).await.expect_err("zero hours");
        assert_eq!(invalid.status_code, StatusCode::BAD_REQUEST);
        assert!(invalid.body.contains_key("detail"), "{:?}", invalid.body);

        let read = get_error_auto_resolve(
            State(state.clone()),
            RequireAuth(test_user(9, Role::Reader)),
            Path(project_id),
            Query(AutoResolveQuery {
                preview_hours: None,
            }),
        )
        .await
        .expect("a reader can read")
        .0;
        assert_eq!(read.after_hours, Some(48));
        assert_eq!(read.preview_hours, Some(48));

        let missing = get_error_auto_resolve(
            State(state.clone()),
            RequireAuth(test_user(7, Role::Admin)),
            Path(project_id + 1000),
            Query(AutoResolveQuery {
                preview_hours: None,
            }),
        )
        .await
        .expect_err("no such project");
        assert_eq!(missing.status_code, StatusCode::NOT_FOUND);

        let entries = recorder.entries.lock().expect("lock");
        assert_eq!(entries.len(), 1, "only the successful write is audited");
        assert_eq!(entries[0].0, "ERROR_AUTO_RESOLVE_UPDATED");
        assert_eq!(entries[0].1["after_hours"], 48);
        assert_eq!(entries[0].1["project_id"], project_id);
    }

    /// Every route of this module: 401 without a credential, 403 (Problem
    /// Details) without error-tracking permission, for a reader on a write,
    /// and for a key scoped to another project.
    #[tokio::test]
    async fn every_route_refuses_the_wrong_credential_with_problem_details() {
        use crate::handlers::guard_matrix::{
            expect_each, no_error_tracking_key, other_project_key, reader, Call,
        };
        use axum::http::StatusCode;
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let state = crate::handlers::group_workflow_handler::tests::app_state(
            &db,
            Arc::new(
                crate::handlers::group_workflow_handler::tests::RecordingAuditLogger::default(),
            ),
        );
        let router = routes().with_state(state);
        let read = || vec![Call::new("GET", "/projects/1/error-auto-resolve", r#"{}"#)];
        let write = || {
            vec![Call::new(
                "PUT",
                "/projects/1/error-auto-resolve",
                r#"{"after_hours":24}"#,
            )]
        };
        let all = || [read(), write()].concat();
        expect_each(&router, &all(), None, StatusCode::UNAUTHORIZED).await;
        expect_each(
            &router,
            &all(),
            Some(&no_error_tracking_key()),
            StatusCode::FORBIDDEN,
        )
        .await;
        // A reader may read, not change.
        expect_each(&router, &write(), Some(&reader()), StatusCode::FORBIDDEN).await;
        expect_each(
            &router,
            &all(),
            Some(&other_project_key(2)),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
}
