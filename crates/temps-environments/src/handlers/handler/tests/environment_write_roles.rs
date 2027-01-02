// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::container_exec_setting_route::insert_environment;
use super::dismiss_secret_suggestion_route::{
    app, app_with_waker, insert_project, is_problem, test_database, untouchable_db,
};
use super::*;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, PaginatorTrait,
    QueryFilter, QuerySelect, Set, Statement, TransactionTrait,
};
use serde_json::json;
use temps_core::problemdetails::{PermissionDenialKind, PermissionDenialMarker};
use temps_entities::{environment_domains, environments, TeamRole};
use tower::ServiceExt;

async fn send(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: serde_json::Value,
    auth: impl Into<Option<temps_auth::AuthContext>>,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let response = respond(app, method, uri, body, auth).await;
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, headers, body)
}

async fn respond(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: serde_json::Value,
    auth: impl Into<Option<temps_auth::AuthContext>>,
) -> axum::response::Response {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "environment-write-roles-test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://cp.example.test".to_string(),
        scheme: "https".to_string(),
        host: "cp.example.test".to_string(),
        is_secure: true,
    });
    if let Some(auth) = auth.into() {
        request.extensions_mut().insert(auth);
    }
    app.oneshot(request).await.unwrap()
}

/// A caller whose key holds every environment permission, so that only the
/// project role is left to decide.
fn caller() -> temps_auth::AuthContext {
    test_api_key_context(vec![
        Permission::EnvironmentsCreate,
        Permission::EnvironmentsWrite,
        Permission::EnvironmentsDelete,
    ])
}

fn role_checker(role: Option<TeamRole>) -> Option<Arc<dyn temps_core::ProjectAccessChecker>> {
    Some(checker(Ok(role.map(temps_teams::fixed_role_permissions))))
}

/// A route that changes something, and what the project role must include.
struct Write {
    method: &'static str,
    path: &'static str,
    body: serde_json::Value,
    permission: &'static str,
    /// What a deployer lacks for it, if anything.
    deployer_lacks: Option<&'static str>,
}

fn writes() -> Vec<Write> {
    let write = |method, path, body, permission, deployer_lacks| Write {
        method,
        path,
        body,
        permission,
        deployer_lacks,
    };
    let (creates, changes, deletes) = (
        "environments:create",
        "environments:write",
        "environments:delete",
    );
    let domains = Some("domains:write");
    let new_environment = json!({ "name": "staging", "branch": "develop" });
    let domain = json!({ "domain": "a.example.test", "is_primary": false });
    let subdomain = json!({ "subdomain": "shop" });
    let secret = json!({ "key": "API_TOKEN", "value": "x" });
    let none = || json!({});
    vec![
        write("POST", "environments", new_environment, creates, None),
        write("DELETE", "environments/7", none(), deletes, Some(deletes)),
        write("POST", "environments/7/domains", domain, changes, domains),
        write(
            "DELETE",
            "environments/7/domains/9",
            none(),
            deletes,
            Some(deletes),
        ),
        write(
            "PATCH",
            "environments/7/subdomain",
            subdomain,
            changes,
            domains,
        ),
        write("POST", "environments/7/wake", none(), changes, None),
        write("POST", "environments/7/sleep", none(), changes, None),
        write("POST", "secrets", secret, creates, None),
        write("PUT", "secrets/5", json!({ "value": "y" }), changes, None),
        write("DELETE", "secrets/5", none(), deletes, Some(deletes)),
    ]
}

/// The ones that change where the environment is reached.
fn hostname_changes() -> Vec<Write> {
    let changes: Vec<_> = writes()
        .into_iter()
        .filter(|write| write.path.contains("/domains") || write.path.ends_with("/subdomain"))
        .collect();
    assert_eq!(changes.len(), 3);
    changes
}

/// A viewer changes nothing. A deployer creates and changes, but deleting and
/// changing public hostnames take an admin. The refusal comes before the
/// database is read: it has no answer prepared, so a request that gets past
/// the guards ends in an error of another kind.
#[tokio::test]
async fn changing_an_environment_takes_a_project_role_that_includes_it() {
    for write in writes() {
        for (role, lacks) in [
            (Some(TeamRole::Viewer), Some(write.permission)),
            (Some(TeamRole::Deployer), write.deployer_lacks),
            (Some(TeamRole::Admin), None),
            (Some(TeamRole::Owner), None),
            // Shared with no team: the account or key alone decides.
            (None, None),
        ] {
            let case = format!("{} {} as {role:?}", write.method, write.path);
            let audit = Arc::new(RecordingAuditLogger::default());
            let (status, headers, answer) = send(
                app(untouchable_db(), audit.clone(), role_checker(role)),
                write.method,
                &format!("/projects/3/{}", write.path),
                write.body.clone(),
                caller(),
            )
            .await;
            assert!(
                audit.serialized_operations.lock().unwrap().is_empty(),
                "{case}"
            );
            let Some(lacks) = lacks else {
                assert_eq!(
                    status,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "{case}: {answer}"
                );
                assert_ne!(answer["title"], "Project Permission Check Failed", "{case}");
                continue;
            };
            assert_eq!(status, StatusCode::FORBIDDEN, "{case}: {answer}");
            assert!(is_problem(&headers), "{case}");
            assert_eq!(answer["title"], "Project Permission Denied", "{case}");
            assert_eq!(answer["required_permission"], lacks, "{case}: {answer}");
        }
    }
}

/// A membership resolver can give a member any part of what the team was
/// granted, so a role may change and delete environments and still not touch
/// domains. Each refusal is marked, which is what puts it in the audit log.
#[tokio::test]
async fn every_hostname_change_takes_a_role_that_includes_domains() {
    let environments_only = vec![
        Permission::EnvironmentsCreate,
        Permission::EnvironmentsWrite,
        Permission::EnvironmentsDelete,
    ];
    for write in hostname_changes() {
        let case = format!("{} {}", write.method, write.path);
        let response = respond(
            app(
                untouchable_db(),
                Arc::new(RecordingAuditLogger::default()),
                Some(checker(Ok(Some(environments_only.clone())))),
            ),
            write.method,
            &format!("/projects/3/{}", write.path),
            write.body,
            caller(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
        let marker = response.extensions().get::<PermissionDenialMarker>();
        let marker = marker.unwrap_or_else(|| panic!("{case}: the refusal is not marked"));
        assert_eq!(
            marker.kind(),
            PermissionDenialKind::ProjectPermission,
            "{case}"
        );
        assert_eq!(
            marker.required_permission(),
            Some("domains:write"),
            "{case}"
        );
    }
}

/// The hostname check narrows a member's role. It does not stop an instance
/// administrator, and a role that cannot be read stops everyone else.
#[tokio::test]
async fn changing_a_hostname_reads_the_role_of_whoever_it_restricts() {
    let unreadable = Some(checker(Err(())));
    for write in hostname_changes() {
        let case = format!("{} {}", write.method, write.path);
        for (auth, role, stopped) in [
            (
                test_auth_context(temps_auth::Role::Admin),
                role_checker(Some(TeamRole::Viewer)),
                false,
            ),
            (caller(), unreadable.clone(), true),
        ] {
            let (status, _, answer) = send(
                app(
                    untouchable_db(),
                    Arc::new(RecordingAuditLogger::default()),
                    role,
                ),
                write.method,
                &format!("/projects/3/{}", write.path),
                write.body.clone(),
                auth,
            )
            .await;
            // Past the guards, the unprepared database ends it.
            assert_eq!(
                status,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{case}: {answer}"
            );
            assert_eq!(
                answer["title"] == "Project Permission Check Failed",
                stopped,
                "{case}: {answer}"
            );
        }
    }
}

/// Without credentials, no route gets as far as the database.
#[tokio::test]
async fn changing_an_environment_takes_credentials() {
    for write in writes() {
        let case = format!("{} {}", write.method, write.path);
        let audit = Arc::new(RecordingAuditLogger::default());
        let (status, _, answer) = send(
            app(untouchable_db(), audit.clone(), None),
            write.method,
            &format!("/projects/3/{}", write.path),
            write.body,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}: {answer}");
        assert!(
            audit.serialized_operations.lock().unwrap().is_empty(),
            "{case}"
        );
    }
}

/// Creating an environment and changing its domains are audit-logged, each
/// with what it touched.
#[tokio::test]
async fn a_new_environment_and_its_domain_changes_are_audit_logged() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let audit = Arc::new(RecordingAuditLogger::default());
    let app = app(
        test_db.connection_arc(),
        audit.clone(),
        role_checker(Some(TeamRole::Admin)),
    );
    let environments = format!("/projects/{project_id}/environments");

    let (status, _, environment) = send(
        app.clone(),
        "POST",
        &environments,
        json!({ "name": "staging", "branch": "develop" }),
        caller(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{environment}");

    let domains = format!("{environments}/{}/domains", environment["id"]);
    let (status, _, domain) = send(
        app.clone(),
        "POST",
        &domains,
        json!({ "domain": "staging.example.test", "is_primary": false }),
        caller(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{domain}");

    // Asking again changes nothing, so it is nobody's change.
    let (status, _, repeated) = send(
        app.clone(),
        "POST",
        &domains,
        json!({ "domain": "staging.example.test", "is_primary": false }),
        caller(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{repeated}");
    assert_eq!(repeated["id"], domain["id"]);

    // Another domain of the environment, which the deletion must leave alone.
    let environment_id = i32::try_from(environment["id"].as_i64().unwrap()).unwrap();
    let neighbour = insert_domain(&test_db, environment_id, "other.example.test").await;

    let (status, _, body) = send(
        app,
        "DELETE",
        &format!("{domains}/{}", domain["id"]),
        json!({}),
        caller(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let domain_id = i32::try_from(domain["id"].as_i64().unwrap()).unwrap();
    let left = environment_domains::Entity::find_by_id(domain_id)
        .count(test_db.connection())
        .await
        .unwrap();
    assert_eq!(left, 0);
    let neighbours = environment_domains::Entity::find_by_id(neighbour)
        .count(test_db.connection())
        .await
        .unwrap();
    assert_eq!(neighbours, 1, "another domain went with it");

    let recorded = audit.serialized_operations.lock().unwrap().clone();
    let operations: Vec<&str> = recorded.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        operations,
        [
            "ENVIRONMENT_CREATED",
            "ENVIRONMENT_DOMAIN_ADDED",
            "ENVIRONMENT_DOMAIN_DELETED"
        ]
    );
    for (kind, entry) in &recorded {
        let entry: serde_json::Value = serde_json::from_str(entry).unwrap();
        assert_eq!(entry["project_id"], project_id, "{kind}");
        assert_eq!(entry["environment_id"], environment["id"], "{kind}");
        assert_eq!(entry["context"]["user_id"], 1, "{kind}");
        if kind == "ENVIRONMENT_CREATED" {
            assert_eq!(entry["environment_name"], "staging");
            assert_eq!(entry["branch"], "develop");
        } else {
            assert_eq!(entry["domain"], "staging.example.test", "{kind}");
            assert_eq!(entry["domain_id"], domain["id"], "{kind}");
        }
    }
}

async fn insert_domain(
    test_db: &temps_test_utils::TestDatabase,
    environment_id: i32,
    domain: &str,
) -> i32 {
    environment_domains::ActiveModel {
        environment_id: Set(environment_id),
        domain: Set(domain.to_string()),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(test_db.connection())
    .await
    .unwrap()
    .id
}

/// The answer of `request`, which meets a row that `change` has locked.
/// `change` is committed once PostgreSQL says that somebody waits for it, so a
/// slow machine cannot let the request start after the change is done.
async fn held_up_by<F: std::future::Future>(
    test_db: &temps_test_utils::TestDatabase,
    change: sea_orm::DatabaseTransaction,
    request: F,
) -> F::Output {
    held_up_by_while(test_db, change, || {}, request).await
}

/// [`held_up_by`], with something that happens while the request waits.
async fn held_up_by_while<F: std::future::Future>(
    test_db: &temps_test_utils::TestDatabase,
    change: sea_orm::DatabaseTransaction,
    meanwhile: impl FnOnce(),
    request: F,
) -> F::Output {
    let pid: i32 = change
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "pid")
        .unwrap();
    let held_up = async {
        let waiting = Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            [pid.into()],
        );
        while test_db
            .connection()
            .query_one(waiting.clone())
            .await
            .unwrap()
            .is_none()
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::pin!(request);
    tokio::select! {
        _ = &mut request => panic!("answered before the change was done"),
        held = tokio::time::timeout(std::time::Duration::from_secs(30), held_up) => {
            held.expect("the request never met the change");
        }
    }
    meanwhile();
    change.commit().await.unwrap();
    request.await
}

/// Two people can remove the same domain at once. Only the request that
/// removed it made a change; the other finds nothing to remove.
#[tokio::test]
async fn a_domain_another_request_just_removed_is_not_logged_as_removed_again() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let environment_id = insert_environment(&test_db, project_id).await;
    let domain_id = insert_domain(&test_db, environment_id, "a.example.test").await;
    let audit = Arc::new(RecordingAuditLogger::default());

    let first = test_db.connection().begin().await.unwrap();
    environment_domains::Entity::delete_by_id(domain_id)
        .exec(&first)
        .await
        .unwrap();
    let uri = format!("/projects/{project_id}/environments/{environment_id}/domains/{domain_id}");
    let second = app(test_db.connection_arc(), audit.clone(), None);
    let second = send(second, "DELETE", &uri, json!({}), caller());
    let (status, _, body) = held_up_by(&test_db, first, second).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        body["detail"],
        format!("Domain {domain_id} not found in environment {environment_id}")
    );
    assert!(audit.serialized_operations.lock().unwrap().is_empty());
}

/// Changing the subdomain renames the row of the generated hostname. A
/// deletion that meets a rename removes the new name, and says so.
#[tokio::test]
async fn deleting_a_domain_that_is_being_renamed_logs_the_name_it_removed() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let environment_id = insert_environment(&test_db, project_id).await;
    let domain_id = insert_domain(&test_db, environment_id, "old.example.test").await;
    let audit = Arc::new(RecordingAuditLogger::default());

    let rename = test_db.connection().begin().await.unwrap();
    environment_domains::ActiveModel {
        id: Set(domain_id),
        domain: Set("new.example.test".to_string()),
        ..Default::default()
    }
    .update(&rename)
    .await
    .unwrap();
    let uri = format!("/projects/{project_id}/environments/{environment_id}/domains/{domain_id}");
    let deletion = app(test_db.connection_arc(), audit.clone(), None);
    let deletion = send(deletion, "DELETE", &uri, json!({}), caller());
    let (status, _, body) = held_up_by(&test_db, rename, deletion).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let recorded = audit.serialized_operations.lock().unwrap().clone();
    let [(kind, entry)] = recorded.as_slice() else {
        panic!("one entry for one deletion: {recorded:?}");
    };
    assert_eq!(kind, "ENVIRONMENT_DOMAIN_DELETED");
    let entry: serde_json::Value = serde_json::from_str(entry).unwrap();
    assert_eq!(entry["domain"], "new.example.test");
}

/// An approved restore on another branch meets another transaction's claim on
/// the same hostname, or a retried deletion that holds the environment, and
/// its time runs out while it waits. Its request is recorded as interrupted by
/// then, so it must not be made after all.
#[tokio::test]
async fn an_approved_restore_still_waiting_when_its_time_is_over_is_not_made() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let environment_id = insert_environment(&test_db, project_id).await;
    let deleted = environments::ActiveModel {
        id: Set(environment_id),
        branch: Set(Some("main".to_string())),
        deleted_at: Set(Some(chrono::Utc::now())),
        ..Default::default()
    }
    .update(test_db.connection())
    .await
    .unwrap();
    let config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgres://localhost/test".to_string(),
        None,
        None,
    )
    .unwrap();
    let service = crate::services::environment_service::EnvironmentService::new(
        test_db.connection_arc(),
        Arc::new(temps_config::ConfigService::new(
            Arc::new(config),
            test_db.connection_arc(),
        )),
    );
    let restore = |approved: &temps_core::ApprovedChange| {
        service.create_new_environment_checked(
            project_id,
            deleted.name.clone(),
            "release".to_string(),
            None,
            crate::RestoreOnBranch::Cleared(temps_core::Clearance::approved(approved)),
        )
    };
    let approval = || {
        temps_core::ApprovedChange::new(41, "change_project_source").with_precondition(Some(
            crate::services::environment_service::settings_fingerprint(&deleted),
        ))
    };
    let claim = || async {
        let claim = test_db.connection().begin().await.unwrap();
        environments::claim_subdomain(&claim, &deleted.subdomain, &[])
            .await
            .unwrap();
        claim
    };
    let deletion = || async {
        let deletion = test_db.connection().begin().await.unwrap();
        environments::Entity::find_by_id(environment_id)
            .lock_exclusive()
            .one(&deletion)
            .await
            .unwrap();
        deletion
    };

    for deleting in [true, false] {
        // One at a time: the restore needs both.
        let held = if deleting {
            deletion().await
        } else {
            claim().await
        };
        let late = approval();
        let over = || assert!(late.run().end(), "the restore has not started");
        let refused = held_up_by_while(&test_db, held, over, restore(&late)).await;
        let problem = temps_core::problemdetails::Problem::from(refused.expect_err("too late"));
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "APPROVAL_RUN_ENDED");
        let now = environments::Entity::find_by_id(environment_id)
            .one(test_db.connection())
            .await
            .unwrap();
        assert_eq!(now, Some(deleted.clone()), "nothing was changed");
    }

    // The same wait, in time.
    let in_time = approval();
    let restored = held_up_by(&test_db, claim().await, restore(&in_time)).await;
    let restored = restored.expect("approved, and in time").environment;
    assert_eq!(restored.id, environment_id);
    assert_eq!(restored.branch.as_deref(), Some("release"));
    assert!(!in_time.run().end(), "it is made already");
}

/// A stopped restore keeps the project's row until PostgreSQL has answered the
/// wait it was stopped in, so that wait has a limit.
#[tokio::test]
async fn an_approved_change_does_not_wait_for_a_lock_for_ever() {
    let Some(test_db) = test_database().await else {
        return;
    };
    // One connection, so that every look below is at the same session.
    let mut options = temps_database::connect_options(test_db.database_url.clone());
    options.max_connections(1).min_connections(1);
    let db = sea_orm::Database::connect(options).await.unwrap();
    async fn limit(db: &impl ConnectionTrait) -> String {
        let limit = Statement::from_string(DatabaseBackend::Postgres, "SHOW lock_timeout");
        let row = db.query_one(limit).await.unwrap().unwrap();
        row.try_get::<String>("", "lock_timeout").unwrap()
    }
    let approved = || {
        temps_core::Clearance::approved(&temps_core::ApprovedChange::new(
            41,
            "change_project_source",
        ))
    };

    // None, a shorter and a longer one than an approved change is given.
    for (configured, expected) in [("0", "1min"), ("5s", "5s"), ("5min", "1min")] {
        db.execute_unprepared(&format!("SET lock_timeout = '{configured}'"))
            .await
            .unwrap();
        let started = approved();
        started.start().unwrap();
        for (clearance, expected) in [
            (approved(), expected),
            // Nobody stops these, so they wait as the database is set to.
            (started, configured),
            (temps_core::Clearance::Settled, configured),
        ] {
            let change = temps_entities::approval_settings::begin_cleared(&db, &clearance)
                .await
                .unwrap();
            assert_eq!(
                limit(&change).await,
                expected,
                "{configured}, {clearance:?}"
            );
            change.commit().await.unwrap();
            // The connection goes back to the pool as it was.
            assert_eq!(limit(&db).await, configured);
        }
    }
}

/// A client generated from the API description can tell a refusal apart from
/// other errors only if the description names it.
#[test]
fn every_change_documents_its_refusals() {
    let description = serde_json::to_value(ApiDoc::openapi()).unwrap();
    let mut documented = 0;
    for write in writes() {
        let path = format!("/projects/{{project_id}}/{}", write.path);
        let shape = |path: &str| {
            path.split('/')
                .map(|part| match part.parse::<i32>() {
                    Ok(_) => "{}".to_string(),
                    Err(_) if part.starts_with('{') => "{}".to_string(),
                    Err(_) => part.to_string(),
                })
                .collect::<Vec<_>>()
        };
        for (route, operations) in description["paths"].as_object().unwrap() {
            let operation = &operations[write.method.to_lowercase()];
            if shape(route) != shape(&path) || operation.is_null() {
                continue;
            }
            for status in ["401", "403"] {
                assert!(
                    operation["responses"][status].is_object(),
                    "{} {route} does not document {status}",
                    write.method
                );
            }
            documented += 1;
        }
    }
    assert_eq!(documented, writes().len());
}

/// Creating an environment under a deleted one's name brings that one back,
/// with its variables and secrets, so the log does not call it a new one.
#[tokio::test]
async fn bringing_back_a_deleted_environment_is_logged_as_a_restore() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let environment_id = insert_environment(&test_db, project_id).await;
    environments::ActiveModel {
        id: Set(environment_id),
        branch: Set(Some("main".to_string())),
        deleted_at: Set(Some(chrono::Utc::now())),
        ..Default::default()
    }
    .update(test_db.connection())
    .await
    .unwrap();
    let audit = Arc::new(RecordingAuditLogger::default());

    let (status, _, body) = send(
        app(test_db.connection_arc(), audit.clone(), None),
        "POST",
        &format!("/projects/{project_id}/environments"),
        json!({ "name": "production", "branch": "develop" }),
        caller(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["id"], environment_id);

    let recorded = audit.serialized_operations.lock().unwrap().clone();
    let [(kind, entry)] = recorded.as_slice() else {
        panic!("one entry for one restore: {recorded:?}");
    };
    assert_eq!(kind, "ENVIRONMENT_RESTORED");
    let entry: serde_json::Value = serde_json::from_str(entry).unwrap();
    assert_eq!(entry["environment_id"], environment_id);
    assert_eq!(entry["branch"], "develop");
    assert_eq!(entry["previous_branch"], "main");
}

/// Wakes an environment and puts it to sleep as the container manager does,
/// without containers.
struct DatabaseWaker(Arc<temps_database::DbConnection>);

impl DatabaseWaker {
    async fn set_sleeping(
        &self,
        environment_id: i32,
        sleeping: bool,
    ) -> Result<(), sea_orm::DbErr> {
        environments::ActiveModel {
            id: Set(environment_id),
            sleeping: Set(sleeping),
            ..Default::default()
        }
        .update(self.0.as_ref())
        .await
        .map(drop)
    }
}

#[temps_core::async_trait::async_trait]
impl temps_core::OnDemandWaker for DatabaseWaker {
    async fn wake_environment(
        &self,
        environment_id: i32,
        _wake_timeout_seconds: i32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.set_sleeping(environment_id, false).await?)
    }

    async fn sleep_environment(
        &self,
        environment_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        self.set_sleeping(environment_id, true).await?;
        Ok(true)
    }
}

#[tokio::test]
async fn a_deployer_wakes_an_environment_and_puts_it_to_sleep() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let environment_id = insert_environment(&test_db, project_id).await;
    for (action, sleeping, previous_state, new_state) in [
        ("wake", false, "sleeping", "awake"),
        ("sleep", true, "awake", "sleeping"),
    ] {
        // Past the pause between two changes of state. Saving the model would
        // set `updated_at` to now.
        environments::Entity::update_many()
            .set(environments::ActiveModel {
                sleeping: Set(!sleeping),
                updated_at: Set(chrono::Utc::now() - chrono::Duration::minutes(5)),
                ..Default::default()
            })
            .filter(environments::Column::Id.eq(environment_id))
            .exec(test_db.connection())
            .await
            .unwrap();
        let audit = Arc::new(RecordingAuditLogger::default());

        let (status, _, body) = send(
            app_with_waker(
                test_db.connection_arc(),
                audit.clone(),
                role_checker(Some(TeamRole::Deployer)),
                Some(Arc::new(DatabaseWaker(test_db.connection_arc()))),
            ),
            "POST",
            &format!("/projects/{project_id}/environments/{environment_id}/{action}"),
            json!({}),
            caller(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{action}: {body}");
        assert_eq!(body["id"], environment_id, "{action}");
        assert_eq!(body["sleeping"], sleeping, "{action}");

        let recorded = audit.serialized_operations.lock().unwrap().clone();
        let [(kind, entry)] = recorded.as_slice() else {
            panic!("one entry for one {action}: {recorded:?}");
        };
        assert_eq!(kind, "ENVIRONMENT_SLEEP_STATE_CHANGED", "{action}");
        let entry: serde_json::Value = serde_json::from_str(entry).unwrap();
        assert_eq!(entry["environment_id"], environment_id, "{action}");
        assert_eq!(entry["previous_state"], previous_state, "{action}");
        assert_eq!(entry["new_state"], new_state, "{action}");
    }
}

/// The environment exists by the time it is logged, so a failed log entry does
/// not turn the answer into an error.
#[tokio::test]
async fn an_environment_is_created_even_if_its_audit_entry_fails() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let audit = Arc::new(RecordingAuditLogger {
        fail: true,
        ..Default::default()
    });
    let (status, _, body) = send(
        app(test_db.connection_arc(), audit, None),
        "POST",
        &format!("/projects/{project_id}/environments"),
        json!({ "name": "staging", "branch": "develop" }),
        caller(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let stored = environments::Entity::find()
        .count(test_db.connection())
        .await
        .unwrap();
    assert_eq!(stored, 1);
}

/// An audit log that is slow to answer: it reports that it was called, and
/// records once released.
#[derive(Default)]
struct SlowAuditLogger {
    called: tokio::sync::Notify,
    release: tokio::sync::Notify,
    recorded: tokio::sync::Notify,
}

#[temps_core::async_trait::async_trait]
impl AuditLogger for SlowAuditLogger {
    async fn create_audit_log(&self, _: &dyn AuditOperation) -> temps_core::AuditResult<()> {
        self.called.notify_one();
        self.release.notified().await;
        self.recorded.notify_one();
        Ok(())
    }
}

/// The environment is saved before it is logged, so a client that leaves in
/// between must not take the log entry with it.
#[tokio::test]
async fn a_change_is_audit_logged_after_its_client_disconnects() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let audit = Arc::new(SlowAuditLogger::default());
    let uri = format!("/projects/{project_id}/environments");
    let mut request = Box::pin(send(
        app(test_db.connection_arc(), audit.clone(), None),
        "POST",
        &uri,
        json!({ "name": "staging", "branch": "develop" }),
        caller(),
    ));
    tokio::select! {
        (status, _, body) = &mut request => panic!("answered before it was logged: {status} {body}"),
        _ = audit.called.notified() => {}
    }
    drop(request);
    audit.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), audit.recorded.notified())
        .await
        .expect("the change must still be logged");
}
