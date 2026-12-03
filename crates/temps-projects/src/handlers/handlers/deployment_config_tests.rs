// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `PATCH /projects/{project_id}/deployment-config` through the router, for the
//! status codes a health check accepts: guards, validation, what is stored and
//! the audit record.

use super::*;
use crate::services::project::tests::{create_test_services, MockJobQueue};
use axum::{
    body::Body,
    http::{HeaderMap, Request},
    routing::patch,
    Router,
};
use sea_orm::{ActiveModelTrait, DatabaseBackend, EntityTrait, MockDatabase, Set};
use std::sync::Mutex;
use temps_auth::{AuthContext, Role};
use temps_core::{async_trait::async_trait, AuditLogger, AuditOperation};
use temps_entities::{preset::Preset, projects, users};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};
use tower::ServiceExt;

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, serde_json::Value)>>);

#[async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let body = serde_json::from_str(&operation.serialize()?).expect("audit body is JSON");
        self.0
            .lock()
            .unwrap()
            .push((operation.operation_type(), body));
        Ok(())
    }
}

/// What a deletion would use; nothing here reaches it.
struct Unused;

#[async_trait]
impl temps_core::DeploymentCanceller for Unused {
    async fn cancel_all_project_deployments(
        &self,
        _project_id: i32,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        unreachable!()
    }
    async fn cancel_all_environment_deployments(
        &self,
        _environment_id: i32,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        unreachable!()
    }
}

#[async_trait]
impl temps_core::DeploymentContainerCleaner for Unused {
    async fn cleanup_project_containers(
        &self,
        _project_id: i32,
    ) -> Result<u64, temps_core::ContainerCleanupError> {
        unreachable!()
    }
    async fn cleanup_environment_containers(
        &self,
        _project_id: i32,
        _environment_id: i32,
    ) -> Result<u64, temps_core::ContainerCleanupError> {
        unreachable!()
    }
}

#[async_trait]
impl temps_core::ProjectArchiveCleaner for Unused {
    async fn cleanup_project_archives(
        &self,
        _project_id: i32,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        unreachable!()
    }
}

#[async_trait]
impl temps_core::ProjectImageCleaner for Unused {
    async fn plan_project_image_cleanup(
        &self,
        _project_id: i32,
    ) -> Result<temps_core::ProjectImagePlan, temps_core::ProjectImageCleanupError> {
        unreachable!()
    }
    async fn remove_project_images(
        &self,
        _plan: &temps_core::ProjectImagePlan,
    ) -> temps_core::ProjectImageCleanupReport {
        unreachable!()
    }
}

#[async_trait]
impl temps_core::SensitiveActionAuthorizer for Unused {
    async fn authorize(
        &self,
        _action: &temps_core::SensitiveAction,
        _principal: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        unreachable!()
    }
}

/// A team member who can only look at the project.
struct Viewer;

#[async_trait]
impl temps_core::ProjectAccessChecker for Viewer {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(false)
    }
    async fn effective_project_permissions(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Some(vec!["projects:read".to_string()]))
    }
}

async fn app(
    db: Arc<temps_database::DbConnection>,
    audit: Arc<RecordingAudit>,
    project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
) -> Router {
    let config_service = Arc::new(temps_config::ConfigService::new(
        Arc::new(
            temps_config::ServerConfig::new(
                "127.0.0.1:3000".to_string(),
                "postgresql://test".to_string(),
                None,
                None,
            )
            .unwrap(),
        ),
        db.clone(),
    ));
    let encryption = Arc::new(
        temps_core::EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap(),
    );
    // A client that is configured and never connects.
    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults()
            .or_else(|_| bollard::Docker::connect_with_http_defaults())
            .unwrap(),
    );
    let state = Arc::new(AppState {
        project_service: Arc::new(
            create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await,
        ),
        external_service_manager: Arc::new(temps_providers::ExternalServiceManager::new(
            db.clone(),
            encryption,
            docker,
            Arc::new(temps_providers::DnsRegistry::new(db.clone())),
        )),
        deployment_canceller: Arc::new(Unused),
        deployment_container_cleaner: Arc::new(Unused),
        custom_domain_service: Arc::new(crate::services::custom_domains::CustomDomainService::new(
            db,
        )),
        audit_service: audit,
        template_service: Arc::new(temps_presets::templates::TemplateService::new(None).unwrap()),
        config_service,
        public_hostname_resolver: Arc::new(temps_core::StandardHostnameResolver),
        project_archive_cleaner: Arc::new(Unused),
        project_image_cleaner: Arc::new(Unused),
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        project_access_checker,
        sensitive_action_authorizer: Arc::new(Unused),
        project_deletion_hooks: Arc::new(temps_core::ProjectDeletionHooks::new()),
    });
    Router::new()
        .route(
            "/projects/{project_id}/deployment-config",
            patch(update_project_deployment_config),
        )
        .with_state(state)
}

fn user() -> users::Model {
    let now = chrono::Utc::now();
    users::Model {
        id: 3,
        name: "Test user".into(),
        email: "user@example.test".into(),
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

async fn patch_health(
    app: Router,
    project_id: i32,
    health: serde_json::Value,
    auth: Option<AuthContext>,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let mut request = Request::builder()
        .method("PATCH")
        .uri(format!("/projects/{project_id}/deployment-config"))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "health": health }).to_string(),
        ))
        .unwrap();
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "198.51.100.7".to_string(),
        user_agent: "health-test".to_string(),
        headers: Default::default(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://temps.example.test".to_string(),
        scheme: "https".to_string(),
        host: "temps.example.test".to_string(),
        is_secure: true,
    });
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, headers, body)
}

fn is_problem(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/problem+json"))
}

#[tokio::test]
async fn health_status_codes_need_write_access_to_that_project() {
    let audit = Arc::new(RecordingAudit::default());
    let scoped = AuthContext::new_api_key(user(), Some(Role::User), None, "key".to_string(), 1)
        .with_api_key_scope(Some(temps_auth::context::ApiKeyScope {
            project_id: 8,
            environment_id: None,
        }));
    let checker = || Arc::new(Viewer) as Arc<dyn temps_core::ProjectAccessChecker>;
    for (auth, checker, expected) in [
        (None, None, StatusCode::UNAUTHORIZED),
        (
            Some(AuthContext::new_session(user(), Role::Reader)),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            Some(AuthContext::new_session(user(), Role::User)),
            Some(checker()),
            StatusCode::FORBIDDEN,
        ),
        (Some(scoped), None, StatusCode::FORBIDDEN),
    ] {
        // Fails every query: the request is refused before anything is read.
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let (status, headers, body) = patch_health(
            app(db, audit.clone(), checker).await,
            7,
            serde_json::json!({ "accepted_statuses": ["2xx"] }),
            auth,
        )
        .await;
        assert_eq!(status, expected, "{body}");
        if status == StatusCode::FORBIDDEN {
            assert!(is_problem(&headers));
        }
    }
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn health_status_codes_are_validated_stored_canonically_and_audited() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable, skipping deployment config test: {error:#}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error:#}"),
    };
    let project_id = projects::ActiveModel {
        name: Set("Shop".to_string()),
        slug: Set("shop".to_string()),
        repo_name: Set("shop".to_string()),
        repo_owner: Set("operator".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Nixpacks),
        ..Default::default()
    }
    .insert(test_db.connection())
    .await
    .unwrap()
    .id;
    let audit = Arc::new(RecordingAudit::default());
    let app = app(test_db.connection_arc(), audit.clone(), None).await;
    let writer = || Some(AuthContext::new_session(user(), Role::User));

    for (health, reason) in [
        (serde_json::json!({ "accepted_statuses": ["6xx"] }), "6xx"),
        (
            serde_json::json!({ "accepted_statuses": ["400-200"] }),
            "400-200",
        ),
        (
            serde_json::json!({ "status": 200, "accepted_statuses": ["2xx"] }),
            "not both",
        ),
        (serde_json::json!({ "status": 999 }), "100"),
    ] {
        let (status, headers, body) =
            patch_health(app.clone(), project_id, health.clone(), writer()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{health}: {body}");
        assert!(is_problem(&headers), "{health}");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains(reason), "{health}: {detail}");
    }
    assert!(audit.0.lock().unwrap().is_empty());

    let (status, _, body) = patch_health(
        app.clone(),
        project_id,
        serde_json::json!({ "path": "/ready", "accepted_statuses": ["2XX", 401] }),
        writer(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["deployment_config"]["health"]["accepted_statuses"],
        serde_json::json!(["2xx", "401"])
    );
    let stored = projects::Entity::find_by_id(project_id)
        .one(test_db.connection())
        .await
        .unwrap()
        .unwrap()
        .deployment_config
        .unwrap()
        .health
        .unwrap();
    assert_eq!(stored.accepted_statuses, ["2xx", "401"]);
    assert_eq!(stored.status, None);
    {
        let records = audit.0.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "DEPLOYMENT_CONFIG_UPDATED");
        assert_eq!(records[0].1["project_id"], project_id);
        assert_eq!(records[0].1["updated_fields"]["health"], "updated");
    }

    // One exact code is still one exact code, and neither is the default.
    for (health, code) in [
        (serde_json::json!({ "status": 204 }), Some(204)),
        (serde_json::json!({ "path": "/ready" }), None),
    ] {
        let (status, _, body) = patch_health(app.clone(), project_id, health, writer()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let health = &body["deployment_config"]["health"];
        assert_eq!(health.get("status").and_then(|s| s.as_u64()), code);
        assert!(health.get("accepted_statuses").is_none(), "{health}");
    }
}
