// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A caller is offered, and may import, only containers of projects it may see;
//! the rest answer like containers that do not exist. What Docker reports about
//! the container decides, not the text of the request.

use super::{handlers::import_reach, types::AppState};
use crate::services::{ExternalServiceError, ExternalServiceManager, ImportReach};
use axum::{body::Body, http::StatusCode, Router};
use chrono::Utc;
use futures::FutureExt;
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set,
};
use std::collections::HashMap;
use std::sync::Arc;
use temps_auth::{AuthContext, Permission, Role};
use temps_entities::{
    deployment_containers, deployments, environments, external_services, project_services,
    projects, service_members,
};
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

type CheckResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// A team setup that closes one project to every member.
pub(super) struct Closed(pub(super) i32);

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for Closed {
    async fn user_can_access_project(&self, _: i32, project_id: i32) -> CheckResult<bool> {
        Ok(project_id != self.0)
    }
    async fn hidden_project_ids(&self, _: i32) -> CheckResult<Option<Vec<i32>>> {
        Ok(Some(vec![self.0]))
    }
}

struct NoAudit;

#[async_trait::async_trait]
impl temps_core::AuditLogger for NoAudit {
    async fn create_audit_log(
        &self,
        _: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

pub(super) const PASSWORD: &str = "container-import-test";

fn manager(
    db: Arc<DatabaseConnection>,
    docker: temps_core::DockerHandle,
) -> Arc<ExternalServiceManager> {
    Arc::new(ExternalServiceManager::new_with_handle(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new_from_password(PASSWORD)),
        Arc::new(docker),
        true,
        Arc::new(temps_dns::DnsRegistry::new(db)),
    ))
}

fn router(db: Arc<DatabaseConnection>, closed: i32, docker: temps_core::DockerHandle) -> Router {
    router_with(db, Arc::new(Closed(closed)), docker)
}

pub(super) fn router_with(
    db: Arc<DatabaseConnection>,
    checker: Arc<dyn temps_core::ProjectAccessChecker>,
    docker: temps_core::DockerHandle,
) -> Router {
    super::handlers::configure_routes().with_state(state_with(db, Some(checker), docker))
}

pub(super) fn state_with(
    db: Arc<DatabaseConnection>,
    checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
    docker: temps_core::DockerHandle,
) -> Arc<AppState> {
    let manager = manager(db.clone(), docker);
    Arc::new(AppState {
        external_service_manager: manager.clone(),
        data_import_service: super::types::test_support::data_import_service(
            manager.clone(),
            db.clone(),
        ),
        sensitive_action_authorizer: super::types::test_support::allow_sensitive_actions(),
        audit_service: Arc::new(NoAudit),
        query_service: Arc::new(crate::QueryService::new(manager)),
        health_monitor: None,
        metrics_store: None,
        worker_metrics_status: None,
        db: db.clone(),
        api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
        config_service: None,
        telemetry: Arc::new(temps_core::NoopTelemetryReporter),
        project_access_checker: checker,
        application_network_reconciler: None,
        notification_service: Arc::new(super::types::StaticNotificationService {
            destinations: Some(0),
        }),
    })
}

pub(super) fn caller(role: Role) -> AuthContext {
    let now = Utc::now();
    AuthContext::new_session(
        temps_entities::users::Model {
            id: 42,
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
        },
        role,
    )
}

/// A key of a user with `role` that is for one project only.
pub(super) fn project_key(role: Role, project_id: i32) -> AuthContext {
    let mut auth = caller(role.clone());
    let user = auth.user.clone().expect("a session has a user");
    auth.source = temps_auth::AuthSource::ApiKey {
        user,
        role: Some(role),
        permissions: None,
        key_name: "project-key".to_string(),
        key_id: 5,
        scope: Some(temps_auth::ApiKeyScope {
            project_id,
            environment_id: None,
        }),
        bundle_id: None,
        credential: None,
        source_ip: None,
    };
    auth
}

pub(super) async fn send(
    router: &Router,
    auth: AuthContext,
    method: &str,
    uri: &str,
    body: String,
) -> (StatusCode, serde_json::Value) {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    request.extensions_mut().insert(auth);
    request
        .extensions_mut()
        .insert(temps_core::RequestMetadata {
            ip_address: "203.0.113.9".to_string(),
            user_agent: "container-import-test".to_string(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".to_string(),
            scheme: "http".to_string(),
            host: "localhost".to_string(),
            is_secure: false,
        });
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

pub(super) async fn test_database(name: &str) -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping {name}: Docker unavailable: {error}");
            None
        }
        Err(error) => panic!("{name} database setup failed: {error}"),
    }
}

pub(super) async fn project(db: &DatabaseConnection, slug: &str) -> i32 {
    projects::ActiveModel {
        name: Set(slug.to_string()),
        slug: Set(slug.to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert project")
    .id
}

pub(super) async fn service_of(db: &DatabaseConnection, name: &str, project_id: i32) -> i32 {
    service_with(db, name, project_id, serde_json::json!({})).await
}

async fn service_with(
    db: &DatabaseConnection,
    name: &str,
    project_id: i32,
    parameters: serde_json::Value,
) -> i32 {
    let encryption = temps_core::EncryptionService::new_from_password(PASSWORD);
    let now = Utc::now();
    let service = external_services::ActiveModel {
        name: Set(name.to_string()),
        slug: Set(Some(name.to_string())),
        service_type: Set("postgres".to_string()),
        status: Set("running".to_string()),
        config: Set(Some(
            encryption.encrypt_string(&parameters.to_string()).unwrap(),
        )),
        created_at: Set(now),
        updated_at: Set(now),
        topology: Set("standalone".to_string()),
        consecutive_health_failures: Set(0),
        metrics_enabled: Set(true),
        default_backup_provisioned: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert service");
    project_services::ActiveModel {
        project_id: Set(project_id),
        service_id: Set(service.id),
        database_provisioning_mode: Set("project_environment".to_string()),
        env_aliases: Set(serde_json::json!({})),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("link service");
    service.id
}

/// The parts of a problem that are the same for every request.
fn answer((status, body): (StatusCode, serde_json::Value), asked: &str) -> (StatusCode, String) {
    let text = format!("{} / {}", body["title"], body["detail"]);
    (status, text.replace(asked, "N"))
}

async fn test_database_container(
    docker: &bollard::Docker,
    test_db: &TestDatabase,
) -> bollard::models::ContainerSummary {
    let port: u16 = test_db
        .database_url
        .rsplit(':')
        .next()
        .and_then(|rest| rest.split('/').next())
        .and_then(|port| port.parse().ok())
        .expect("the test database URL has a port");
    docker
        .list_containers(None::<bollard::query_parameters::ListContainersOptions>)
        .await
        .expect("list containers")
        .into_iter()
        .find(|container| {
            container
                .ports
                .iter()
                .flatten()
                .any(|mapping| mapping.public_port == Some(port))
        })
        .expect("the test database's container is running")
}

/// Uses the test database's own container, which looks like any other
/// PostgreSQL container on the host, as the one a deployment brought. The
/// test only lists and inspects it.
#[tokio::test]
async fn a_container_of_a_closed_project_is_neither_listed_nor_importable() {
    let Some(test_db) = test_database("container import visibility").await else {
        return;
    };
    let docker = bollard::Docker::connect_with_defaults().expect("the test database runs in it");
    let container = test_database_container(&docker, &test_db).await;
    let container_id = container.id.expect("a container has an id");
    let container_name = container
        .names
        .and_then(|names| names.into_iter().next())
        .expect("a container has a name")
        .trim_start_matches('/')
        .to_string();

    let db = test_db.connection_arc();
    let now = Utc::now();
    let closed = project(db.as_ref(), "closed").await;
    let environment = environments::ActiveModel {
        project_id: Set(closed),
        name: Set("production".to_string()),
        slug: Set("production".to_string()),
        subdomain: Set("closed".to_string()),
        host: Set(String::new()),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::new()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert environment");
    let deployment = deployments::ActiveModel {
        project_id: Set(closed),
        environment_id: Set(environment.id),
        slug: Set("closed-1".to_string()),
        state: Set("ready".to_string()),
        metadata: Set(Some(Default::default())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert deployment");
    service_of(db.as_ref(), TAKEN_NAME, closed).await;
    let router = router(
        db.clone(),
        closed,
        temps_core::DockerHandle::available(Arc::new(docker)),
    );

    // Every way a container is recorded as a project's, one at a time.
    for owner in ["deployment", "cluster member", "name in parameters"] {
        match owner {
            "deployment" => {
                deployment_containers::ActiveModel {
                    deployment_id: Set(deployment.id),
                    container_id: Set(container_id.clone()),
                    container_name: Set(container_name.clone()),
                    health_state: Set("unknown".to_string()),
                    created_at: Set(now),
                    deployed_at: Set(now),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("insert deployment container");
            }
            "cluster member" => {
                let service_id = service_of(db.as_ref(), "closed-cluster", closed).await;
                service_members::ActiveModel {
                    service_id: Set(service_id),
                    role: Set("primary".to_string()),
                    container_id: Set(None),
                    container_name: Set(container_name.clone()),
                    status: Set("running".to_string()),
                    ordinal: Set(0),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("insert cluster member");
            }
            _ => {
                let parameters = serde_json::json!({ "container_name": container_name });
                service_with(db.as_ref(), "closed-import", closed, parameters).await;
            }
        }
        check_hidden(&router, &container_id, &container_name, owner).await;

        deployment_containers::Entity::delete_many()
            .exec(db.as_ref())
            .await
            .expect("forget the deployment container");
        service_members::Entity::delete_many()
            .exec(db.as_ref())
            .await
            .expect("forget the cluster member");
    }
}

/// Whether the caller's list has the container.
async fn is_listed(router: &Router, auth: AuthContext, container_id: &str) -> bool {
    let uri = "/external-services/available-containers";
    let (status, body) = send(router, auth, "GET", uri, String::new()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body.as_array().unwrap();
    listed
        .iter()
        .any(|entry| entry["container_id"] == container_id)
}

/// The answer to importing `container` as the service `name`, without the
/// text that names it. No password is given, so nothing is ever imported.
async fn import(
    router: &Router,
    auth: AuthContext,
    name: &str,
    container: &str,
) -> (StatusCode, String) {
    let body = serde_json::json!({
        "name": name,
        "service_type": "postgres",
        "parameters": {},
        "container_id": container,
    });
    let uri = "/external-services/import";
    let result = send(router, auth, "POST", uri, body.to_string()).await;
    answer(result, container)
}

/// The container is left out of the list and refused for import like one that
/// does not exist, for a caller who may not see its project.
async fn check_hidden(router: &Router, container_id: &str, container_name: &str, owner: &str) {
    for (role, listed) in [(Role::User, false), (Role::Admin, true)] {
        let found = is_listed(router, caller(role.clone()), container_id).await;
        assert_eq!(found, listed, "{owner}: {role:?}");
    }
    check_refused(
        router,
        caller(Role::User),
        container_id,
        container_name,
        owner,
    )
    .await;
}

/// Every way to name the container gets the answer of one that is not there,
/// also when the name asked for the service is taken: that is not looked at.
async fn check_refused(
    router: &Router,
    auth: AuthContext,
    container_id: &str,
    container_name: &str,
    case: &str,
) {
    let missing = import(router, auth.clone(), "adopted", "no-such-container").await;
    assert_eq!(missing.0, StatusCode::BAD_REQUEST);
    assert!(missing.1.contains("Container Not Found"), "{missing:?}");
    let slashed = format!("/{container_name}");
    for reference in [
        container_id,
        &container_id[..12],
        &container_id[..20],
        container_name,
        &slashed,
        // Not a name: it must not become another path of Docker's API.
        &format!("{container_name}/../{container_name}"),
        &format!("{container_name}/json?x="),
    ] {
        for name in ["adopted", TAKEN_NAME] {
            let refused = import(router, auth.clone(), name, reference).await;
            assert_eq!(refused, missing, "{case}: {reference} as {name}");
        }
    }
}

/// A key for one project is refused by the routes, whatever the role of its
/// user, and would reach only what is of its project if they let it in.
async fn check_project_key(
    router: &Router,
    manager: &ExternalServiceManager,
    (role, open, closed): (Role, i32, i32),
    (container_id, container_name): (&str, &str),
    reaches: bool,
    case: &str,
) {
    let auth = project_key(role, open);
    let uri = "/external-services/available-containers";
    let (status, _) = send(router, auth.clone(), "GET", uri, String::new()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = import(router, auth.clone(), "adopted", container_name).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let permission = Permission::ExternalServicesWrite;
    let reach = import_reach(&auth, &permission, Some(&Closed(closed)))
        .await
        .expect("the key's reach is known");
    let listed = manager
        .list_available_containers(&reach)
        .await
        .expect("list containers");
    let listed = listed
        .iter()
        .any(|found| found.container_id == container_id);
    assert_eq!(listed, reaches, "{case}: {reach:?}");
    let error = import_directly(manager, &reach, container_name).await;
    let refused = matches!(error, ExternalServiceError::ImportContainerNotFound { .. });
    assert_eq!(refused, !reaches, "{case}: {reach:?}: {error}");
}

/// Without a password, so it always ends in an error.
async fn import_directly(
    manager: &ExternalServiceManager,
    reach: &ImportReach,
    container: &str,
) -> ExternalServiceError {
    let request = crate::services::ImportExternalServiceRequest {
        name: "adopted".to_string(),
        service_type: crate::externalsvc::ServiceType::Postgres,
        version: None,
        parameters: HashMap::new(),
        container_id: container.to_string(),
    };
    manager
        .import_service_for_user(request, 42, reach)
        .await
        .expect_err("no password was given")
}

const TAKEN_NAME: &str = "taken-db";

/// A container of this test's own, that only sleeps. It has the image of the
/// test database, so it looks like a PostgreSQL to import, and Docker removes
/// it when it stops.
async fn sleeping_container(
    docker: &bollard::Docker,
    image: &str,
    name: &str,
    labels: HashMap<String, String>,
) -> String {
    let created = docker
        .create_container(
            Some(
                bollard::query_parameters::CreateContainerOptionsBuilder::default()
                    .name(name)
                    .build(),
            ),
            bollard::models::ContainerCreateBody {
                image: Some(image.to_string()),
                entrypoint: Some(vec!["sleep".to_string()]),
                cmd: Some(vec!["300".to_string()]),
                labels: Some(labels),
                host_config: Some(bollard::models::HostConfig {
                    auto_remove: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("create a container");
    docker
        .start_container(
            &created.id,
            None::<bollard::query_parameters::StartContainerOptions>,
        )
        .await
        .expect("start the container");
    created.id
}

async fn environment(db: &DatabaseConnection, project_id: i32, name: &str, preview: bool) -> i32 {
    environments::ActiveModel {
        project_id: Set(project_id),
        name: Set(name.to_string()),
        slug: Set(name.to_string()),
        subdomain: Set(format!("{name}-{project_id}")),
        host: Set(String::new()),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::new()),
        is_preview: Set(preview),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert environment")
    .id
}

async fn deployment(db: &DatabaseConnection, project_id: i32, environment_id: i32) -> i32 {
    deployments::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        slug: Set(format!("{project_id}-{environment_id}")),
        state: Set("running".to_string()),
        metadata: Set(Some(Default::default())),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert deployment")
    .id
}

/// Containers that no record names, as while a deployment is still starting:
/// only their labels say whose they are.
#[tokio::test]
async fn a_containers_labels_say_whose_it_is() {
    let Some(test_db) = test_database("container label visibility").await else {
        return;
    };
    let docker = bollard::Docker::connect_with_defaults().expect("the test database runs in it");
    let image = test_database_container(&docker, &test_db)
        .await
        .image
        .expect("a container has an image");
    let db = test_db.connection_arc();
    let open = project(db.as_ref(), "open").await;
    let closed = project(db.as_ref(), "closed").await;
    let deleted = project(db.as_ref(), "deleted").await;
    projects::Entity::update_many()
        .col_expr(projects::Column::IsDeleted, Expr::value(true))
        .filter(projects::Column::Id.eq(deleted))
        .exec(db.as_ref())
        .await
        .expect("delete a project");
    service_of(db.as_ref(), TAKEN_NAME, closed).await;
    let own_service = service_of(db.as_ref(), "open-db", open).await;
    let foreign_service = service_of(db.as_ref(), "closed-db", closed).await;
    let open_environment = environment(db.as_ref(), open, "production", false).await;
    let open_deployment = deployment(db.as_ref(), open, open_environment).await;
    let closed_environment = environment(db.as_ref(), closed, "production", false).await;
    let closed_deployment = deployment(db.as_ref(), closed, closed_environment).await;
    let preview = environment(db.as_ref(), closed, "pr-7", true).await;
    const GONE: i32 = 999_999;

    let deployed = |project: i32, environment: i32, deployment: i32| {
        vec![
            ("sh.temps.managed", "true".to_string()),
            ("sh.temps.project_id", project.to_string()),
            ("sh.temps.environment", environment.to_string()),
            ("sh.temps.deploy_id", deployment.to_string()),
        ]
    };
    let composed = |mut labels: Vec<(&'static str, String)>| {
        labels.push(("com.docker.compose.project", "stack".to_string()));
        labels.push(("com.docker.compose.service", "db".to_string()));
        labels
    };
    let service = |id: i32| {
        vec![
            ("sh.temps.kind", "service".to_string()),
            ("sh.temps.owner_id", id.to_string()),
        ]
    };
    // Who reaches it: a member, and an administrator's key for `open` only.
    let cases = [
        ("not of Temps", vec![], true, false),
        (
            "own deployment",
            deployed(open, open_environment, open_deployment),
            true,
            true,
        ),
        (
            "own Compose service",
            composed(deployed(open, open_environment, open_deployment)),
            true,
            true,
        ),
        ("own service", service(own_service), true, true),
        (
            "deployment",
            deployed(closed, closed_environment, closed_deployment),
            false,
            false,
        ),
        (
            "Compose service",
            composed(deployed(closed, closed_environment, closed_deployment)),
            false,
            false,
        ),
        (
            "preview environment",
            vec![("sh.temps.environment", preview.to_string())],
            false,
            false,
        ),
        ("service", service(foreign_service), false, false),
        ("deleted service", service(GONE), false, false),
        (
            "deleted deployment",
            deployed(open, open_environment, GONE),
            false,
            false,
        ),
        (
            "deleted project",
            vec![("sh.temps.project_id", deleted.to_string())],
            false,
            false,
        ),
        (
            "unreadable project",
            vec![("sh.temps.project_id", "open".to_string())],
            false,
            false,
        ),
        (
            "of Temps itself",
            vec![("sh.temps.managed", "true".to_string())],
            false,
            false,
        ),
        (
            "old database",
            vec![("temps.service_type", "postgres".to_string())],
            false,
            false,
        ),
    ];
    let run = Utc::now().timestamp_micros();
    let mut containers = Vec::new();
    for (index, (case, labels, member, key)) in cases.into_iter().enumerate() {
        let name = format!("temps-import-test-{run}-{index}");
        let labels = labels
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect();
        let id = sleeping_container(&docker, &image, &name, labels).await;
        containers.push((case, id, name, member, key));
    }
    let router = router(
        db.clone(),
        closed,
        temps_core::DockerHandle::available(Arc::new(docker.clone())),
    );

    let manager = manager(
        db.clone(),
        temps_core::DockerHandle::available(Arc::new(docker.clone())),
    );

    let checks = std::panic::AssertUnwindSafe(async {
        for (case, id, name, member, key) in &containers {
            assert!(is_listed(&router, caller(Role::Admin), id).await, "{case}");
            let listed = is_listed(&router, caller(Role::User), id).await;
            assert_eq!(listed, *member, "{case}");
            if *member {
                let (_, text) = import(&router, caller(Role::User), "adopted", name).await;
                assert!(text.contains("Password is required"), "{case}: {text}");
            } else {
                check_refused(&router, caller(Role::User), id, name, case).await;
            }
            for role in [Role::User, Role::Admin] {
                check_project_key(
                    &router,
                    &manager,
                    (role, open, closed),
                    (id, name),
                    *key,
                    case,
                )
                .await;
            }
        }
    })
    .catch_unwind()
    .await;
    for (_, id, ..) in &containers {
        let force = bollard::query_parameters::RemoveContainerOptionsBuilder::default()
            .force(true)
            .build();
        let _ = docker.remove_container(id, Some(force)).await;
    }
    if let Err(panic) = checks {
        std::panic::resume_unwind(panic);
    }
    let imported = external_services::Entity::find()
        .filter(external_services::Column::Name.eq("adopted"))
        .one(db.as_ref())
        .await
        .expect("read services");
    assert_eq!(imported, None);
}

#[tokio::test]
async fn a_deployment_token_neither_lists_nor_imports_containers() {
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let docker = temps_core::DockerHandle::disabled("control-plane", "container import test");
    let router = router(db, 2, docker);
    let token = AuthContext::new_deployment_token(
        1,
        None,
        None,
        9,
        "app-token".to_string(),
        vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
    );
    let uri = "/external-services/available-containers";
    let (status, _) = send(&router, token.clone(), "GET", uri, String::new()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = import(&router, token.clone(), "adopted", "some-container").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Should its permissions ever allow it, it is held to its own project.
    let reach = import_reach(&token, &Permission::ExternalServicesWrite, None)
        .await
        .expect("the token's reach is known");
    let only = Some(vec![1]);
    let expected = ImportReach::Projects {
        hidden: Vec::new(),
        only,
        user_id: None,
    };
    assert_eq!(reach, expected);
}
