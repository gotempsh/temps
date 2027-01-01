// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::dismiss_secret_suggestion_route::{
    app, insert_project, is_problem, test_database, untouchable_db,
};
use super::*;
use crate::handlers::domain_changes::require_domain_role;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{EntityTrait, PaginatorTrait};
use serde_json::json;
use temps_entities::{environment_domains, environments, TeamRole};
use tower::ServiceExt;

async fn send(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: serde_json::Value,
    auth: impl Into<Option<temps_auth::AuthContext>>,
) -> (StatusCode, HeaderMap, serde_json::Value) {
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
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, headers, body)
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

/// The hostname check narrows a member's role. It does not stop an instance
/// administrator, and a role that cannot be read stops everyone else.
#[tokio::test]
async fn changing_a_hostname_reads_the_role_of_whoever_it_restricts() {
    let viewer = role_checker(Some(TeamRole::Viewer));
    let admin = test_auth_context(temps_auth::Role::Admin);
    require_domain_role(viewer.as_ref(), &admin, 3)
        .await
        .expect("an instance administrator is not restricted by a project role");

    let unreadable = Some(checker(Err(())));
    let problem = require_domain_role(unreadable.as_ref(), &caller(), 3)
        .await
        .expect_err("a role that cannot be read allows nothing");
    assert_eq!(
        problem.into_response().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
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
