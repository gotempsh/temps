// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use async_trait::async_trait;
use sea_orm::{ActiveModelTrait, Set};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};
use temps_authz::context::AuthContext;
use temps_authz::permissions::{Permission, Role};
use temps_config::ConfigService;
use temps_core::{NoopTelemetryReporter, ProjectAccessChecker, TelemetryReporter};
use temps_entities::{
    deployment_tokens::DeploymentTokenPermission, environments, projects,
    upstream_config::UpstreamList, users,
};
use temps_test_utils::TestDatabase;

/// Mock team-based project access checker: allows only the projects
/// listed in `allowed`, mirroring the plugin `TeamProjectAccessChecker`
/// registers when EE Teams is installed.
#[derive(Clone)]
struct MockProjectAccessChecker {
    allowed: Vec<i32>,
    effective_permissions: Option<Vec<String>>,
}

#[async_trait]
impl ProjectAccessChecker for MockProjectAccessChecker {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.allowed.contains(&project_id))
    }

    async fn effective_project_permissions(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        if self.allowed.contains(&project_id) {
            Ok(self.effective_permissions.clone())
        } else {
            Ok(Some(Vec::new()))
        }
    }
}

/// Records calls to the batch authorization surface so the bulk-health
/// regression tests fail if the route regresses to one check per project.
struct BatchProjectAccessChecker {
    permissions: BTreeMap<i32, Option<Vec<String>>>,
    coarse_access: BTreeMap<i32, bool>,
    fail_permissions: bool,
    fail_coarse_access: bool,
    permission_calls: AtomicUsize,
    coarse_calls: AtomicUsize,
    permission_requests: Mutex<Vec<Vec<i32>>>,
    coarse_requests: Mutex<Vec<Vec<i32>>>,
}

impl BatchProjectAccessChecker {
    fn new(
        permissions: BTreeMap<i32, Option<Vec<String>>>,
        coarse_access: BTreeMap<i32, bool>,
    ) -> Self {
        Self {
            permissions,
            coarse_access,
            fail_permissions: false,
            fail_coarse_access: false,
            permission_calls: AtomicUsize::new(0),
            coarse_calls: AtomicUsize::new(0),
            permission_requests: Mutex::new(Vec::new()),
            coarse_requests: Mutex::new(Vec::new()),
        }
    }

    fn failing_permissions() -> Self {
        let mut checker = Self::new(BTreeMap::new(), BTreeMap::new());
        checker.fail_permissions = true;
        checker
    }
}

#[async_trait]
impl ProjectAccessChecker for BatchProjectAccessChecker {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self
            .coarse_access
            .get(&project_id)
            .copied()
            .unwrap_or(false))
    }

    async fn user_can_access_projects(
        &self,
        _user_id: i32,
        project_ids: &[i32],
    ) -> Result<BTreeMap<i32, bool>, Box<dyn std::error::Error + Send + Sync>> {
        self.coarse_calls.fetch_add(1, Ordering::SeqCst);
        self.coarse_requests
            .lock()
            .expect("record coarse batch request")
            .push(project_ids.to_vec());
        if self.fail_coarse_access {
            return Err("coarse project access unavailable".into());
        }
        Ok(project_ids
            .iter()
            .filter_map(|project_id| {
                self.coarse_access
                    .get(project_id)
                    .copied()
                    .map(|allowed| (*project_id, allowed))
            })
            .collect())
    }

    async fn effective_project_permissions_batch(
        &self,
        _user_id: i32,
        project_ids: &[i32],
    ) -> Result<BTreeMap<i32, Option<Vec<String>>>, Box<dyn std::error::Error + Send + Sync>> {
        self.permission_calls.fetch_add(1, Ordering::SeqCst);
        self.permission_requests
            .lock()
            .expect("record permission batch request")
            .push(project_ids.to_vec());
        if self.fail_permissions {
            return Err("project permission resolution unavailable".into());
        }
        Ok(project_ids
            .iter()
            .filter_map(|project_id| {
                self.permissions
                    .get(project_id)
                    .cloned()
                    .map(|permissions| (*project_id, permissions))
            })
            .collect())
    }
}

struct TestAppState {
    status_page_service: StatusPageService,
    public_status_page_service: PublicStatusPageService,
    status_page_domain_service: StatusPageDomainService,
    telemetry: Arc<dyn TelemetryReporter>,
    audit_service: Arc<dyn AuditLogger>,
    project_access_checker: Option<Arc<dyn ProjectAccessChecker>>,
}

impl StatusPageAppState for TestAppState {
    fn status_page_service(&self) -> &StatusPageService {
        &self.status_page_service
    }

    fn public_status_page_service(&self) -> &PublicStatusPageService {
        &self.public_status_page_service
    }

    fn status_page_domain_service(&self) -> &StatusPageDomainService {
        &self.status_page_domain_service
    }

    fn telemetry(&self) -> &Arc<dyn TelemetryReporter> {
        &self.telemetry
    }

    fn audit_service(&self) -> &Arc<dyn AuditLogger> {
        &self.audit_service
    }

    fn project_access_checker(&self) -> Option<Arc<dyn ProjectAccessChecker>> {
        self.project_access_checker.clone()
    }
}

#[derive(Default)]
struct NoopAuditLogger;

#[async_trait]
impl AuditLogger for NoopAuditLogger {
    async fn create_audit_log(
        &self,
        _operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

struct FailingAuditLogger {
    attempts: Arc<AtomicUsize>,
}

#[async_trait]
impl AuditLogger for FailingAuditLogger {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        Err(temps_core::AuditError::write(
            operation.operation_type(),
            "simulated audit persistence failure",
        ))
    }
}

fn test_request_metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "192.0.2.25".to_string(),
        user_agent: "status-page-route-test".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

fn test_user() -> users::Model {
    let now = chrono::Utc::now();
    users::Model {
        id: 1,
        name: "Test User".to_string(),
        email: "test@example.com".to_string(),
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

/// A non-admin caller holding exactly `StatusPageDelete` -- lets the
/// delete-monitor guard test exercise `project_access_guard!` in
/// isolation, since `Role::User` doesn't hold `StatusPageDelete` (would
/// be rejected earlier by `permission_guard!`) and `Role::Admin` would
/// bypass `project_access_guard!` entirely.
fn status_page_delete_api_key_auth() -> AuthContext {
    AuthContext::new_api_key(
        test_user(),
        None,
        Some(vec![Permission::StatusPageDelete]),
        "status-page-delete-key".to_string(),
        1,
    )
}

fn create_mock_config_service(db: &Arc<sea_orm::DatabaseConnection>) -> Arc<ConfigService> {
    use temps_config::ServerConfig;
    let config = ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgres://test:test@localhost/test".to_string(),
        None,
        None,
    )
    .expect("Failed to create test config");
    Arc::new(ConfigService::new(Arc::new(config), db.clone()))
}

async fn create_test_project(db: &Arc<sea_orm::DatabaseConnection>) -> projects::Model {
    let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let slug = format!("test-project-{}", nanos);
    let project = projects::ActiveModel {
        name: Set("Test Project".to_string()),
        slug: Set(slug.clone()),
        directory: Set(slug),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::Nixpacks),
        repo_name: Set("test-repo".to_string()),
        repo_owner: Set("test-owner".to_string()),
        ..Default::default()
    };
    project.insert(db.as_ref()).await.unwrap()
}

async fn create_test_environment(
    db: &Arc<sea_orm::DatabaseConnection>,
    project_id: i32,
) -> environments::Model {
    let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let subdomain = format!("test-env-{}", nanos);
    let slug = format!("test-env-{}", nanos);
    let env = environments::ActiveModel {
        project_id: Set(project_id),
        name: Set(slug.clone()),
        slug: Set(slug),
        subdomain: Set(subdomain.clone()),
        host: Set(format!("{}.local", subdomain)),
        upstreams: Set(UpstreamList::default()),
        ..Default::default()
    };
    env.insert(db.as_ref()).await.unwrap()
}

/// Live project + monitor + incident, wired to an `AppState` backed by
/// the checker `make_checker` builds from the real project id. Keeps the
/// `TestDatabase` alive for the fixture's lifetime -- dropping it early
/// would tear down the schema mid-test.
struct Fixture {
    _db: TestDatabase,
    app_state: Arc<TestAppState>,
    project_id: i32,
    environment_id: i32,
    monitor_id: i32,
    incident_id: i32,
}

async fn build_fixture(
    make_checker: impl FnOnce(i32) -> Option<Arc<dyn ProjectAccessChecker>>,
) -> Fixture {
    build_fixture_with_audit(make_checker, Arc::new(NoopAuditLogger)).await
}

/// [`build_fixture`], or `None` (with a message) when no container runtime
/// is available. Any other setup error, a failed migration included, fails
/// the test.
async fn try_build_fixture(
    test_name: &str,
    make_checker: impl FnOnce(i32) -> Option<Arc<dyn ProjectAccessChecker>>,
) -> Option<Fixture> {
    match TestDatabase::with_migrations().await {
        Ok(test_db) => Some(fixture_on(test_db, make_checker, Arc::new(NoopAuditLogger)).await),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping {test_name}: {error}");
            None
        }
        Err(error) => panic!("{test_name} database setup failed: {error}"),
    }
}

async fn build_fixture_with_audit(
    make_checker: impl FnOnce(i32) -> Option<Arc<dyn ProjectAccessChecker>>,
    audit_service: Arc<dyn AuditLogger>,
) -> Fixture {
    let test_db = TestDatabase::with_migrations().await.unwrap();
    fixture_on(test_db, make_checker, audit_service).await
}

async fn fixture_on(
    test_db: TestDatabase,
    make_checker: impl FnOnce(i32) -> Option<Arc<dyn ProjectAccessChecker>>,
    audit_service: Arc<dyn AuditLogger>,
) -> Fixture {
    let db = test_db.connection_arc();
    let config_service = create_mock_config_service(&db);
    let snapshot_cache = Arc::new(crate::services::StatusSnapshotCache::new(db.clone()));
    let public_status_page_service =
        PublicStatusPageService::new(db.clone(), config_service.clone(), snapshot_cache.clone());
    let status_page_domain_service = StatusPageDomainService::new(
        db.clone(),
        config_service.clone(),
        snapshot_cache,
        Arc::new(
            crate::services::public_pages::domains::test_support::FakeCertificates::new(db.clone()),
        ),
        Arc::new(
            crate::services::public_pages::domains::test_support::StubRouteTable {
                serving: Default::default(),
            },
        ),
    );
    let status_page_service = StatusPageService::new(db.clone(), config_service);

    let project = create_test_project(&db).await;
    let environment = create_test_environment(&db, project.id).await;

    let monitor = status_page_service
        .monitor_service()
        .create_monitor(
            project.id,
            CreateMonitorRequest {
                name: "Test Monitor".to_string(),
                monitor_type: "web".to_string(),
                environment_id: environment.id,
                check_interval_seconds: Some(60),
                check_path: None,
                accepted_statuses: None,
                failure_threshold: None,
            },
        )
        .await
        .unwrap();

    let incident = status_page_service
        .incident_service()
        .create_incident(
            project.id,
            CreateIncidentRequest {
                title: "Test Incident".to_string(),
                description: None,
                severity: "minor".to_string(),
                environment_id: Some(environment.id),
                monitor_id: Some(monitor.id),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let app_state = Arc::new(TestAppState {
        status_page_service,
        public_status_page_service,
        status_page_domain_service,
        telemetry: Arc::new(NoopTelemetryReporter),
        audit_service,
        project_access_checker: make_checker(project.id),
    });

    Fixture {
        _db: test_db,
        app_state,
        project_id: project.id,
        environment_id: environment.id,
        monitor_id: monitor.id,
        incident_id: incident.id,
    }
}

/// A checker that is registered but denies every project -- simulates a
/// user authenticated on the instance who is not a member of the team
/// that owns this monitor/incident's project.
fn denies_everything(_project_id: i32) -> Option<Arc<dyn ProjectAccessChecker>> {
    Some(Arc::new(MockProjectAccessChecker {
        allowed: vec![],
        effective_permissions: None,
    }))
}

/// A checker that grants access to exactly this fixture's project --
/// simulates a user who *is* a member of the owning team.
fn allows_this_project(project_id: i32) -> Option<Arc<dyn ProjectAccessChecker>> {
    Some(Arc::new(MockProjectAccessChecker {
        allowed: vec![project_id],
        effective_permissions: None,
    }))
}

/// Coarse project membership paired with the effective permissions of a
/// project viewer. This reproduces the bypass: the old
/// `permission_guard!` + `project_access_guard!` pair allowed the caller's
/// broad instance role to authorize mutations that the project role did
/// not grant.
fn viewer_for_this_project(project_id: i32) -> Option<Arc<dyn ProjectAccessChecker>> {
    Some(Arc::new(MockProjectAccessChecker {
        allowed: vec![project_id],
        effective_permissions: Some(vec![Permission::StatusPageRead.to_string()]),
    }))
}

/// Effective status-page permissions of a project admin, used to prove
/// that the permission-specific guard preserves the intended mutation
/// paths for sufficiently privileged project members.
fn status_page_admin_for_this_project(project_id: i32) -> Option<Arc<dyn ProjectAccessChecker>> {
    Some(Arc::new(MockProjectAccessChecker {
        allowed: vec![project_id],
        effective_permissions: Some(vec![
            Permission::StatusPageRead.to_string(),
            Permission::StatusPageWrite.to_string(),
            Permission::StatusPageCreate.to_string(),
            Permission::StatusPageDelete.to_string(),
        ]),
    }))
}

fn assert_project_permission_denied(problem: Problem, required_permission: &str) {
    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(
        problem.body.get("type").and_then(|value| value.as_str()),
        Some("https://temps.sh/probs/project-permission-denied")
    );
    assert_eq!(
        problem
            .body
            .get("required_permission")
            .and_then(|value| value.as_str()),
        Some(required_permission)
    );
}

/// Regression for the complete status-page mutation inventory. A caller
/// can be a coarse member of the project and hold broad instance-level
/// mutation permissions while their effective project role is read-only;
/// every status-page mutation must still be denied.
#[tokio::test]
async fn status_page_mutations_deny_effective_project_viewer() {
    let fx = build_fixture(viewer_for_this_project).await;

    let create_monitor_error = create_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.project_id),
        Json(CreateMonitorRequest {
            name: "Forbidden Monitor".to_string(),
            monitor_type: "web".to_string(),
            environment_id: fx.environment_id,
            check_interval_seconds: Some(60),
            check_path: None,
            accepted_statuses: None,
            failure_threshold: None,
        }),
    )
    .await
    .err()
    .expect("an effective project viewer must not create a monitor");
    assert_project_permission_denied(create_monitor_error, "status_page:create");

    let create_incident_error = create_incident(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.project_id),
        Json(CreateIncidentRequest {
            title: "Forbidden Incident".to_string(),
            description: None,
            severity: "minor".to_string(),
            environment_id: Some(fx.environment_id),
            monitor_id: Some(fx.monitor_id),
            ..Default::default()
        }),
    )
    .await
    .err()
    .expect("an effective project viewer must not create an incident");
    assert_project_permission_denied(create_incident_error, "status_page:create");

    let update_incident_error = update_incident_status(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.incident_id),
        Json(UpdateIncidentStatusRequest {
            status: "resolved".to_string(),
            message: "forbidden update".to_string(),
            is_public: false,
        }),
    )
    .await
    .err()
    .expect("an effective project viewer must not update an incident");
    assert_project_permission_denied(update_incident_error, "status_page:write");

    let update_monitor_error = update_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.monitor_id),
        Json(UpdateMonitorRequest {
            check_path: Some("/forbidden".to_string()),
            ..Default::default()
        }),
    )
    .await
    .err()
    .expect("an effective project viewer must not update a monitor");
    assert_project_permission_denied(update_monitor_error, "status_page:write");

    let delete_monitor_error = delete_monitor(
        RequireAuth(status_page_delete_api_key_auth()),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.monitor_id),
    )
    .await
    .err()
    .expect("an effective project viewer must not delete a monitor");
    assert_project_permission_denied(delete_monitor_error, "status_page:delete");
}

/// A project role containing the requested permissions continues to
/// create monitors/incidents, update incidents, and delete monitors.
#[tokio::test]
async fn status_page_mutations_allow_effective_project_admin() {
    let fx = build_fixture(status_page_admin_for_this_project).await;

    let deletable_monitor = fx
        .app_state
        .status_page_service()
        .monitor_service()
        .create_monitor(
            fx.project_id,
            CreateMonitorRequest {
                name: "Deletable Monitor".to_string(),
                monitor_type: "web".to_string(),
                environment_id: fx.environment_id,
                check_interval_seconds: Some(60),
                check_path: None,
                accepted_statuses: None,
                failure_threshold: None,
            },
        )
        .await
        .expect("fixture should create a monitor for the delete path");

    let create_monitor_result = create_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.project_id),
        Json(CreateMonitorRequest {
            name: "Allowed Monitor".to_string(),
            monitor_type: "web".to_string(),
            environment_id: fx.environment_id,
            check_interval_seconds: Some(60),
            check_path: None,
            accepted_statuses: None,
            failure_threshold: None,
        }),
    )
    .await;
    assert!(
        create_monitor_result.is_ok(),
        "a project admin should be able to create a monitor"
    );

    let create_incident_result = create_incident(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.project_id),
        Json(CreateIncidentRequest {
            title: "Allowed Incident".to_string(),
            description: None,
            severity: "minor".to_string(),
            environment_id: Some(fx.environment_id),
            monitor_id: Some(fx.monitor_id),
            ..Default::default()
        }),
    )
    .await;
    assert!(
        create_incident_result.is_ok(),
        "a project admin should be able to create an incident"
    );

    let update_incident_result = update_incident_status(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.incident_id),
        Json(UpdateIncidentStatusRequest {
            status: "resolved".to_string(),
            message: "authorized update".to_string(),
            is_public: false,
        }),
    )
    .await;
    assert!(
        update_incident_result.is_ok(),
        "a project admin should be able to update an incident"
    );

    let update_monitor_result = update_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.monitor_id),
        Json(UpdateMonitorRequest {
            check_path: Some("/ready".to_string()),
            ..Default::default()
        }),
    )
    .await;
    assert!(
        update_monitor_result.is_ok(),
        "a project admin should be able to update a monitor"
    );

    let delete_monitor_result = delete_monitor(
        RequireAuth(status_page_delete_api_key_auth()),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(deletable_monitor.id),
    )
    .await;
    assert!(
        delete_monitor_result.is_ok(),
        "a project admin should be able to delete a monitor"
    );
}

/// Keeps what it was asked to record.
#[derive(Default)]
struct RecordingAuditLogger(Mutex<Vec<serde_json::Value>>);

#[async_trait]
impl AuditLogger for RecordingAuditLogger {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let mut entry: serde_json::Value =
            serde_json::from_str(&operation.serialize()?).expect("audit JSON");
        entry["operation"] = operation.operation_type().into();
        self.0.lock().expect("audit entries").push(entry);
        Ok(())
    }
}

async fn patch_monitor(
    fx: &Fixture,
    auth: Option<AuthContext>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let app = axum::Router::new()
        .route(
            "/monitors/{monitor_id}",
            axum::routing::patch(update_monitor::<TestAppState>),
        )
        .layer(Extension(test_request_metadata()))
        .with_state(fx.app_state.clone());
    let mut request = axum::http::Request::builder()
        .method("PATCH")
        .uri(format!("/monitors/{}", fx.monitor_id))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .expect("request");
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

/// The whole contract of setting accepted statuses: who may, on whose
/// monitor, with what, and what is recorded.
#[tokio::test]
async fn accepted_statuses_are_authorized_validated_and_audited() {
    let body = serde_json::json!({"accepted_statuses": ["2xx", "401"]});
    let user = || AuthContext::new_session(test_user(), Role::User);

    let audit = Arc::new(RecordingAuditLogger::default());
    let fx = build_fixture_with_audit(status_page_admin_for_this_project, audit.clone()).await;
    let (status, _) = patch_monitor(&fx, None, body.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for invalid in [
        serde_json::json!({"accepted_statuses": ["teapot"]}),
        serde_json::json!({"accepted_statuses": ["700"]}),
        serde_json::json!({}),
    ] {
        let (status, problem) = patch_monitor(&fx, Some(user()), invalid.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("accepted_statuses")),
            "{problem}"
        );
    }
    assert!(audit.0.lock().expect("entries").is_empty());

    let (status, monitor) = patch_monitor(&fx, Some(user()), body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        monitor["accepted_statuses"],
        serde_json::json!(["2xx", "401"])
    );
    let (status, monitor) = patch_monitor(
        &fx,
        Some(user()),
        serde_json::json!({"accepted_statuses": []}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(monitor["accepted_statuses"], serde_json::json!([]));
    // An update of something else says nothing about the list.
    let (status, _) = patch_monitor(&fx, Some(user()), serde_json::json!({"name": "API"})).await;
    assert_eq!(status, StatusCode::OK);
    {
        let entries = audit.0.lock().expect("entries");
        assert_eq!(entries.len(), 3);
        for entry in entries.iter() {
            assert_eq!(entry["operation"], "STATUS_PAGE_MONITOR_UPDATED");
            assert_eq!(entry["project_id"], fx.project_id);
            assert_eq!(entry["resource_id"], fx.monitor_id);
        }
        assert_eq!(
            entries[0]["accepted_statuses"],
            serde_json::json!(["2xx", "401"])
        );
        assert_eq!(entries[1]["accepted_statuses"], serde_json::json!([]));
        assert!(entries[2].get("accepted_statuses").is_none());
    }

    // Read access to the project, or none, is not enough, and neither
    // changes anything.
    for make_checker in [viewer_for_this_project, denies_everything] {
        let audit = Arc::new(RecordingAuditLogger::default());
        let fx = build_fixture_with_audit(make_checker, audit.clone()).await;
        let (status, _) = patch_monitor(&fx, Some(user()), body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(audit.0.lock().expect("entries").is_empty());
        let monitor = fx
            .app_state
            .status_page_service()
            .monitor_service()
            .get_monitor(fx.monitor_id)
            .await
            .expect("monitor");
        assert!(monitor.accepted_statuses.is_empty());
    }
    // Nor is a role without status page writes, on any project.
    let fx = build_fixture(allows_this_project).await;
    let (status, _) = patch_monitor(
        &fx,
        Some(AuthContext::new_session(test_user(), Role::Reader)),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn status_page_mutations_succeed_when_audit_persistence_fails() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let audit_service: Arc<dyn AuditLogger> = Arc::new(FailingAuditLogger {
        attempts: attempts.clone(),
    });
    let fx = build_fixture_with_audit(status_page_admin_for_this_project, audit_service).await;

    let deletable_monitor = fx
        .app_state
        .status_page_service()
        .monitor_service()
        .create_monitor(
            fx.project_id,
            CreateMonitorRequest {
                name: "Audit failure delete target".to_string(),
                monitor_type: "web".to_string(),
                environment_id: fx.environment_id,
                check_interval_seconds: Some(60),
                check_path: None,
                accepted_statuses: None,
                failure_threshold: None,
            },
        )
        .await
        .expect("fixture should create delete target");

    let create_monitor_result = create_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.project_id),
        Json(CreateMonitorRequest {
            name: "Audit failure monitor".to_string(),
            monitor_type: "web".to_string(),
            environment_id: fx.environment_id,
            check_interval_seconds: Some(60),
            check_path: None,
            accepted_statuses: None,
            failure_threshold: None,
        }),
    )
    .await;
    assert!(create_monitor_result.is_ok());

    let create_incident_result = create_incident(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.project_id),
        Json(CreateIncidentRequest {
            title: "Audit failure incident".to_string(),
            description: None,
            severity: "minor".to_string(),
            environment_id: Some(fx.environment_id),
            monitor_id: Some(fx.monitor_id),
            ..Default::default()
        }),
    )
    .await;
    assert!(create_incident_result.is_ok());

    let update_result = update_incident_status(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.incident_id),
        Json(UpdateIncidentStatusRequest {
            status: "monitoring".to_string(),
            message: "audit logger unavailable".to_string(),
            is_public: false,
        }),
    )
    .await;
    assert!(update_result.is_ok());

    let update_monitor_result = update_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.monitor_id),
        Json(UpdateMonitorRequest {
            check_path: Some("/audit-unavailable".to_string()),
            ..Default::default()
        }),
    )
    .await;
    assert!(update_monitor_result.is_ok());

    let delete_result = delete_monitor(
        RequireAuth(status_page_delete_api_key_auth()),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(deletable_monitor.id),
    )
    .await;
    assert!(delete_result.is_ok());
    assert_eq!(attempts.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn delete_monitor_denies_missing_coarse_permission_before_id_lookup() {
    let fx = build_fixture(allows_this_project).await;

    let problem = delete_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(i32::MAX),
    )
    .await
    .err()
    .expect("user role lacks status-page delete permission");

    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(
        problem.body.get("type").and_then(|value| value.as_str()),
        Some("https://temps.sh/probs/insufficient-permissions")
    );
}

#[tokio::test]
async fn update_incident_denies_missing_coarse_permission_before_id_lookup() {
    let fx = build_fixture(allows_this_project).await;

    let problem = update_incident_status(
        RequireAuth(AuthContext::new_session(test_user(), Role::Reader)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(i32::MAX),
        Json(UpdateIncidentStatusRequest {
            status: "resolved".to_string(),
            message: "must not reach ownership lookup".to_string(),
            is_public: false,
        }),
    )
    .await
    .err()
    .expect("reader role lacks status-page write permission");

    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(
        problem.body.get("type").and_then(|value| value.as_str()),
        Some("https://temps.sh/probs/insufficient-permissions")
    );
}

/// Regression: before the fix, `get_monitor` never called
/// `project_access_guard!`, so any authenticated user with
/// `StatusPageRead` could read another team's monitor by id.
#[tokio::test]
async fn get_monitor_denies_user_without_project_access() {
    let fx = build_fixture(denies_everything).await;

    let rejection = get_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Path(fx.monitor_id),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_eq!(
        rejection,
        Some(StatusCode::FORBIDDEN),
        "a user without team access to the monitor's project must be denied"
    );
}

/// Sanity check for the happy path: a user whose team the checker grants
/// access to must still be able to read the monitor.
#[tokio::test]
async fn get_monitor_allows_user_with_project_access() {
    let fx = build_fixture(allows_this_project).await;

    let rejection = get_monitor(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Path(fx.monitor_id),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_ne!(
        rejection,
        Some(StatusCode::FORBIDDEN),
        "a user with team access to the monitor's project must not be denied"
    );
}

/// Regression: `delete_monitor` never called `project_access_guard!`.
/// Uses an API-key caller scoped to exactly `StatusPageDelete` so the
/// project-access check is exercised in isolation from both the
/// instance-wide permission gate and the admin bypass.
#[tokio::test]
async fn delete_monitor_denies_caller_without_project_access() {
    let fx = build_fixture(denies_everything).await;

    let rejection = delete_monitor(
        RequireAuth(status_page_delete_api_key_auth()),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.monitor_id),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_eq!(
        rejection,
        Some(StatusCode::FORBIDDEN),
        "a caller without team access to the monitor's project must be denied"
    );
}

/// Regression: `get_current_monitor_status` never called
/// `project_access_guard!`.
#[tokio::test]
async fn get_current_monitor_status_denies_user_without_project_access() {
    let fx = build_fixture(denies_everything).await;

    let rejection = get_current_monitor_status(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Path(fx.monitor_id),
        Query(CurrentStatusQuery {
            start_time: None,
            end_time: None,
        }),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_eq!(rejection, Some(StatusCode::FORBIDDEN));
}

/// Regression: `get_uptime_history` never called `project_access_guard!`.
#[tokio::test]
async fn get_uptime_history_denies_user_without_project_access() {
    let fx = build_fixture(denies_everything).await;

    let rejection = get_uptime_history(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Path(fx.monitor_id),
        Query(UptimeQuery {
            days: None,
            start_time: None,
            end_time: None,
        }),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_eq!(rejection, Some(StatusCode::FORBIDDEN));
}

/// Regression: `get_bucketed_status` never called `project_access_guard!`.
#[tokio::test]
async fn get_bucketed_status_denies_user_without_project_access() {
    let fx = build_fixture(denies_everything).await;

    let rejection = get_bucketed_status(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Path(fx.monitor_id),
        Query(BucketedQuery {
            interval: None,
            start_time: None,
            end_time: None,
        }),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_eq!(rejection, Some(StatusCode::FORBIDDEN));
}

/// Regression: before the fix, `get_incident` never called
/// `project_access_guard!`, so any authenticated user with
/// `StatusPageRead` could read another team's incident by id.
#[tokio::test]
async fn get_incident_denies_user_without_project_access() {
    let fx = build_fixture(denies_everything).await;

    let rejection = get_incident(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Path(fx.incident_id),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_eq!(
        rejection,
        Some(StatusCode::FORBIDDEN),
        "a user without team access to the incident's project must be denied"
    );
}

/// Regression: before the fix, `update_incident_status` never called
/// `project_access_guard!`, so any authenticated user with
/// `StatusPageWrite` could write a fabricated status onto another
/// team's incident.
#[tokio::test]
async fn update_incident_status_denies_user_without_project_access() {
    let fx = build_fixture(denies_everything).await;

    let rejection = update_incident_status(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Extension(test_request_metadata()),
        Path(fx.incident_id),
        Json(UpdateIncidentStatusRequest {
            status: "resolved".to_string(),
            message: "forged update".to_string(),
            is_public: false,
        }),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_eq!(
        rejection,
        Some(StatusCode::FORBIDDEN),
        "a user without team access to the incident's project must not be able to write to it"
    );
}

/// Regression: `get_incident_updates` never called `project_access_guard!`.
#[tokio::test]
async fn get_incident_updates_denies_user_without_project_access() {
    let fx = build_fixture(denies_everything).await;

    let rejection = get_incident_updates(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Path(fx.incident_id),
        Query(temps_core::PageQuery::default()),
    )
    .await
    .err()
    .map(|p| p.status_code);

    assert_eq!(rejection, Some(StatusCode::FORBIDDEN));
}

async fn send_as(
    fx: &Fixture,
    auth: AuthContext,
    method: &str,
    uri: String,
) -> (StatusCode, serde_json::Value) {
    send_with(fx, Some(auth), method, uri).await
}

/// Send a request through the router, as `auth` or without credentials.
async fn send_with(
    fx: &Fixture,
    auth: Option<AuthContext>,
    method: &str,
    uri: String,
) -> (StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(&uri)
        .body(axum::body::Body::empty())
        .expect("request");
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = create_router::<TestAppState>()
        .with_state(fx.app_state.clone())
        .oneshot(request)
        .await
        .expect("router is infallible");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    (status, body)
}

fn reader_key_scoped_to(project_id: i32, environment_id: Option<i32>) -> AuthContext {
    AuthContext::new_api_key(
        test_user(),
        Some(Role::Reader),
        None,
        "tkp_synthetic".to_string(),
        1,
    )
    .with_api_key_scope(Some(temps_authz::ApiKeyScope {
        project_id,
        environment_id,
    }))
}

/// #2489: a project key reads its own project's uptime monitors and
/// incidents, by project and by ID, and nothing of another project.
#[tokio::test]
async fn project_key_reads_only_its_own_projects_uptime_monitors() {
    let Some(fx) = try_build_fixture(
        "project_key_reads_only_its_own_projects_uptime_monitors",
        |_| None,
    )
    .await
    else {
        return;
    };
    let own = reader_key_scoped_to(fx.project_id, None);
    for uri in [
        format!("/projects/{}/status", fx.project_id),
        format!("/projects/{}/monitors", fx.project_id),
        format!("/projects/{}/incidents", fx.project_id),
        format!("/monitors/{}", fx.monitor_id),
        format!("/incidents/{}", fx.incident_id),
        format!("/incidents/{}/updates", fx.incident_id),
        format!("/projects/{}/incidents/bucketed", fx.project_id),
    ] {
        let (status, body) = send_as(&fx, own.clone(), "GET", uri.clone()).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    // The monitor history reads answer for the key's own monitor.
    for uri in [
        format!("/monitors/{}/current-status", fx.monitor_id),
        format!("/monitors/{}/uptime", fx.monitor_id),
        format!("/monitors/{}/bucketed", fx.monitor_id),
    ] {
        let (status, body) = send_as(&fx, own.clone(), "GET", uri.clone()).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body["monitor_id"], fx.monitor_id, "{uri}: {body}");
    }

    // The path names another project: the key scope refuses it.
    let other = reader_key_scoped_to(fx.project_id + 1000, None);
    let (status, body) = send_as(
        &fx,
        other.clone(),
        "GET",
        format!("/projects/{}/monitors", fx.project_id),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["type"], "https://temps.sh/probs/api-key-scope-denied");

    // By ID the path carries no project: the handler's guard refuses it.
    for uri in [
        format!("/monitors/{}", fx.monitor_id),
        format!("/monitors/{}/current-status", fx.monitor_id),
        format!("/incidents/{}", fx.incident_id),
        format!("/incidents/{}/updates", fx.incident_id),
    ] {
        let (status, body) = send_as(&fx, other.clone(), "GET", uri.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(
            body["type"], "https://temps.sh/probs/cross-project-access-denied",
            "{uri}"
        );
    }

    // Writes and environment keys stay outside the scope.
    let environment_key = reader_key_scoped_to(fx.project_id, Some(fx.environment_id));
    for (auth, method, uri) in [
        (own.clone(), "PATCH", format!("/monitors/{}", fx.monitor_id)),
        (
            own.clone(),
            "DELETE",
            format!("/monitors/{}", fx.monitor_id),
        ),
        (
            own,
            "POST",
            format!("/projects/{}/incidents", fx.project_id),
        ),
        (
            environment_key,
            "GET",
            format!("/projects/{}/monitors", fx.project_id),
        ),
    ] {
        let (status, body) = send_as(&fx, auth, method, uri.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(
            body["type"], "https://temps.sh/probs/api-key-scope-denied",
            "{method} {uri}"
        );
    }
}

/// Incident buckets answer once an incident in them is resolved: the
/// average resolution time is a NUMERIC in Postgres and was decoded as a
/// float, so any resolved incident turned the read into a 500.
#[tokio::test]
async fn incident_buckets_answer_with_a_resolved_incident() {
    let Some(fx) =
        try_build_fixture("incident_buckets_answer_with_a_resolved_incident", |_| None).await
    else {
        return;
    };
    fx.app_state
        .status_page_service
        .incident_service()
        .update_incident_status(
            fx.incident_id,
            UpdateIncidentStatusRequest {
                status: "resolved".to_string(),
                message: "Fixed".to_string(),
                is_public: false,
            },
        )
        .await
        .expect("resolve the incident");
    let (status, body) = send_as(
        &fx,
        reader_key_scoped_to(fx.project_id, None),
        "GET",
        format!("/projects/{}/incidents/bucketed", fx.project_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let buckets = body["buckets"].as_array().expect("a list of buckets");
    let resolved: Vec<&serde_json::Value> = buckets
        .iter()
        .filter(|bucket| bucket["resolved_incidents"] == 1)
        .collect();
    assert_eq!(resolved.len(), 1, "{body}");
    assert!(
        resolved[0]["avg_resolution_time_minutes"].is_f64(),
        "{body}"
    );
}

/// #2489: with a neighbour project in the same database, a project key's
/// lists, overview and incident buckets hold only its own project's
/// monitors and incidents, even filtered by the neighbour's environment,
/// and every by-ID read of the neighbour's monitor or incident is refused.
#[tokio::test]
async fn project_key_reads_nothing_of_a_neighbour_project() {
    let Some(fx) =
        try_build_fixture("project_key_reads_nothing_of_a_neighbour_project", |_| None).await
    else {
        return;
    };
    let db = fx._db.connection_arc();
    let service = &fx.app_state.status_page_service;
    let neighbour = create_test_project(&db).await;
    let neighbour_environment = create_test_environment(&db, neighbour.id).await;
    let neighbour_monitor = service
        .monitor_service()
        .create_monitor(
            neighbour.id,
            CreateMonitorRequest {
                name: "Neighbour Monitor".to_string(),
                monitor_type: "web".to_string(),
                environment_id: neighbour_environment.id,
                check_interval_seconds: Some(60),
                check_path: None,
                accepted_statuses: None,
                failure_threshold: None,
            },
        )
        .await
        .expect("create the neighbour's monitor");
    let mut neighbour_incidents = Vec::new();
    for severity in ["critical", "major"] {
        let incident = service
            .incident_service()
            .create_incident(
                neighbour.id,
                CreateIncidentRequest {
                    title: "Neighbour Incident".to_string(),
                    description: None,
                    severity: severity.to_string(),
                    environment_id: Some(neighbour_environment.id),
                    monitor_id: Some(neighbour_monitor.id),
                    ..Default::default()
                },
            )
            .await
            .expect("create the neighbour's incident");
        neighbour_incidents.push(incident.id);
    }
    let own = reader_key_scoped_to(fx.project_id, None);
    let ids = |list: &serde_json::Value, pick: &dyn Fn(&serde_json::Value) -> i64| {
        list.as_array()
            .expect("a list")
            .iter()
            .map(pick)
            .collect::<Vec<i64>>()
    };
    let incidents_in = |body: &serde_json::Value| -> i64 {
        body["buckets"]
            .as_array()
            .expect("a list of buckets")
            .iter()
            .filter_map(|bucket| bucket["total_incidents"].as_i64())
            .sum()
    };

    let (status, body) = send_as(
        &fx,
        own.clone(),
        "GET",
        format!("/projects/{}/monitors", fx.project_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        ids(&body, &|monitor| monitor["id"].as_i64().unwrap_or_default()),
        vec![i64::from(fx.monitor_id)],
        "{body}"
    );

    let (status, body) = send_as(
        &fx,
        own.clone(),
        "GET",
        format!("/projects/{}/status", fx.project_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        ids(&body["monitors"], &|status| status["monitor"]["id"]
            .as_i64()
            .unwrap_or_default()),
        vec![i64::from(fx.monitor_id)],
        "{body}"
    );
    assert_eq!(
        ids(&body["recent_incidents"], &|incident| incident["id"]
            .as_i64()
            .unwrap_or_default()),
        vec![i64::from(fx.incident_id)],
        "{body}"
    );
    // Only the neighbour has major or critical incidents.
    assert_eq!(body["status"], "degraded_performance", "{body}");

    let (status, body) = send_as(
        &fx,
        own.clone(),
        "GET",
        format!("/projects/{}/incidents", fx.project_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        ids(&body["incidents"], &|incident| incident["id"]
            .as_i64()
            .unwrap_or_default()),
        vec![i64::from(fx.incident_id)],
        "{body}"
    );
    assert_eq!(body["total"], 1, "{body}");

    let (status, body) = send_as(
        &fx,
        own.clone(),
        "GET",
        format!("/projects/{}/incidents/bucketed", fx.project_id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(incidents_in(&body), 1, "{body}");

    // Filtered by the neighbour's environment, the key's project has
    // nothing in it.
    let env = neighbour_environment.id;
    for uri in [
        format!("/projects/{}/monitors?environment_id={env}", fx.project_id),
        format!("/projects/{}/incidents?environment_id={env}", fx.project_id),
    ] {
        let (status, body) = send_as(&fx, own.clone(), "GET", uri.clone()).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let list = body.get("incidents").unwrap_or(&body);
        assert_eq!(list.as_array().map(Vec::len), Some(0), "{uri}: {body}");
    }
    let (status, body) = send_as(
        &fx,
        own.clone(),
        "GET",
        format!(
            "/projects/{}/incidents/bucketed?environment_id={env}",
            fx.project_id
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(incidents_in(&body), 0, "{body}");

    let monitor = neighbour_monitor.id;
    let mut by_id = vec![
        format!("/monitors/{monitor}"),
        format!("/monitors/{monitor}/current-status"),
        format!("/monitors/{monitor}/uptime"),
        format!("/monitors/{monitor}/bucketed"),
    ];
    for incident in &neighbour_incidents {
        by_id.push(format!("/incidents/{incident}"));
        by_id.push(format!("/incidents/{incident}/updates"));
    }
    for uri in by_id {
        let (status, body) = send_as(&fx, own.clone(), "GET", uri.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        assert_eq!(
            body["type"], "https://temps.sh/probs/cross-project-access-denied",
            "{uri}"
        );
    }
}

/// #2489: each of the ten status-page reads a project key may make answers
/// 401 with Problem Details without credentials, 403 to a key scoped to
/// another existing project, and 200 to a key scoped to the owning project.
/// None of them hides a foreign record behind a 404: routes that name the
/// project are refused by the key scope (`api-key-scope-denied`), and
/// routes by monitor or incident ID resolve the owning project and are
/// refused by its guard (`cross-project-access-denied`).
#[tokio::test]
async fn project_key_reads_answer_401_403_and_200_by_credential() {
    let Some(fx) = try_build_fixture(
        "project_key_reads_answer_401_403_and_200_by_credential",
        |_| None,
    )
    .await
    else {
        return;
    };
    let other_project = create_test_project(&fx._db.connection_arc()).await;
    let (project, monitor, incident) = (fx.project_id, fx.monitor_id, fx.incident_id);
    const SCOPE_DENIED: &str = "https://temps.sh/probs/api-key-scope-denied";
    const CROSS_PROJECT: &str = "https://temps.sh/probs/cross-project-access-denied";
    let reads = [
        (format!("/projects/{project}/status"), SCOPE_DENIED),
        (format!("/projects/{project}/monitors"), SCOPE_DENIED),
        (format!("/projects/{project}/incidents"), SCOPE_DENIED),
        (
            format!("/projects/{project}/incidents/bucketed"),
            SCOPE_DENIED,
        ),
        (format!("/monitors/{monitor}"), CROSS_PROJECT),
        (format!("/monitors/{monitor}/current-status"), CROSS_PROJECT),
        (format!("/monitors/{monitor}/uptime"), CROSS_PROJECT),
        (format!("/monitors/{monitor}/bucketed"), CROSS_PROJECT),
        (format!("/incidents/{incident}"), CROSS_PROJECT),
        (format!("/incidents/{incident}/updates"), CROSS_PROJECT),
    ];
    for (uri, refusal) in reads {
        let (status, body) = send_with(&fx, None, "GET", uri.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {body}");
        // The shared `RequireAuth` rejection: Problem Details with a type,
        // title and detail (RFC 7807 makes `status` optional).
        assert!(body["type"].is_string(), "{uri}: {body}");
        assert_eq!(body["title"], "Authentication Required", "{uri}: {body}");
        assert!(body["detail"].is_string(), "{uri}: {body}");

        let (status, body) = send_with(
            &fx,
            Some(reader_key_scoped_to(other_project.id, None)),
            "GET",
            uri.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        assert_eq!(body["type"], refusal, "{uri}: {body}");

        let (status, body) = send_with(
            &fx,
            Some(reader_key_scoped_to(project, None)),
            "GET",
            uri.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
}

#[tokio::test]
async fn projects_monitor_health_answers_401_without_credentials() {
    use tower::ServiceExt;
    let fx = build_fixture(|_| None).await;
    let response = create_router::<TestAppState>()
        .with_state(fx.app_state.clone())
        .oneshot(
            axum::http::Request::builder()
                .uri(format!(
                    "/monitors-health/projects?project_ids={}",
                    fx.project_id
                ))
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await
        .expect("router is infallible");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn projects_monitor_health_answers_403_without_access_to_the_project() {
    let fx = build_fixture(denies_everything).await;
    let rejection = get_projects_monitor_health(
        RequireAuth(AuthContext::new_session(test_user(), Role::User)),
        State(fx.app_state.clone()),
        Query(ProjectsHealthQuery {
            project_ids: fx.project_id.to_string(),
            environment_id: Some(fx.environment_id),
        }),
    )
    .await
    .err()
    .expect("a user outside the project's team is refused");
    assert_eq!(rejection.status_code, StatusCode::FORBIDDEN);
    assert_eq!(
        rejection
            .body
            .get("detail")
            .and_then(|value| value.as_str()),
        Some("You do not have access to all requested projects")
    );
}

/// What reachability last said about one environment, and nothing about
/// any other: the list never asks it to judge.
struct JudgedOnce {
    environment_id: i32,
    reach: temps_core::environment_address::ReachSummary,
}

#[async_trait]
impl temps_core::environment_address::EnvironmentAddresses for JudgedOnce {
    async fn address(
        &self,
        _project_id: i32,
        _environment_id: i32,
    ) -> Result<
        temps_core::environment_address::EnvironmentAddress,
        temps_core::environment_address::EnvironmentAddressError,
    > {
        panic!("a list must not judge an address per row")
    }
    fn cached(
        &self,
        environment_id: i32,
    ) -> Option<temps_core::environment_address::EnvironmentAddress> {
        (environment_id == self.environment_id).then(|| {
            temps_core::environment_address::EnvironmentAddress {
                environment_id,
                primary: None,
                no_address_reason: None,
                warning: None,
                reach: Some(self.reach.clone()),
            }
        })
    }
    async fn deployment_completed(
        &self,
        _project_id: i32,
        _environment_id: i32,
    ) -> Option<temps_core::environment_address::ReachabilityWarning> {
        None
    }
}

async fn monitor_health_json(fx: &Fixture, environment_id: i32) -> serde_json::Value {
    let response = get_projects_monitor_health(
        RequireAuth(AuthContext::new_session(test_user(), Role::Admin)),
        State(fx.app_state.clone()),
        Query(ProjectsHealthQuery {
            project_ids: fx.project_id.to_string(),
            environment_id: Some(environment_id),
        }),
    )
    .await
    .map_err(|problem| problem.status_code)
    .expect("an admin reads project health")
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("read body");
    let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON body");
    json["projects"][fx.project_id.to_string()].clone()
}

#[tokio::test]
async fn projects_monitor_health_says_whether_visitors_can_get_in_once_that_was_judged() {
    use temps_core::environment_address::{
        EnvironmentAddressSlot, ReachSummary, ReachSummaryState,
    };
    let fx = build_fixture(|_| None).await;

    // Nothing judged the environment (and in a binary without the
    // ingress plugin nothing ever does): the field is there, and null.
    let before = monitor_health_json(&fx, fx.environment_id).await;
    assert!(before["status"].is_string(), "{before}");
    assert!(before["reachable"].is_null(), "{before}");

    let slot = Arc::new(EnvironmentAddressSlot::new());
    slot.set(Arc::new(JudgedOnce {
        environment_id: fx.environment_id,
        reach: ReachSummary {
            state: ReachSummaryState::PartlyReachable,
            reachable: 1,
            total: 2,
            reason: Some("shop.example.com has no DNS record.".to_string()),
            extent: Some(temps_core::environment_address::ReachExtent::Internet),
            internal: 0,
            lost_internet: false,
        },
    }));
    fx.app_state
        .status_page_service
        .monitor_service()
        .attach_environment_addresses(slot);

    let after = monitor_health_json(&fx, fx.environment_id).await;
    // The monitor's own answer is untouched by it.
    assert_eq!(after["status"], before["status"]);
    assert_eq!(
        after["reachable"],
        serde_json::json!({
            "state": "partly_reachable",
            "reachable": 1,
            "total": 2,
            "reason": "shop.example.com has no DNS record.",
            "extent": "internet",
            "internal": 0,
            "lost_internet": false,
        })
    );
}

#[tokio::test]
async fn projects_monitor_health_denies_mixed_project_permissions_in_one_batch() {
    let checker = BatchProjectAccessChecker::new(
        BTreeMap::from([
            (7, Some(vec![Permission::StatusPageRead.to_string()])),
            (9, Some(Vec::new())),
        ]),
        BTreeMap::new(),
    );
    let auth = AuthContext::new_session(test_user(), Role::User);

    let problem = require_projects_monitor_health_access(&auth, Some(&checker), &[9, 7, 9])
        .await
        .expect_err("one unauthorized project must deny the whole health request");

    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(
        problem.body.get("detail").and_then(|value| value.as_str()),
        Some("You do not have access to all requested projects")
    );
    assert!(!problem.body.contains_key("project_id"));
    assert!(!problem.body.contains_key("project_ids"));
    assert_eq!(checker.permission_calls.load(Ordering::SeqCst), 1);
    assert_eq!(checker.coarse_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        *checker
            .permission_requests
            .lock()
            .expect("read permission requests"),
        vec![vec![7, 9]],
        "duplicate ids must be resolved once in a deterministic batch"
    );
}

#[tokio::test]
async fn projects_monitor_health_fails_closed_on_checker_error() {
    let checker = BatchProjectAccessChecker::failing_permissions();
    let auth = AuthContext::new_session(test_user(), Role::User);

    let problem = require_projects_monitor_health_access(&auth, Some(&checker), &[7, 9])
        .await
        .expect_err("checker infrastructure failure must fail closed");

    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        problem.body.get("detail").and_then(|value| value.as_str()),
        Some("Could not verify project access; please try again")
    );
    assert_eq!(checker.permission_calls.load(Ordering::SeqCst), 1);
    assert_eq!(checker.coarse_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn projects_monitor_health_fails_closed_on_incomplete_batch_result() {
    let checker = BatchProjectAccessChecker::new(
        BTreeMap::from([(7, Some(vec![Permission::StatusPageRead.to_string()]))]),
        BTreeMap::new(),
    );
    let auth = AuthContext::new_session(test_user(), Role::User);

    let problem = require_projects_monitor_health_access(&auth, Some(&checker), &[7, 9])
        .await
        .expect_err("omitting a requested project must fail closed");

    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(checker.permission_calls.load(Ordering::SeqCst), 1);
    assert_eq!(checker.coarse_calls.load(Ordering::SeqCst), 0);
}

/// Setting a failure threshold: who may, which values, and what is recorded.
#[tokio::test]
async fn failure_threshold_is_authorized_validated_and_audited() {
    let body = serde_json::json!({"failure_threshold": 3});
    let user = || AuthContext::new_session(test_user(), Role::User);

    let audit = Arc::new(RecordingAuditLogger::default());
    let fx = build_fixture_with_audit(status_page_admin_for_this_project, audit.clone()).await;
    let (status, _) = patch_monitor(&fx, None, body.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for invalid in [0, 11, -3] {
        let (status, problem) = patch_monitor(
            &fx,
            Some(user()),
            serde_json::json!({"failure_threshold": invalid}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("failure_threshold")),
            "{problem}"
        );
    }
    assert!(audit.0.lock().expect("entries").is_empty());

    let (status, monitor) = patch_monitor(&fx, Some(user()), body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(monitor["failure_threshold"], 3);
    let (status, monitor) =
        patch_monitor(&fx, Some(user()), serde_json::json!({"name": "API"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(monitor["failure_threshold"], 3, "kept when left out");
    {
        let entries = audit.0.lock().expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["failure_threshold"], 3);
        assert!(entries[1].get("failure_threshold").is_none());
    }

    let audit = Arc::new(RecordingAuditLogger::default());
    let fx = build_fixture_with_audit(viewer_for_this_project, audit.clone()).await;
    let (status, _) = patch_monitor(&fx, Some(user()), body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(audit.0.lock().expect("entries").is_empty());
    let monitor = fx
        .app_state
        .status_page_service()
        .monitor_service()
        .get_monitor(fx.monitor_id)
        .await
        .expect("monitor");
    assert_eq!(monitor.failure_threshold, 1);
}

#[tokio::test]
async fn projects_monitor_health_allows_read_permissions_with_one_deduplicated_batch() {
    let read = Some(vec![Permission::StatusPageRead.to_string()]);
    let checker = BatchProjectAccessChecker::new(
        BTreeMap::from([(7, read.clone()), (9, read)]),
        BTreeMap::new(),
    );
    let auth = AuthContext::new_session(test_user(), Role::User);

    require_projects_monitor_health_access(&auth, Some(&checker), &[9, 7, 9])
        .await
        .expect("read permission on every project should allow the request");

    assert_eq!(checker.permission_calls.load(Ordering::SeqCst), 1);
    assert_eq!(checker.coarse_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        *checker
            .permission_requests
            .lock()
            .expect("read permission requests"),
        vec![vec![7, 9]]
    );
}

#[tokio::test]
async fn projects_monitor_health_uses_one_coarse_batch_for_legacy_checker_answers() {
    let checker = BatchProjectAccessChecker::new(
        BTreeMap::from([(7, None), (9, None)]),
        BTreeMap::from([(7, true), (9, true)]),
    );
    let auth = AuthContext::new_session(test_user(), Role::User);

    require_projects_monitor_health_access(&auth, Some(&checker), &[9, 7])
        .await
        .expect("coarse access should preserve legacy checker behavior");

    assert_eq!(checker.permission_calls.load(Ordering::SeqCst), 1);
    assert_eq!(checker.coarse_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *checker
            .coarse_requests
            .lock()
            .expect("read coarse requests"),
        vec![vec![7, 9]]
    );
}

#[tokio::test]
async fn projects_monitor_health_admin_bypasses_failing_project_checker() {
    let checker = BatchProjectAccessChecker::failing_permissions();
    let auth = AuthContext::new_session(test_user(), Role::Admin);

    require_projects_monitor_health_access(&auth, Some(&checker), &[7, 9])
        .await
        .expect("instance admins are not restricted by project membership");

    assert_eq!(checker.permission_calls.load(Ordering::SeqCst), 0);
    assert_eq!(checker.coarse_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn projects_monitor_health_confines_deployment_token_to_its_project() {
    let auth = AuthContext::new_deployment_token(
        7,
        None,
        None,
        1,
        "status-page-test-token".to_string(),
        vec![DeploymentTokenPermission::FullAccess],
    );

    require_projects_monitor_health_access(&auth, None, &[7, 7])
        .await
        .expect("the token's own project remains in scope");

    let problem = require_projects_monitor_health_access(&auth, None, &[7, 9])
        .await
        .expect_err("a bulk token request must not cross its project boundary");
    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(
        problem.body.get("detail").and_then(|value| value.as_str()),
        Some("You do not have access to all requested projects")
    );
    assert!(!problem.body.contains_key("project_id"));
    assert!(!problem.body.contains_key("project_ids"));
}
