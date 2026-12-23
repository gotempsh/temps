// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /projects/{project_id}/env-vars/values`, through the router: who may
//! reveal every regular value at once, what the response and its audit record
//! carry, and that nothing is returned when the record cannot be written.

use super::dismiss_secret_suggestion_route::{
    app, insert_project, insert_variable, is_problem, test_database, untouchable_db, ENCRYPTION_KEY,
};
use super::*;
use crate::services::EnvVarService;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{ActiveModelTrait, DatabaseBackend, MockDatabase, Set};
use temps_core::EncryptionService;
use temps_entities::{preset::Preset, projects};
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

/// `GET /projects/{project_id}/env-vars/values`, with the request
/// metadata the reveal's audit record needs.
async fn reveal_values(
    app: axum::Router,
    uri: &str,
    auth: Option<temps_auth::AuthContext>,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "bulk-reveal-test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://cp.example.test".to_string(),
        scheme: "https".to_string(),
        host: "cp.example.test".to_string(),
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

async fn insert_keyed_variable(
    test_db: &TestDatabase,
    project_id: i32,
    key: &str,
    value: &str,
    is_secret: bool,
) -> i32 {
    EnvVarService::new(
        test_db.connection_arc(),
        Arc::new(EncryptionService::new(ENCRYPTION_KEY).unwrap()),
    )
    .create_environment_variable(
        project_id,
        vec![],
        key.to_string(),
        value.to_string(),
        false,
        is_secret,
    )
    .await
    .unwrap()
    .id
}

/// The bulk reveal is refused before anything is read: without a
/// token, for a caller who may only see that variables exist, and for
/// a project viewer whose instance role alone would allow it.
#[tokio::test]
async fn bulk_reveal_needs_the_reveal_permission_and_reads_nothing_otherwise() {
    let uri = "/projects/3/env-vars/values";
    let refused = [
        (None, None, StatusCode::UNAUTHORIZED),
        (
            Some(test_auth_context(temps_auth::Role::Reader)),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            Some(test_api_key_context(vec![Permission::EnvironmentsRead])),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            Some(test_auth_context(temps_auth::Role::User)),
            Some(checker(Ok(Some(project_viewer())))),
            StatusCode::FORBIDDEN,
        ),
    ];
    for (auth, project_checker, expected) in refused {
        let audit = Arc::new(RecordingAuditLogger::default());
        let (status, headers, body) = reveal_values(
            app(untouchable_db(), audit.clone(), project_checker),
            uri,
            auth,
        )
        .await;
        assert_eq!(status, expected, "{body}");
        if expected == StatusCode::FORBIDDEN {
            assert!(is_problem(&headers), "403 must be Problem Details");
        }
        assert!(audit.serialized_operations.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn bulk_reveal_of_a_missing_project_is_a_404_naming_it() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<temps_entities::projects::Model>::new()])
        .into_connection();
    let audit = Arc::new(RecordingAuditLogger::default());
    let (status, headers, body) = reveal_values(
        app(Arc::new(db), audit.clone(), None),
        "/projects/999/env-vars/values",
        Some(test_auth_context(temps_auth::Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(is_problem(&headers));
    assert!(body["detail"].as_str().unwrap().contains("999"), "{body}");
    assert!(audit.serialized_operations.lock().unwrap().is_empty());
}

/// One request returns every regular value of the project, names the
/// marked secrets without their values, is not cached, and writes one
/// audit record that lists the keys and never a value. Another
/// project's variables are not included.
#[tokio::test]
async fn bulk_reveal_returns_regular_values_and_audits_once() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let api_url =
        insert_keyed_variable(&test_db, project_id, "API_URL", "https://api.test", false).await;
    let db_url = insert_keyed_variable(
        &test_db,
        project_id,
        "DATABASE_URL",
        "postgres://app:hunter2@db/app",
        false,
    )
    .await;
    insert_keyed_variable(&test_db, project_id, "STRIPE_KEY", "sk-write-only", true).await;
    let other_project = projects::ActiveModel {
        name: Set("Other".to_string()),
        slug: Set("other".to_string()),
        repo_name: Set("other".to_string()),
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
    insert_keyed_variable(&test_db, other_project, "OTHER_TOKEN", "not-yours", false).await;

    let audit = Arc::new(RecordingAuditLogger::default());
    let (status, headers, body) = reveal_values(
        app(test_db.connection_arc(), audit.clone(), None),
        &format!("/projects/{project_id}/env-vars/values"),
        Some(test_auth_context(temps_auth::Role::User)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        headers
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let variables = body["variables"].as_array().unwrap();
    let pairs: Vec<(&str, &str)> = variables
        .iter()
        .map(|v| (v["key"].as_str().unwrap(), v["value"].as_str().unwrap()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("API_URL", "https://api.test"),
            ("DATABASE_URL", "postgres://app:hunter2@db/app"),
        ]
    );
    assert_eq!(variables[0]["id"], api_url);
    assert!(variables[0]["created_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        body["omitted_secret_keys"],
        serde_json::json!(["STRIPE_KEY"])
    );
    let text = body.to_string();
    assert!(!text.contains("sk-write-only"), "{text}");
    assert!(!text.contains("not-yours"), "{text}");

    let records = audit.serialized_operations.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "ENVIRONMENT_VARIABLE_VALUES_REVEALED");
    let record: serde_json::Value = serde_json::from_str(&records[0].1).unwrap();
    assert_eq!(record["project_id"], project_id);
    assert_eq!(
        record["keys"],
        serde_json::json!(["API_URL", "DATABASE_URL"])
    );
    assert_eq!(record["var_ids"], serde_json::json!([api_url, db_url]));
    assert!(!records[0].1.contains("hunter2"), "no value in the audit");
    assert!(!records[0].1.contains("api.test"), "no value in the audit");
}

/// Without an audit record there is no reveal: the values are not
/// returned when the record cannot be written.
#[tokio::test]
async fn bulk_reveal_fails_closed_when_the_audit_write_fails() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    insert_variable(&test_db, project_id, false).await;
    let audit = Arc::new(RecordingAuditLogger {
        fail: true,
        ..Default::default()
    });
    let (status, headers, body) = reveal_values(
        app(test_db.connection_arc(), audit, None),
        &format!("/projects/{project_id}/env-vars/values"),
        Some(test_auth_context(temps_auth::Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(is_problem(&headers));
    assert!(!body.to_string().contains("hunter2"), "{body}");
}
