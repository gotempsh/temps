// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::dismiss_secret_suggestion_route::{
    app, insert_project, is_problem, test_database, untouchable_db,
};
use super::*;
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

/// Each route, a body it accepts, and the permission it takes.
fn routes() -> Vec<(&'static str, &'static str, serde_json::Value, &'static str)> {
    vec![
        (
            "POST",
            "environments/7/domains",
            json!({ "domain": "a.example.test", "is_primary": false }),
            "environments:write",
        ),
        (
            "DELETE",
            "environments/7/domains/9",
            json!({}),
            "environments:delete",
        ),
        (
            "PATCH",
            "environments/7/subdomain",
            json!({ "subdomain": "shop" }),
            "environments:write",
        ),
        (
            "POST",
            "environments/7/wake",
            json!({}),
            "environments:write",
        ),
        (
            "POST",
            "environments/7/sleep",
            json!({}),
            "environments:write",
        ),
        ("DELETE", "environments/7", json!({}), "environments:delete"),
        (
            "POST",
            "secrets",
            json!({ "key": "API_TOKEN", "value": "x" }),
            "environments:create",
        ),
        (
            "PUT",
            "secrets/5",
            json!({ "value": "y" }),
            "environments:write",
        ),
        ("DELETE", "secrets/5", json!({}), "environments:delete"),
    ]
}

/// A viewer changes nothing, a deployer creates and changes, and deleting
/// takes an admin. The refusal comes before the database is read: it has no
/// answer prepared, so a request that gets past the guard ends in an error of
/// another kind.
#[tokio::test]
async fn changing_an_environment_takes_a_project_role_that_includes_it() {
    for (method, path, body, permission) in routes() {
        let deletes = permission == "environments:delete";
        for (role, allowed) in [
            (Some(TeamRole::Viewer), false),
            (Some(TeamRole::Deployer), !deletes),
            (Some(TeamRole::Admin), true),
            (Some(TeamRole::Owner), true),
            // Shared with no team: the account or key alone decides.
            (None, true),
        ] {
            let case = format!("{method} {path} as {role:?}");
            let audit = Arc::new(RecordingAuditLogger::default());
            let (status, headers, answer) = send(
                app(untouchable_db(), audit.clone(), role_checker(role)),
                method,
                &format!("/projects/3/{path}"),
                body.clone(),
                caller(),
            )
            .await;
            assert!(
                audit.serialized_operations.lock().unwrap().is_empty(),
                "{case}"
            );
            if allowed {
                assert_eq!(
                    status,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "{case}: {answer}"
                );
                continue;
            }
            assert_eq!(status, StatusCode::FORBIDDEN, "{case}: {answer}");
            assert!(is_problem(&headers), "{case}");
            assert_eq!(answer["title"], "Project Permission Denied", "{case}");
            assert!(answer.to_string().contains(permission), "{case}: {answer}");
        }
    }
}

/// Without credentials, no route gets as far as the database.
#[tokio::test]
async fn changing_an_environment_takes_credentials() {
    let create = (
        "POST",
        "environments",
        json!({ "name": "staging", "branch": "develop" }),
        "environments:create",
    );
    for (method, path, body, _) in routes().into_iter().chain([create]) {
        let case = format!("{method} {path}");
        let audit = Arc::new(RecordingAuditLogger::default());
        let (status, _, answer) = send(
            app(untouchable_db(), audit.clone(), None),
            method,
            &format!("/projects/3/{path}"),
            body,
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
