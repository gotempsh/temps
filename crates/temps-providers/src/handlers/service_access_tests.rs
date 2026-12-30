// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Looking a service up by slug, reading the health of many services and
//! creating one follow the same access rules as the service list.

use super::container_import_tests::{
    caller, project, project_key, router_with, send, service_of, test_database, Closed, PASSWORD,
};
use axum::{http::StatusCode, Router};
use sea_orm::{
    sea_query::Expr, ActiveModelTrait, ColumnTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, IntoMockRow, MockDatabase, QueryFilter, Set,
};
use std::{collections::BTreeMap, sync::Arc};
use temps_auth::{AuthContext, Role};
use temps_entities::{external_services, project_services, users};

const OPEN: i32 = 1;
const CLOSED: i32 = 2;
/// The user `caller` signs in.
const CALLER: i32 = 42;

/// A team setup that cannot be read.
struct Unreadable;

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for Unreadable {
    async fn user_can_access_project(
        &self,
        _: i32,
        _: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Err("team access unavailable".into())
    }
    async fn hidden_project_ids(
        &self,
        _: i32,
    ) -> Result<Option<Vec<i32>>, Box<dyn std::error::Error + Send + Sync>> {
        Err("team access unavailable".into())
    }
}

fn router(
    db: &Arc<DatabaseConnection>,
    checker: impl temps_core::ProjectAccessChecker + 'static,
) -> Router {
    let docker = temps_core::DockerHandle::disabled("control-plane", "service access test");
    router_with(db.clone(), Arc::new(checker), docker)
}

fn deployment_token(project_id: i32) -> AuthContext {
    AuthContext::new_deployment_token(
        project_id,
        None,
        None,
        9,
        "app-token".to_string(),
        vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
    )
}

/// Credentials that are for one project and call none of these routes.
fn project_credentials(project_id: i32) -> [AuthContext; 3] {
    [
        deployment_token(project_id),
        project_key(Role::User, project_id),
        project_key(Role::Admin, project_id),
    ]
}

async fn get(router: &Router, auth: AuthContext, uri: &str) -> (StatusCode, serde_json::Value) {
    let (status, mut body) = send(router, auth, "GET", uri, String::new()).await;
    // Two equal problems differ in when they happened.
    if let Some(problem) = body.as_object_mut() {
        problem.remove("timestamp");
    }
    (status, body)
}

fn service(id: i32, slug: &str) -> external_services::Model {
    let now = chrono::Utc::now();
    let encryption = temps_core::EncryptionService::new_from_password(PASSWORD);
    external_services::Model {
        id,
        name: slug.to_string(),
        service_type: "postgres".to_string(),
        version: None,
        status: "running".to_string(),
        created_at: now,
        updated_at: now,
        slug: Some(slug.to_string()),
        config: Some(encryption.encrypt_string("{}").unwrap()),
        node_id: None,
        topology: "standalone".to_string(),
        error_message: None,
        health_status: Some("operational".to_string()),
        last_health_check_at: None,
        last_health_error: None,
        consecutive_health_failures: 0,
        health_metadata: None,
        metrics_enabled: false,
        default_backup_provisioned: false,
        container_name: None,
        created_by_user_id: None,
        continuous_archive_s3_source_id: None,
        continuous_archive_pinned_at: None,
        workload_mode: Default::default(),
        log_ingest_lines_per_sec: None,
        log_ingest_kib_per_sec: None,
        healthcheck_interval_secs: None,
        healthcheck_start_interval_secs: None,
        healthcheck_start_period_secs: None,
        healthcheck_timeout_secs: None,
        healthcheck_retries: None,
        claim_token: None,
        claim_heartbeat_at: None,
        requested_members: None,
    }
}

fn link(service_id: i32, project_id: i32) -> project_services::Model {
    let now = chrono::Utc::now();
    project_services::Model {
        id: 1,
        project_id,
        service_id,
        database_provisioning_mode: "project_environment".to_string(),
        custom_database_name: None,
        env_aliases: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    }
}

/// A database that finds the service `team-db`, linked to `project_id`. Every
/// row reads as the service and as its link, whichever is asked for first.
fn found_service(project_id: i32) -> Arc<DatabaseConnection> {
    let service = service(17, "team-db").into_mock_row();
    let link = link(17, project_id).into_mock_row();
    let row: BTreeMap<String, sea_orm::Value> = link
        .into_column_value_tuples()
        .chain(service.into_column_value_tuples())
        .collect();
    Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![row]; 8])
            .into_connection(),
    )
}

fn no_answers() -> Arc<DatabaseConnection> {
    Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
}

/// The statements a mock database was sent.
fn statements(db: &DatabaseConnection) -> Vec<String> {
    let DatabaseConnection::MockDatabaseConnection(connection) = db else {
        panic!("not a mock database");
    };
    DatabaseConnection::MockDatabaseConnection(connection.clone())
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(ToString::to_string)
        .collect()
}

const BY_SLUG: &str = "/external-services/by-slug/team-db";

#[tokio::test]
async fn a_slug_answers_as_missing_when_the_service_is_not_the_callers() {
    let unknown = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<external_services::Model>::new()])
            .into_connection(),
    );
    let missing = get(
        &router(&unknown, Closed(CLOSED)),
        caller(Role::User),
        BY_SLUG,
    )
    .await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);

    let refused = get(
        &router(&found_service(CLOSED), Closed(CLOSED)),
        caller(Role::User),
        BY_SLUG,
    )
    .await;
    assert_eq!(refused, missing);
}

#[tokio::test]
async fn a_slug_finds_the_callers_own_service() {
    for (role, project_id) in [
        (Role::User, OPEN),
        (Role::Admin, OPEN),
        (Role::Admin, CLOSED),
    ] {
        let router = router(&found_service(project_id), Closed(CLOSED));
        let (status, body) = get(&router, caller(role.clone()), BY_SLUG).await;
        assert_eq!(status, StatusCode::OK, "{role:?}: {project_id}: {body}");
        assert_eq!(body["service"]["id"], 17);
    }
}

#[tokio::test]
async fn a_slug_is_not_reported_missing_when_access_cannot_be_checked() {
    let router = router(&found_service(OPEN), Unreadable);
    let (status, body) = get(&router, caller(Role::User), BY_SLUG).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}

/// Credentials for one project are refused before anything is looked up.
#[tokio::test]
async fn project_credentials_do_not_look_services_up() {
    for uri in [
        BY_SLUG,
        HEALTH,
        "/external-services/health-status-batch?ids=17",
    ] {
        for auth in project_credentials(OPEN) {
            let db = no_answers();
            let (status, body) = get(&router(&db, Closed(CLOSED)), auth, uri).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
            assert_eq!(statements(&db), Vec::<String>::new(), "{uri}");
        }
    }
}

const HEALTH: &str = "/external-services/health-status-batch";

#[tokio::test]
async fn service_health_takes_one_query_whatever_is_asked() {
    for (role, limited) in [(Role::User, true), (Role::Admin, false)] {
        for ids in [None, Some("17,18,999999")] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![service(17, "one"), service(18, "two")]])
                    .into_connection(),
            );
            let uri = match ids {
                Some(ids) => format!("{HEALTH}?ids={ids}"),
                None => HEALTH.to_string(),
            };
            let (status, body) =
                get(&router(&db, Closed(CLOSED)), caller(role.clone()), &uri).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["statuses"].as_array().map(Vec::len), Some(2));

            let sent = statements(&db);
            assert_eq!(sent.len(), 1, "{sent:?}");
            let by_access = sent[0].contains(r#""project_services"."project_id" NOT IN (2)"#)
                && sent[0].contains(r#""external_services"."created_by_user_id" = 42"#);
            assert_eq!(by_access, limited, "{role:?}: {}", sent[0]);
            let by_id = sent[0].contains(r#""external_services"."id" IN (17, 18, 999999)"#);
            assert_eq!(by_id, ids.is_some(), "{}", sent[0]);
        }
    }
}

#[tokio::test]
async fn service_health_is_refused_when_access_cannot_be_checked() {
    let db = no_answers();
    let (status, body) = get(&router(&db, Unreadable), caller(Role::User), HEALTH).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(statements(&db), Vec::<String>::new());
}

/// Nothing is written, or even read, for a caller that may not create a
/// service. A member and an administrator get past the access checks.
#[tokio::test]
async fn creating_a_service_follows_the_callers_projects() {
    let create = |auth: AuthContext, project_id: Option<i32>| async move {
        let db = no_answers();
        let body = serde_json::json!({
            "name": "new-db",
            "service_type": "postgres",
            "parameters": {},
            "project_id": project_id,
        });
        let router = router(&db, Closed(CLOSED));
        let uri = "/external-services";
        let (status, _) = send(&router, auth, "POST", uri, body.to_string()).await;
        (status, statements(&db).is_empty())
    };

    for project_id in [None, Some(OPEN), Some(CLOSED)] {
        for auth in project_credentials(OPEN) {
            let answer = create(auth, project_id).await;
            assert_eq!(answer, (StatusCode::FORBIDDEN, true), "{project_id:?}");
        }
    }
    let answer = create(caller(Role::User), Some(CLOSED)).await;
    assert_eq!(answer, (StatusCode::FORBIDDEN, true));
    let answer = create(caller(Role::Reader), None).await;
    assert_eq!(answer, (StatusCode::FORBIDDEN, true));

    for (role, project_id) in [
        (Role::User, None),
        (Role::User, Some(OPEN)),
        (Role::Admin, None),
        (Role::Admin, Some(CLOSED)),
    ] {
        let (status, untouched) = create(caller(role.clone()), project_id).await;
        assert_ne!(status, StatusCode::FORBIDDEN, "{role:?}: {project_id:?}");
        assert!(!untouched, "{role:?}: {project_id:?}");
    }
}

async fn user(db: &DatabaseConnection, id: i32) {
    let now = chrono::Utc::now();
    users::ActiveModel {
        id: Set(id),
        name: Set(format!("User {id}")),
        email: Set(format!("user-{id}@example.com")),
        email_verified: Set(true),
        must_change_password: Set(false),
        mfa_enabled: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert user");
}

/// A service nobody has linked to a project yet.
async fn unlinked_service(
    db: &DatabaseConnection,
    name: &str,
    project_id: i32,
    creator: i32,
) -> i32 {
    let id = service_of(db, name, project_id).await;
    project_services::Entity::delete_many()
        .filter(project_services::Column::ServiceId.eq(id))
        .exec(db)
        .await
        .expect("unlink service");
    external_services::Entity::update_many()
        .col_expr(
            external_services::Column::CreatedByUserId,
            Expr::value(creator),
        )
        .filter(external_services::Column::Id.eq(id))
        .exec(db)
        .await
        .expect("record the creator");
    id
}

fn sorted_ids(entries: &serde_json::Value, key: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = entries
        .as_array()
        .expect("a list")
        .iter()
        .map(|entry| entry[key].as_i64().expect("an id"))
        .collect();
    ids.sort_unstable();
    ids
}

/// The list, the health of many services and the look-up by slug agree on
/// which services a caller has.
#[tokio::test]
async fn slugs_and_health_show_the_services_of_the_callers_list() {
    let Some(test_db) = test_database("service access").await else {
        return;
    };
    let db = test_db.connection_arc();
    let open = project(db.as_ref(), "open").await;
    let closed = project(db.as_ref(), "closed").await;
    user(db.as_ref(), CALLER).await;
    user(db.as_ref(), CALLER + 1).await;

    let shared = service_of(db.as_ref(), "shared-db", closed).await;
    project_services::ActiveModel {
        project_id: Set(open),
        service_id: Set(shared),
        database_provisioning_mode: Set("project_environment".to_string()),
        env_aliases: Set(serde_json::json!({})),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("link the shared service");
    let services = [
        (
            "open-db",
            service_of(db.as_ref(), "open-db", open).await,
            true,
        ),
        ("shared-db", shared, true),
        (
            "own-new-db",
            unlinked_service(db.as_ref(), "own-new-db", open, CALLER).await,
            true,
        ),
        (
            "closed-db",
            service_of(db.as_ref(), "closed-db", closed).await,
            false,
        ),
        (
            "other-new-db",
            unlinked_service(db.as_ref(), "other-new-db", open, CALLER + 1).await,
            false,
        ),
    ];
    let router = router(&db, Closed(closed));

    for (role, everything) in [(Role::User, false), (Role::Admin, true)] {
        let mut expected: Vec<i64> = services
            .iter()
            .filter(|(_, _, member)| everything || *member)
            .map(|(_, id, _)| i64::from(*id))
            .collect();
        expected.sort_unstable();

        let (status, list) = get(&router, caller(role.clone()), "/external-services").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(sorted_ids(&list, "id"), expected, "{role:?}: list");

        let every_id = services
            .iter()
            .map(|(_, id, _)| id.to_string())
            .chain(["999999".to_string()])
            .collect::<Vec<_>>()
            .join(",");
        for uri in [HEALTH.to_string(), format!("{HEALTH}?ids={every_id}")] {
            let (status, health) = get(&router, caller(role.clone()), &uri).await;
            assert_eq!(status, StatusCode::OK, "{health}");
            let shown = sorted_ids(&health["statuses"], "service_id");
            assert_eq!(shown, expected, "{role:?}: {uri}");
        }

        for (slug, id, _) in services {
            let uri = format!("/external-services/by-slug/{slug}");
            let (status, body) = get(&router, caller(role.clone()), &uri).await;
            if expected.contains(&i64::from(id)) {
                assert_eq!(status, StatusCode::OK, "{role:?}: {slug}: {body}");
                assert_eq!(body["service"]["id"], id);
            } else {
                let uri = "/external-services/by-slug/no-such-db";
                let (_, missing) = get(&router, caller(role.clone()), uri).await;
                let missing = missing.to_string().replace("no-such-db", slug);
                assert_eq!(status, StatusCode::NOT_FOUND, "{role:?}: {slug}");
                assert_eq!(body.to_string(), missing, "{role:?}: {slug}");
            }
        }
    }
}
