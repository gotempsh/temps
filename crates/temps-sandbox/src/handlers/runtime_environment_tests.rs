// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may ask for a sandbox's runtime environment. What it then contains is
//! covered by the service's `data_network` tests.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::Extension;
use chrono::Utc;
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_auth::context::AuthContext;
use temps_auth::permissions::{Permission, Role};
use temps_core::{
    SensitiveAction, SensitiveActionAuthorizationError, SensitiveActionAuthorizer,
    SensitiveActionDecision, SensitiveActionPrincipal,
};
use temps_entities::ingress_mode::SandboxPreviewAccess;
use temps_entities::{sandboxes, users};
use tower::ServiceExt;

use super::SandboxAppState;

const SANDBOX: &str = "sbx_deadbeef01234567";
const CREATOR: i32 = 1;
const PROJECT: i32 = 7;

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

fn row() -> sandboxes::Model {
    let now = Utc::now();
    sandboxes::Model {
        id: 11,
        public_id: SANDBOX.into(),
        user_id: Some(CREATOR),
        agent_run_id: None,
        name: "recipes".into(),
        status: "running".into(),
        lifecycle: "workspace".into(),
        project_id: Some(PROJECT),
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

/// The caller is on `PROJECT`, with a role that holds these permissions.
struct RoleOnProject(&'static [Permission]);

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for RoleOnProject {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(project_id == PROJECT)
    }

    async fn effective_project_permissions(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Some(self.0.iter().map(ToString::to_string).collect()))
    }
}

const READS: &[Permission] = &[Permission::ProjectsRead, Permission::SandboxesRead];
const WORKS: &[Permission] = &[
    Permission::ProjectsRead,
    Permission::SandboxesRead,
    Permission::SandboxesExec,
    Permission::SandboxesRuntimeEnvironment,
];

/// Asks for the sandbox's variables. The handler finds the sandbox; the
/// service, reached only when the caller is allowed, finds it gone. So 404 is
/// "allowed" here, without a Docker network or a database service.
async fn ask(auth: AuthContext, role: &'static [Permission]) -> (StatusCode, serde_json::Value) {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![row()]])
        .append_query_results([Vec::<sandboxes::Model>::new()]);
    let service = Arc::new(
        crate::services::sandbox_service::tests::preview_test_service_with_db(Arc::new(
            db.into_connection(),
        )),
    );
    let image_preparation =
        crate::services::sandbox_service::tests::image_preparation_for(&service);
    let app = super::configure_routes()
        .with_state(Arc::new(SandboxAppState {
            sandbox_service: service,
            snapshot_service: None,
            project_access_checker: Some(Arc::new(RoleOnProject(role))),
            audit_service: None,
            sensitive_action_authorizer: Arc::new(Allow),
            image_preparation,
        }))
        .layer(Extension(temps_core::RequestMetadata {
            ip_address: "198.51.100.4".to_string(),
            user_agent: "test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        }))
        .layer(Extension(auth));
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/v1/sandboxes/{SANDBOX}/runtime-environment"))
        .body(axum::body::Body::empty())
        .expect("request");
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body");
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn session(role: Role) -> AuthContext {
    AuthContext::new_persisted_session(user(), role, 9)
}

fn key(permissions: &[Permission]) -> AuthContext {
    AuthContext::new_api_key(
        user(),
        None,
        Some(permissions.to_vec()),
        "workspaces".to_string(),
        1,
    )
}

#[tokio::test]
async fn a_user_who_works_in_the_project_gets_the_variables_without_secret_access() {
    let (status, body) = ask(session(Role::User), WORKS).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let narrow = [
        Permission::SandboxesExec,
        Permission::SandboxesRuntimeEnvironment,
    ];
    let (status, body) = ask(key(&narrow), WORKS).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// Reading a project is enough to own a sandbox attached to it.
#[tokio::test]
async fn a_role_that_only_reads_the_project_gets_no_credentials_of_it() {
    let (status, body) = ask(session(Role::User), READS).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["required_permission"], "sandboxes:runtime_environment");
}

#[tokio::test]
async fn a_key_that_only_runs_commands_is_told_both_permissions_that_would_do() {
    let (status, body) = ask(key(&[Permission::SandboxesExec]), WORKS).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["required_permission"], "sandboxes:runtime_environment");
    let detail = body["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("sandboxes:runtime_environment"), "{detail}");
    // Clients written before the narrower permission look for this one.
    assert!(detail.contains("secrets:read"), "{detail}");
}

#[tokio::test]
async fn a_key_with_secret_access_keeps_working() {
    let (status, body) = ask(
        key(&[Permission::SandboxesExec, Permission::SecretsRead]),
        WORKS,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}
