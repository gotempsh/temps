// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may do what with a project's databases, through the real router: the
//! team roles' permission sets come from `temps-teams`, so this matrix fails
//! when a role's grants and these routes disagree.

use std::collections::BTreeMap;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request};
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_auth::{AuthContext, Role};
use temps_core::ProjectAccessChecker;
use temps_entities::team_role::TeamRole;
use temps_entities::users;
use tower::ServiceExt;

use super::*;
use crate::handlers::test_support::RecordingAuditLogger;

const PROJECT: i32 = 7;
const OTHER_PROJECT: i32 = 8;
const USER: i32 = 42;

/// A team member's project role in each project; no entry is no access.
struct TeamRoles(BTreeMap<i32, TeamRole>);

impl TeamRoles {
    fn permissions(&self, project_id: i32) -> Vec<String> {
        self.0
            .get(&project_id)
            .map(|role| {
                temps_teams::fixed_role_permissions(*role)
                    .into_iter()
                    .map(|permission| permission.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[async_trait]
impl ProjectAccessChecker for TeamRoles {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.0.contains_key(&project_id))
    }

    async fn effective_project_permissions(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Some(self.permissions(project_id)))
    }

    async fn effective_project_permissions_batch(
        &self,
        _user_id: i32,
        project_ids: &[i32],
    ) -> Result<BTreeMap<i32, Option<Vec<String>>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(project_ids
            .iter()
            .map(|project_id| (*project_id, Some(self.permissions(*project_id))))
            .collect())
    }
}

fn user() -> users::Model {
    let now = chrono::Utc::now();
    users::Model {
        id: USER,
        name: "Database backup tester".to_string(),
        email: "database-backups@example.com".to_string(),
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

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "203.0.113.10".to_string(),
        user_agent: "database-backup-handler-test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

/// The state over an empty database: an authorized request gets past the
/// guards and fails in the service (never with 401 or 403).
fn state(checker: Option<Arc<dyn ProjectAccessChecker>>) -> Arc<DatabaseBackupAppState> {
    state_over(MockDatabase::new(DatabaseBackend::Postgres), checker)
}

fn state_over(
    db: MockDatabase,
    checker: Option<Arc<dyn ProjectAccessChecker>>,
) -> Arc<DatabaseBackupAppState> {
    let db = Arc::new(db.into_connection());
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
        "database-backup-handler-tests",
    ));
    let docker = Arc::new(
        bollard::Docker::connect_with_local_defaults()
            .expect("Docker client configuration should be available"),
    );
    let manager = Arc::new(temps_providers::ExternalServiceManager::new(
        db.clone(),
        encryption.clone(),
        docker,
        Arc::new(temps_providers::DnsRegistry::new(db.clone())),
    ));
    Arc::new(DatabaseBackupAppState {
        service: Arc::new(DatabaseBackupService::new(
            db,
            manager,
            encryption,
            Arc::new(temps_core::DockerHandle::disabled(
                "test",
                "no Docker in handler tests",
            )),
        )),
        audit_service: Arc::new(RecordingAuditLogger::default()),
        project_access_checker: checker,
    })
}

/// Every route, with what it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    ListDatabases,
    ListBackups,
    GetBackup,
    ListRestores,
    GetRestore,
    ListSchedules,
    BackUpNow,
    Restore,
    RestoreOverwriting,
    Download,
    CreateSchedule,
    UpdateSchedule,
    DeleteSchedule,
    DeleteBackup,
}

const ALL: [Action; 14] = [
    Action::ListDatabases,
    Action::ListBackups,
    Action::GetBackup,
    Action::ListRestores,
    Action::GetRestore,
    Action::ListSchedules,
    Action::BackUpNow,
    Action::Restore,
    Action::RestoreOverwriting,
    Action::Download,
    Action::CreateSchedule,
    Action::UpdateSchedule,
    Action::DeleteSchedule,
    Action::DeleteBackup,
];

fn request(action: Action, project_id: i32) -> Request<Body> {
    let base = format!("/projects/{project_id}/databases");
    let (method, uri, body) = match action {
        Action::ListDatabases => (Method::GET, base, None),
        Action::ListBackups => (Method::GET, format!("{base}/backups"), None),
        Action::GetBackup => (Method::GET, format!("{base}/backups/5"), None),
        Action::ListRestores => (Method::GET, format!("{base}/restores"), None),
        Action::GetRestore => (Method::GET, format!("{base}/restores/6"), None),
        Action::ListSchedules => (Method::GET, format!("{base}/backup-schedules"), None),
        Action::BackUpNow => (
            Method::POST,
            format!("{base}/backups"),
            Some(r#"{"service_id":10,"database":"shop"}"#),
        ),
        Action::Restore => (
            Method::POST,
            format!("{base}/backups/5/restore"),
            Some("{}"),
        ),
        Action::RestoreOverwriting => (
            Method::POST,
            format!("{base}/backups/5/restore"),
            Some(r#"{"target_database":"shop","overwrite":true}"#),
        ),
        Action::Download => (Method::GET, format!("{base}/backups/5/download"), None),
        Action::CreateSchedule => (
            Method::POST,
            format!("{base}/backup-schedules"),
            Some(
                r#"{"service_id":10,"database":"shop","cron_expression":"0 0 3 * * *","retention_days":7}"#,
            ),
        ),
        Action::UpdateSchedule => (
            Method::PATCH,
            format!("{base}/backup-schedules/9"),
            Some(r#"{"enabled":false}"#),
        ),
        Action::DeleteSchedule => (Method::DELETE, format!("{base}/backup-schedules/9"), None),
        Action::DeleteBackup => (Method::DELETE, format!("{base}/backups/5"), None),
    };
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    builder
        .body(
            body.map(|body| Body::from(body.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .expect("request")
}

async fn status(
    state: Arc<DatabaseBackupAppState>,
    auth: Option<AuthContext>,
    action: Action,
    project_id: i32,
) -> StatusCode {
    let mut request = request(action, project_id);
    request.extensions_mut().insert(metadata());
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    configure_routes()
        .with_state(state)
        .oneshot(request)
        .await
        .expect("router response")
        .status()
}

fn is_denied(status: StatusCode) -> bool {
    status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED
}

/// What each team role may do with its project's databases: a viewer sees
/// status, a deployer also backs up now, an admin or owner also schedules,
/// restores and downloads. Deleting a dump stays with instance
/// administrators, like every other backup deletion.
fn allowed(role: TeamRole, action: Action) -> bool {
    let reads = matches!(
        action,
        Action::ListDatabases
            | Action::ListBackups
            | Action::GetBackup
            | Action::ListRestores
            | Action::GetRestore
            | Action::ListSchedules
    );
    match role {
        TeamRole::Viewer => reads,
        TeamRole::Deployer => reads || action == Action::BackUpNow,
        TeamRole::Admin | TeamRole::Owner => action != Action::DeleteBackup,
    }
}

#[tokio::test]
async fn each_team_role_gets_exactly_its_database_backup_actions() {
    for role in [
        TeamRole::Viewer,
        TeamRole::Deployer,
        TeamRole::Admin,
        TeamRole::Owner,
    ] {
        let checker: Arc<dyn ProjectAccessChecker> =
            Arc::new(TeamRoles(BTreeMap::from([(PROJECT, role)])));
        for action in ALL {
            let status = status(
                state(Some(checker.clone())),
                Some(AuthContext::new_session(user(), Role::User)),
                action,
                PROJECT,
            )
            .await;
            assert_eq!(
                !is_denied(status),
                allowed(role, action),
                "{role:?} {action:?}: {status}"
            );
        }
    }
}

#[tokio::test]
async fn a_member_of_one_project_cannot_touch_another_projects_databases() {
    let checker: Arc<dyn ProjectAccessChecker> =
        Arc::new(TeamRoles(BTreeMap::from([(PROJECT, TeamRole::Owner)])));
    for action in ALL {
        let status = status(
            state(Some(checker.clone())),
            Some(AuthContext::new_session(user(), Role::User)),
            action,
            OTHER_PROJECT,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action:?}");
    }
}

#[tokio::test]
async fn an_instance_administrator_may_do_everything_in_any_project() {
    let checker: Arc<dyn ProjectAccessChecker> = Arc::new(TeamRoles(BTreeMap::new()));
    for action in ALL {
        let status = status(
            state(Some(checker.clone())),
            Some(AuthContext::new_session(user(), Role::Admin)),
            action,
            OTHER_PROJECT,
        )
        .await;
        assert!(!is_denied(status), "{action:?}: {status}");
    }
}

#[tokio::test]
async fn a_deployment_token_cannot_reach_any_projects_databases() {
    for project_id in [PROJECT, OTHER_PROJECT] {
        for action in ALL {
            let token = AuthContext::new_deployment_token(
                PROJECT,
                None,
                None,
                1,
                "deploy".to_string(),
                vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
            );
            let status = status(state(None), Some(token), action, project_id).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{action:?} in {project_id}");
        }
    }
}

#[tokio::test]
async fn an_unauthenticated_request_is_401() {
    for action in ALL {
        assert_eq!(
            status(state(None), None, action, PROJECT).await,
            StatusCode::UNAUTHORIZED,
            "{action:?}"
        );
    }
}

#[tokio::test]
async fn a_read_only_instance_role_cannot_back_up_even_as_project_owner() {
    let checker: Arc<dyn ProjectAccessChecker> =
        Arc::new(TeamRoles(BTreeMap::from([(PROJECT, TeamRole::Owner)])));
    for action in [Action::BackUpNow, Action::Restore, Action::Download] {
        let status = status(
            state(Some(checker.clone())),
            Some(AuthContext::new_session(user(), Role::Reader)),
            action,
            PROJECT,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action:?}");
    }
}

// ── A database shared by two projects ─────────────────────────────────────

fn shared_target() -> ProjectDatabase {
    ProjectDatabase {
        project_id: PROJECT,
        service_id: 10,
        service_name: "shared-pg".to_string(),
        service_type: "postgres".to_string(),
        engine: crate::services::DatabaseEngine::Postgres,
        database: "shop".to_string(),
        environment_id: None,
        environment_name: None,
        shared_with_project_ids: vec![OTHER_PROJECT],
        unsupported_reason: None,
    }
}

#[tokio::test]
async fn a_database_shared_with_another_project_needs_the_permission_there_too() {
    let only_here: Arc<dyn ProjectAccessChecker> =
        Arc::new(TeamRoles(BTreeMap::from([(PROJECT, TeamRole::Owner)])));
    let state_here = state(Some(only_here));
    let refused = require_on_sharing_projects(
        &state_here,
        &AuthContext::new_session(user(), Role::User),
        &shared_target(),
        Permission::DatabaseBackupsCreate,
        "back up",
    )
    .await
    .expect_err("no role in the other project");
    assert_eq!(refused.status_code, StatusCode::FORBIDDEN);
    assert!(refused.body["detail"]
        .as_str()
        .is_some_and(|detail| detail.contains("shared with projects [8]")));

    let viewer_there: Arc<dyn ProjectAccessChecker> = Arc::new(TeamRoles(BTreeMap::from([
        (PROJECT, TeamRole::Owner),
        (OTHER_PROJECT, TeamRole::Viewer),
    ])));
    assert!(require_on_sharing_projects(
        &state(Some(viewer_there)),
        &AuthContext::new_session(user(), Role::User),
        &shared_target(),
        Permission::DatabaseBackupsCreate,
        "back up",
    )
    .await
    .is_err());

    let deployer_there: Arc<dyn ProjectAccessChecker> = Arc::new(TeamRoles(BTreeMap::from([
        (PROJECT, TeamRole::Owner),
        (OTHER_PROJECT, TeamRole::Deployer),
    ])));
    assert!(require_on_sharing_projects(
        &state(Some(deployer_there)),
        &AuthContext::new_session(user(), Role::User),
        &shared_target(),
        Permission::DatabaseBackupsCreate,
        "back up",
    )
    .await
    .is_ok());

    // An instance administrator needs no project role.
    assert!(require_on_sharing_projects(
        &state(Some(Arc::new(TeamRoles(BTreeMap::new())))),
        &AuthContext::new_session(user(), Role::Admin),
        &shared_target(),
        Permission::DatabaseBackupsCreate,
        "back up",
    )
    .await
    .is_ok());
}

/// A schedule of a database shared with `OTHER_PROJECT`, as the mock
/// database returns it.
fn shared_schedule() -> database_backup_schedules::Model {
    let now = chrono::Utc::now();
    database_backup_schedules::Model {
        id: 9,
        project_id: PROJECT,
        service_id: 10,
        database_name: "shop".to_string(),
        cron_expression: "0 3 * * *".to_string(),
        retention_days: 7,
        enabled: false,
        authorized_project_ids: vec![OTHER_PROJECT],
        next_run_at: None,
        last_run_at: None,
        created_by: None,
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn changing_a_shared_schedule_needs_the_permission_in_every_project_it_dumps_for() {
    // Owner here, nothing in the project the schedule also dumps for:
    // re-enabling it would start backups they could not create.
    let only_here: Arc<dyn ProjectAccessChecker> =
        Arc::new(TeamRoles(BTreeMap::from([(PROJECT, TeamRole::Owner)])));
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![shared_schedule()]]);
    let mut enable = request(Action::UpdateSchedule, PROJECT);
    *enable.body_mut() = Body::from(r#"{"enabled":true}"#);
    enable.extensions_mut().insert(metadata());
    enable
        .extensions_mut()
        .insert(AuthContext::new_session(user(), Role::User));
    let response = configure_routes()
        .with_state(state_over(db, Some(only_here)))
        .oneshot(enable)
        .await
        .expect("router response");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let problem: serde_json::Value = serde_json::from_slice(&body).expect("problem json");
    let detail = problem["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("schedule 9") && detail.contains("shared with projects [8]"),
        "{detail}"
    );

    // A deployer there may back the database up now but not schedule it,
    // like creating the schedule; an admin there may.
    let deployer_there: Arc<dyn ProjectAccessChecker> = Arc::new(TeamRoles(BTreeMap::from([
        (PROJECT, TeamRole::Owner),
        (OTHER_PROJECT, TeamRole::Deployer),
    ])));
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![shared_schedule()]]);
    let mut enable = request(Action::UpdateSchedule, PROJECT);
    *enable.body_mut() = Body::from(r#"{"enabled":true}"#);
    enable.extensions_mut().insert(metadata());
    enable
        .extensions_mut()
        .insert(AuthContext::new_session(user(), Role::User));
    let status = configure_routes()
        .with_state(state_over(db, Some(deployer_there)))
        .oneshot(enable)
        .await
        .expect("router response")
        .status();
    assert_eq!(status, StatusCode::FORBIDDEN);

    let both: Arc<dyn ProjectAccessChecker> = Arc::new(TeamRoles(BTreeMap::from([
        (PROJECT, TeamRole::Owner),
        (OTHER_PROJECT, TeamRole::Admin),
    ])));
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![shared_schedule()]]);
    let mut enable = request(Action::UpdateSchedule, PROJECT);
    *enable.body_mut() = Body::from(r#"{"enabled":true}"#);
    enable.extensions_mut().insert(metadata());
    enable
        .extensions_mut()
        .insert(AuthContext::new_session(user(), Role::User));
    let status = configure_routes()
        .with_state(state_over(db, Some(both)))
        .oneshot(enable)
        .await
        .expect("router response")
        .status();
    assert!(!is_denied(status), "{status}");
}

// ── Errors ────────────────────────────────────────────────────────────────

#[test]
fn every_error_has_its_status_and_names_what_failed() {
    use crate::services::DatabaseBackupError as E;
    let cases: Vec<(E, StatusCode, &str)> = vec![
        (
            E::DatabaseNotLinked {
                project_id: 7,
                service_id: 10,
                database: "blog".to_string(),
            },
            StatusCode::NOT_FOUND,
            "blog",
        ),
        (
            E::BackupNotFound {
                project_id: 7,
                backup_id: 5,
            },
            StatusCode::NOT_FOUND,
            "5",
        ),
        (E::StorageNotConfigured, StatusCode::CONFLICT, "S3 source"),
        (
            E::Validation {
                field: "target_database",
                message: "must be letters, digits or underscores".to_string(),
            },
            StatusCode::BAD_REQUEST,
            "target_database",
        ),
        (
            E::BackupNotCompleted {
                backup_id: 5,
                status: "running".to_string(),
                operation: "downloaded",
            },
            StatusCode::CONFLICT,
            "5",
        ),
        (
            E::BackupInUse {
                backup_id: 5,
                restore_id: 9,
            },
            StatusCode::CONFLICT,
            "9",
        ),
        (
            E::BackupBeingDeleted {
                backup_id: 5,
                claimed_at: chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 12, 7, 3, 0, 0)
                    .single()
                    .expect("time"),
            },
            StatusCode::CONFLICT,
            "already being deleted",
        ),
    ];
    for (error, expected, mentions) in cases {
        let problem = Problem::from(error);
        assert_eq!(problem.status_code, expected);
        assert!(
            problem.body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(mentions)),
            "{:?} should mention {mentions}",
            problem.body["detail"]
        );
    }
}

#[test]
fn backup_lists_clamp_a_huge_page_so_its_offset_still_binds() {
    let (page, page_size) = normalize_pagination(Some(i64::MAX as u64), None);
    assert_eq!(page, temps_core::config::MAX_PAGE);
    assert!(i64::try_from((page - 1) * page_size).is_ok());
}
