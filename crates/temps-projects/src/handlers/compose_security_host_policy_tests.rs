// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET` and `PUT /projects/{id}/compose-security` on a server with a host
//! policy file (ADR-135), driven through the router.

use super::AppState;
use crate::services::project::tests::{create_test_services, MockJobQueue};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use temps_auth::{AuthContext, Role};
use temps_core::{AuditLogger, AuditOperation, RequestMetadata};
use temps_entities::compose_security::{ComposeSecurityCheck, ComposeSecurityPolicy};
use temps_entities::compose_security_policies;
use temps_host_policy::{ComposePins, HostPolicy, LocalHostPolicy};
use tower::ServiceExt;

const URI: &str = "/projects/7/compose-security";

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<String>>);

#[temps_core::async_trait::async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(operation.operation_type());
        Ok(())
    }
}

/// Stands in for the deployment plugin: these routes never reach it.
struct NoDeployments;

#[temps_core::async_trait::async_trait]
impl temps_core::DeploymentCanceller for NoDeployments {
    async fn cancel_all_project_deployments(
        &self,
        _project_id: i32,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        Ok(0)
    }
    async fn cancel_all_environment_deployments(
        &self,
        _environment_id: i32,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        Ok(0)
    }
}

#[temps_core::async_trait::async_trait]
impl temps_core::DeploymentContainerCleaner for NoDeployments {
    async fn cleanup_project_containers(
        &self,
        _project_id: i32,
    ) -> Result<u64, temps_core::ContainerCleanupError> {
        Ok(0)
    }
    async fn cleanup_environment_containers(
        &self,
        _project_id: i32,
        _environment_id: i32,
    ) -> Result<u64, temps_core::ContainerCleanupError> {
        Ok(0)
    }
}

#[temps_core::async_trait::async_trait]
impl temps_core::ProjectArchiveCleaner for NoDeployments {
    async fn cleanup_project_archives(
        &self,
        _project_id: i32,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        Ok(0)
    }
}

#[temps_core::async_trait::async_trait]
impl temps_core::ProjectImageCleaner for NoDeployments {
    async fn plan_project_image_cleanup(
        &self,
        project_id: i32,
    ) -> Result<temps_core::ProjectImagePlan, temps_core::ProjectImageCleanupError> {
        Ok(temps_core::ProjectImagePlan {
            project_id,
            ..Default::default()
        })
    }
    async fn remove_project_images(
        &self,
        _plan: &temps_core::ProjectImagePlan,
    ) -> temps_core::ProjectImageCleanupReport {
        temps_core::ProjectImageCleanupReport::default()
    }
}

struct AllowSensitiveActions;

#[temps_core::async_trait::async_trait]
impl temps_core::SensitiveActionAuthorizer for AllowSensitiveActions {
    async fn authorize(
        &self,
        _action: &temps_core::SensitiveAction,
        _principal: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        Ok(temps_core::SensitiveActionDecision::Allow)
    }
}

struct Harness {
    router: Router,
    audit: Arc<RecordingAudit>,
    db: Arc<temps_database::DbConnection>,
}

async fn harness(db: MockDatabase, host_policy: LocalHostPolicy) -> Harness {
    let db = Arc::new(db.into_connection());
    let project_service = Arc::new(
        create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
            .await
            .with_host_policy(host_policy),
    );
    let audit = Arc::new(RecordingAudit::default());
    let deployments = Arc::new(NoDeployments);
    let state = Arc::new(AppState {
        external_service_manager: project_service.external_service_manager.clone(),
        config_service: project_service.config_service.clone(),
        project_service,
        deployment_canceller: deployments.clone(),
        deployment_container_cleaner: deployments.clone(),
        custom_domain_service: Arc::new(crate::services::CustomDomainService::new(db.clone())),
        audit_service: audit.clone(),
        template_service: Arc::new(
            temps_presets::templates::TemplateService::new(None)
                .expect("bundled templates must load"),
        ),
        public_hostname_resolver: Arc::new(temps_core::StandardHostnameResolver),
        project_archive_cleaner: deployments.clone(),
        project_image_cleaner: deployments,
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        project_access_checker: None,
        sensitive_action_authorizer: Arc::new(AllowSensitiveActions),
        project_deletion_hooks: Arc::new(temps_core::ProjectDeletionHooks::new()),
    });
    Harness {
        router: super::configure_routes().with_state(state),
        audit,
        db,
    }
}

fn user() -> temps_entities::users::Model {
    temps_entities::users::Model {
        id: 1,
        name: "Test admin".into(),
        email: "admin@example.test".into(),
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

fn admin() -> AuthContext {
    AuthContext::new_session(user(), Role::Admin)
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "198.51.100.7".to_string(),
        user_agent: "compose-security-test".to_string(),
        headers: Default::default(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://temps.example.test".to_string(),
        scheme: "https".to_string(),
        host: "temps.example.test".to_string(),
        is_secure: true,
    }
}

async fn send(
    router: Router,
    method: &str,
    body: Option<serde_json::Value>,
    auth: Option<AuthContext>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder().method(method).uri(URI);
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let mut request = request
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .expect("request");
    request.extensions_mut().insert(metadata());
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = router.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

fn compose_project() -> BTreeMap<&'static str, Value> {
    BTreeMap::from([("id", 7.into()), ("preset", "docker-compose".into())])
}

fn stored(checks: &[ComposeSecurityCheck]) -> compose_security_policies::Model {
    compose_security_policies::Model {
        project_id: 7,
        policy: ComposeSecurityPolicy {
            disabled_checks: checks.iter().copied().collect(),
        },
        accepted_by: 1,
        updated_at: chrono::Utc::now(),
    }
}

fn empty_db() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

/// A Compose project with nothing stored, for one `PUT`.
fn unsaved_project() -> MockDatabase {
    empty_db()
        .append_query_results([[compose_project()]])
        .append_query_results([Vec::<compose_security_policies::Model>::new()])
}

fn pinning(checks: &[ComposeSecurityCheck]) -> LocalHostPolicy {
    LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
        [],
        ComposePins::Checks(checks.iter().copied().collect()),
    )))
}

fn disable_privileged() -> serde_json::Value {
    serde_json::json!({
        "policy": {"disabled_checks": ["privileged"]},
        "expected_policy": {"disabled_checks": []},
        "acknowledge_risks": true
    })
}

#[tokio::test]
async fn both_routes_require_authentication() {
    for (method, body) in [("GET", None), ("PUT", Some(disable_privileged()))] {
        let h = harness(empty_db(), LocalHostPolicy::unrestricted()).await;
        assert_eq!(
            send(h.router, method, body, None).await.0,
            StatusCode::UNAUTHORIZED,
            "{method}"
        );
    }
}

#[tokio::test]
async fn a_non_administrator_cannot_store_an_exception() {
    let h = harness(empty_db(), LocalHostPolicy::unrestricted()).await;
    let (status, _) = send(
        h.router,
        "PUT",
        Some(disable_privileged()),
        Some(AuthContext::new_session(user(), Role::User)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(h.audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_administrator_stores_an_exception_when_no_host_policy_pins_it() {
    let db = unsaved_project()
        .append_exec_results([
            MockExecResult {
                last_insert_id: 7,
                rows_affected: 1,
            },
            MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            },
        ])
        // The legacy-migration notice read after the save.
        .append_query_results([Vec::<
            temps_entities::compose_security_legacy_migrations::Model,
        >::new()]);
    let h = harness(db, LocalHostPolicy::unrestricted()).await;
    let (status, body) = send(h.router, "PUT", Some(disable_privileged()), Some(admin())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["policy"]["disabled_checks"],
        serde_json::json!(["privileged"])
    );
    assert_eq!(body["host_pinned_checks"], serde_json::json!([]));
    assert_eq!(body["inactive_exceptions"], serde_json::json!([]));
    assert!(body["host_policy_notice"].is_null());
    assert_eq!(
        *h.audit.0.lock().unwrap(),
        vec!["project.compose_security.updated".to_string()]
    );
}

#[tokio::test]
async fn an_exception_the_host_policy_pins_is_a_400_naming_the_check() {
    let h = harness(
        unsaved_project(),
        pinning(&[ComposeSecurityCheck::Privileged]),
    )
    .await;
    let (status, body) = send(h.router, "PUT", Some(disable_privileged()), Some(admin())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "host_policy_compose_check_pinned");
    assert_eq!(body["checks"], serde_json::json!(["privileged"]));
    assert_eq!(body["node"], "control-plane");
    let detail = body["detail"].as_str().unwrap();
    assert!(detail.contains("`privileged`"), "{detail}");
    assert!(detail.contains("host policy"), "{detail}");
    // Nothing was stored and nothing was audited as a change.
    assert!(h.audit.0.lock().unwrap().is_empty());
    let log = format!(
        "{:?}",
        Arc::try_unwrap(h.db)
            .unwrap_or_else(|_| panic!("the router held the last other reference"))
            .into_transaction_log()
    );
    assert!(!log.contains("INSERT"), "{log}");
}

#[tokio::test]
async fn the_settings_report_pinned_checks_and_stored_exceptions_that_stopped_applying() {
    let db = empty_db()
        .append_query_results([[compose_project()]])
        .append_query_results([[stored(&[
            ComposeSecurityCheck::Privileged,
            ComposeSecurityCheck::Extends,
        ])]])
        .append_query_results([Vec::<
            temps_entities::compose_security_legacy_migrations::Model,
        >::new()]);
    let h = harness(
        db,
        pinning(&[
            ComposeSecurityCheck::Privileged,
            ComposeSecurityCheck::DockerSocket,
        ]),
    )
    .await;
    let (status, body) = send(h.router, "GET", None, Some(admin())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The stored row is reported as it is: the file never rewrites it.
    assert_eq!(
        body["policy"]["disabled_checks"].as_array().map(Vec::len),
        Some(2)
    );
    let pinned: Vec<&str> = body["host_pinned_checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // The two the file lists, and the other ways to write the same thing.
    assert_eq!(
        pinned,
        [
            "privileged",
            "docker_socket",
            "provider",
            "volume_drivers",
            "volume_options",
            "volumes_from",
            "build_privileged",
            "build_entitlements",
        ]
    );
    assert_eq!(
        body["inactive_exceptions"],
        serde_json::json!(["privileged"])
    );
    let notice = body["host_policy_notice"].as_str().unwrap();
    assert!(notice.contains("control-plane"), "{notice}");
}
