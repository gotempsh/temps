// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `PUT /v1/sandboxes/{id}/project`: attach a project to a sandbox created
//! without one, so it can be given the project's linked services
//! (`POST /v1/sandboxes/{id}/runtime-environment`) like a sandbox created
//! from the project. Only the sandbox's creator may, with access to the
//! project; once attached, its project's members reach a workspace the way
//! they reach one created in the project. Audit-logged.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    response::IntoResponse,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use temps_auth::{permissions::Permission, project_access_guard, project_scope_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};

use crate::handlers::preview_access::{audit_context, write_audit};
use crate::handlers::sandboxes::sandbox_permission_guard;
use crate::handlers::SandboxAppState;

/// Request body for `PUT /v1/sandboxes/{id}/project`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachSandboxProjectBody {
    /// The project to attach. The caller needs access to it.
    pub project_id: i32,
}

/// The sandbox's project after the call.
#[derive(Debug, Serialize, ToSchema)]
pub struct SandboxProjectResponse {
    /// Sandbox public id (`sbx_...`).
    pub id: String,
    pub project_id: i32,
    /// `false` when the sandbox already had this project: nothing changed.
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SandboxProjectAttachedAudit {
    context: AuditContext,
    sandbox_id: String,
    project_id: i32,
}

impl AuditOperation for SandboxProjectAttachedAudit {
    fn operation_type(&self) -> String {
        "SANDBOX_PROJECT_ATTACHED".to_string()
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
        serde_json::to_string(self).map_err(|source| {
            temps_core::AuditError::serialize(
                format!(
                    "SandboxProjectAttachedAudit for sandbox {} and project {}",
                    self.sandbox_id, self.project_id
                ),
                source,
            )
        })
    }
}

/// Attach a project to a sandbox created without one.
///
/// Afterwards the sandbox is attached as if it had been created with
/// `project_id`: `runtime-environment` issues the project's linked services,
/// and the project's members reach a workspace through their project role.
/// Nothing is cloned or restarted. Calling it again with the same project
/// changes nothing (`changed: false`); a sandbox attached to another project
/// is refused with 409.
#[utoipa::path(
    tag = "Sandboxes",
    operation_id = "sandbox_attach_project",
    put,
    path = "/v1/sandboxes/{id}/project",
    params(("id" = String, Path, description = "Sandbox public id (`sbx_...`)")),
    request_body = AttachSandboxProjectBody,
    responses(
        (status = 200, description = "The sandbox's project", body = SandboxProjectResponse),
        (status = 400, description = "Invalid body, or an AI application's workspace"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions, or no access to the project"),
        (status = 404, description = "Sandbox or project not found"),
        (status = 409, description = "The sandbox is already attached to another project, or belongs to an agent run"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn attach_sandbox_project(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<SandboxAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<String>,
    Json(body): Json<AttachSandboxProjectBody>,
) -> Result<impl IntoResponse, Problem> {
    sandbox_permission_guard(&auth, Permission::SandboxesWrite, Permission::ProjectsWrite)?;
    // The same gate as creating a sandbox in the project.
    project_scope_guard!(auth, body.project_id);
    project_access_guard!(auth, body.project_id, state.project_access_checker);
    let user_id = auth.user_id();
    let attached = state
        .sandbox_service
        .attach_project(&id, user_id, body.project_id)
        .await?;
    let sandbox = attached.sandbox;

    if attached.changed {
        tracing::info!(
            user_id,
            sandbox_id = %sandbox.public_id,
            project_id = body.project_id,
            "project attached to sandbox"
        );
        let event = SandboxProjectAttachedAudit {
            context: audit_context(user_id, &metadata),
            sandbox_id: sandbox.public_id.clone(),
            project_id: body.project_id,
        };
        write_audit(&state, &event, &sandbox.public_id).await;
    }

    Ok(Json(SandboxProjectResponse {
        id: sandbox.public_id,
        project_id: body.project_id,
        changed: attached.changed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::sync::Mutex;
    use temps_auth::context::AuthContext;
    use temps_auth::permissions::Role;
    use temps_core::{
        AuditLogger, SensitiveAction, SensitiveActionAuthorizationError, SensitiveActionAuthorizer,
        SensitiveActionDecision, SensitiveActionPrincipal,
    };
    use temps_entities::ingress_mode::SandboxPreviewAccess;
    use temps_entities::{sandboxes, users};
    use tower::ServiceExt;

    const SANDBOX: &str = "sbx_deadbeef01234567";
    const CREATOR: i32 = 1;
    const PROJECT: i32 = 7;
    const OTHER_PROJECT: i32 = 8;

    fn user() -> users::Model {
        let now = Utc::now();
        users::Model {
            id: CREATOR,
            name: "Sandbox Owner".to_string(),
            email: "owner@example.com".to_string(),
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

    fn row(project_id: Option<i32>) -> sandboxes::Model {
        let now = Utc::now();
        sandboxes::Model {
            id: 11,
            public_id: SANDBOX.into(),
            user_id: Some(CREATOR),
            agent_run_id: None,
            name: "recipes".into(),
            status: "running".into(),
            lifecycle: "workspace".into(),
            project_id,
            source_repo_url: None,
            image: None,
            work_dir: "/workspace".into(),
            timeout_secs: 600,
            metadata: None,
            backend: None,
            node_id: None,
            created_at: now,
            last_activity_at: now,
            expires_at: now,
            preview_password_hash: None,
            preview_password_hint: None,
            preview_access: SandboxPreviewAccess::TempsLogin,
            preview_allowed_cidrs: Vec::new(),
            public_access: Default::default(),
            egress_policy: Default::default(),
            egress_recording: false,
        }
    }

    struct Allow;

    #[async_trait::async_trait]
    impl SensitiveActionAuthorizer for Allow {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(SensitiveActionDecision::Allow)
        }
    }

    /// The caller is on `PROJECT` only.
    struct OnProject;

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for OnProject {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(project_id == PROJECT)
        }
    }

    #[derive(Default)]
    struct RecordingAudit {
        records: Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.records
                .lock()
                .map_err(|_| {
                    temps_core::AuditError::write(
                        operation.operation_type(),
                        "audit mutex poisoned",
                    )
                })?
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "198.51.100.4".into(),
            user_agent: "test".into(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".into(),
            scheme: "http".into(),
            host: "localhost".into(),
            is_secure: false,
        }
    }

    fn app(role: Option<Role>, db: MockDatabase, audit: Arc<RecordingAudit>) -> axum::Router {
        let db = Arc::new(db.into_connection());
        let service =
            Arc::new(crate::services::sandbox_service::tests::preview_test_service_with_db(db));
        let image_preparation =
            crate::services::sandbox_service::tests::image_preparation_for(&service);
        let state = Arc::new(SandboxAppState {
            sandbox_service: service,
            snapshot_service: None,
            project_access_checker: Some(Arc::new(OnProject)),
            audit_service: Some(audit),
            sensitive_action_authorizer: Arc::new(Allow),
            image_preparation,
        });
        let router = crate::handlers::configure_routes()
            .with_state(state)
            .layer(Extension(metadata()));
        match role {
            Some(role) => router.layer(Extension(AuthContext::new_persisted_session(
                user(),
                role,
                9,
            ))),
            None => router,
        }
    }

    async fn put(app: axum::Router, body: &str) -> (StatusCode, serde_json::Value) {
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/v1/sandboxes/{SANDBOX}/project"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .expect("request");
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    fn no_database() -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
    }

    #[tokio::test]
    async fn it_needs_a_signed_in_caller() {
        let audit = Arc::new(RecordingAudit::default());
        let (status, _) = put(app(None, no_database(), audit), r#"{"project_id":7}"#).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_read_only_caller_is_refused() {
        let audit = Arc::new(RecordingAudit::default());
        let (status, body) = put(
            app(Some(Role::Reader), no_database(), audit.clone()),
            r#"{"project_id":7}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(audit.records.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_project_the_caller_cannot_reach_is_refused_before_the_sandbox_is_read() {
        let audit = Arc::new(RecordingAudit::default());
        let (status, body) = put(
            app(Some(Role::User), no_database(), audit.clone()),
            &format!(r#"{{"project_id":{OTHER_PROJECT}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["type"], "https://temps.sh/probs/project-access-denied",
            "{body}"
        );
        assert!(audit.records.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_creator_attaches_a_project_and_it_is_audited() {
        let audit = Arc::new(RecordingAudit::default());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row(None)]])
            .append_query_results([vec![std::collections::BTreeMap::from([(
                "id".to_string(),
                sea_orm::Value::Int(Some(PROJECT)),
            )])]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_exec_results([MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }]);
        let (status, body) = put(
            app(Some(Role::User), db, audit.clone()),
            r#"{"project_id":7}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "id": SANDBOX, "project_id": PROJECT, "changed": true })
        );
        let records = audit.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "SANDBOX_PROJECT_ATTACHED");
        assert!(
            records[0].1.contains(SANDBOX) && records[0].1.contains("\"project_id\":7"),
            "{}",
            records[0].1
        );
    }

    #[tokio::test]
    async fn the_same_project_again_changes_nothing_and_is_not_audited() {
        let audit = Arc::new(RecordingAudit::default());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![row(Some(PROJECT))]])
            .append_query_results([vec![std::collections::BTreeMap::from([(
                "id".to_string(),
                sea_orm::Value::Int(Some(PROJECT)),
            )])]]);
        let (status, body) = put(
            app(Some(Role::User), db, audit.clone()),
            r#"{"project_id":7}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changed"], false);
        assert!(audit.records.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_sandbox_with_another_project_is_a_conflict_in_problem_details() {
        let audit = Arc::new(RecordingAudit::default());
        let db =
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![row(Some(3))]]);
        let (status, body) = put(
            app(Some(Role::User), db, audit.clone()),
            r#"{"project_id":7}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["title"], "Sandbox Already Attached To A Project");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("project 3") && detail.contains(SANDBOX),
            "{detail}"
        );
        assert!(audit.records.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unknown_field_is_a_bad_request() {
        let audit = Arc::new(RecordingAudit::default());
        let (status, _) = put(
            app(Some(Role::User), no_database(), audit),
            r#"{"project_id":7,"move":true}"#,
        )
        .await;
        assert!(status.is_client_error(), "{status}");
    }
}
