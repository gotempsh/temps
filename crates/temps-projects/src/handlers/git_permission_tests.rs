// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Both routes that save a project's repository, called through the router: a
//! key without the Git permissions cannot move a connected project.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use sea_orm::{DatabaseBackend, IntoMockRow, MockDatabase, Value};
use serde_json::json;
use temps_auth::{AuthContext, Permission};
use temps_core::RequestMetadata;
use tower::ServiceExt;

use super::{configure_routes, AppState};
use crate::services::project::tests::{
    create_test_services, project_for_hosting_lock_test, MockJobQueue,
};

const PROJECT: i32 = 10;
const CONNECTION: i32 = 5;

struct Unused;

type Failure = Box<dyn std::error::Error + Send + Sync>;

#[async_trait::async_trait]
impl temps_core::DeploymentCanceller for Unused {
    async fn cancel_all_project_deployments(&self, _: i32) -> Result<u64, Failure> {
        unreachable!("a save cancels nothing")
    }
    async fn cancel_all_environment_deployments(&self, _: i32) -> Result<u64, Failure> {
        unreachable!("a save cancels nothing")
    }
}

#[async_trait::async_trait]
impl temps_core::DeploymentContainerCleaner for Unused {
    async fn cleanup_project_containers(
        &self,
        _: i32,
    ) -> Result<u64, temps_core::ContainerCleanupError> {
        unreachable!("a save removes no container")
    }
    async fn cleanup_environment_containers(
        &self,
        _: i32,
        _: i32,
    ) -> Result<u64, temps_core::ContainerCleanupError> {
        unreachable!("a save removes no container")
    }
}

#[async_trait::async_trait]
impl temps_core::ProjectArchiveCleaner for Unused {
    async fn cleanup_project_archives(&self, _: i32) -> Result<u64, Failure> {
        unreachable!("a save removes no archive")
    }
}

#[async_trait::async_trait]
impl temps_core::ProjectImageCleaner for Unused {
    async fn plan_project_image_cleanup(
        &self,
        _: i32,
    ) -> Result<temps_core::ProjectImagePlan, temps_core::ProjectImageCleanupError> {
        unreachable!("a save removes no image")
    }
    async fn remove_project_images(
        &self,
        _: &temps_core::ProjectImagePlan,
    ) -> temps_core::ProjectImageCleanupReport {
        unreachable!("a save removes no image")
    }
}

struct AllowSensitiveActions;

#[async_trait::async_trait]
impl temps_core::SensitiveActionAuthorizer for AllowSensitiveActions {
    async fn authorize(
        &self,
        _: &temps_core::SensitiveAction,
        _: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        Ok(temps_core::SensitiveActionDecision::Allow)
    }
}

/// The routes over a database that answers `reads` reads of one connected
/// project, `owner/repo`, and fails every query after them.
async fn routes(reads: usize) -> axum::Router {
    let mut project = project_for_hosting_lock_test("example");
    project.git_provider_connection_id = Some(CONNECTION);
    let mut row: BTreeMap<String, Value> =
        project.into_mock_row().into_column_value_tuples().collect();
    row.insert(
        "git_provider_type".to_string(),
        Value::from("github".to_string()),
    );
    row.insert("is_plugin".to_string(), Value::from(false));
    let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
    for _ in 0..reads {
        mock = mock.append_query_results([vec![row.clone()]]);
    }
    let db = Arc::new(mock.into_connection());
    let projects = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let state = AppState {
        external_service_manager: projects.external_service_manager.clone(),
        config_service: projects.config_service.clone(),
        project_service: Arc::new(projects),
        deployment_canceller: Arc::new(Unused),
        deployment_container_cleaner: Arc::new(Unused),
        custom_domain_service: Arc::new(crate::services::CustomDomainService::new(db)),
        audit_service: Arc::new(temps_core::NoopAuditLogger),
        template_service: Arc::new(
            temps_presets::templates::TemplateService::new(None).expect("bundled templates"),
        ),
        public_hostname_resolver: Arc::new(temps_core::StandardHostnameResolver),
        project_archive_cleaner: Arc::new(Unused),
        project_image_cleaner: Arc::new(Unused),
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        project_access_checker: None,
        sensitive_action_authorizer: Arc::new(AllowSensitiveActions),
        approval_gate: temps_auth::ApprovalGate::new(
            Arc::new(AllowSensitiveActions),
            Arc::new(temps_core::NoChangeApprovals),
            Arc::new(temps_core::NoopAuditLogger),
        ),
        project_deletion_hooks: Arc::new(temps_core::ProjectDeletionHooks::new()),
    };
    configure_routes().with_state(Arc::new(state))
}

async fn save(
    reads: usize,
    method: &str,
    path: &str,
    body: &serde_json::Value,
    permissions: Vec<Permission>,
) -> StatusCode {
    let now = chrono::Utc::now();
    let user = temps_entities::users::Model {
        id: 7,
        name: "Test User".to_string(),
        email: "user@example.com".to_string(),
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
    };
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "git-permission-test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://cp.example.test".to_string(),
        scheme: "https".to_string(),
        host: "cp.example.test".to_string(),
        is_secure: true,
    });
    request.extensions_mut().insert(AuthContext::new_api_key(
        user,
        None,
        Some(permissions),
        "ci".to_string(),
        3,
    ));
    routes(reads).await.oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn a_key_without_the_git_permissions_cannot_move_a_connected_project() {
    let settings = format!("/projects/{PROJECT}/settings");
    let update = format!("/projects/{PROJECT}");
    let updated = |repo: &str| {
        json!({
            "name": "My project", "repo_owner": "owner", "repo_name": repo,
            "directory": "/", "main_branch": "main", "preset": "nixpacks",
            "storage_service_ids": [],
        })
    };
    let all = [
        Permission::ProjectsWrite,
        Permission::GitConnectionsRead,
        Permission::GitRepositoriesRead,
    ];
    for (method, path, moved, unmoved) in [
        (
            "POST",
            &settings,
            json!({"repo_name": "other-repository"}),
            json!({"repo_name": "repo"}),
        ),
        (
            "POST",
            &settings,
            json!({"git_provider_connection_id": 9}),
            json!({"git_provider_connection_id": CONNECTION}),
        ),
        ("PUT", &update, updated("other-repository"), updated("repo")),
    ] {
        // Either permission missing is enough, and the one read is the
        // comparison: nothing else reached the database.
        for missing in [1, 2] {
            let mut some = all.to_vec();
            some.remove(missing);
            assert_eq!(
                save(1, method, path, &moved, some).await,
                StatusCode::FORBIDDEN,
                "{method} {path} {moved}"
            );
        }
        // These go past the check, and stop where the database does.
        assert_eq!(
            save(0, method, path, &moved, all.to_vec()).await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{method} {path} {moved}"
        );
        assert_eq!(
            save(1, method, path, &unmoved, vec![Permission::ProjectsWrite]).await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{method} {path} {unmoved}"
        );
    }
}
