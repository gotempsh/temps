// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::services::error_alert_service::ErrorAlertService;
use crate::services::error_tracking_service::ErrorTrackingService;
use async_trait::async_trait;
use axum::http::HeaderMap;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use std::sync::Mutex;
use temps_authz::{AuthContext, Role};
use temps_entities::{error_groups, projects, users};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

#[test]
fn an_unconfirmed_repository_write_is_a_gateway_timeout() {
    let (status, kind, title) = source_control_status(&temps_core::SourceControlError::Ambiguous {
        project_id: 1,
        provider: "github".into(),
        repository: "acme/shop".into(),
        operation: "create an issue",
        reason: "operation timed out".into(),
    });
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(kind, "https://temps.sh/probs/source-control-unconfirmed");
    assert_eq!(title, "Repository Did Not Confirm The Request");
}

/// Audit logger that records every operation it receives so tests can
/// assert exactly which audit events a handler emitted.
#[derive(Default)]
struct RecordingAuditLogger {
    entries: Mutex<Vec<(String, Option<i32>, serde_json::Value)>>,
}

#[async_trait]
impl temps_core::AuditLogger for RecordingAuditLogger {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let payload: serde_json::Value = serde_json::from_str(&operation.serialize()?)
            .expect("audit operation serializes to valid JSON");
        self.entries
            .lock()
            .map_err(|_| {
                temps_core::AuditError::write(
                    operation.operation_type(),
                    "recording audit logger lock poisoned",
                )
            })?
            .push((operation.operation_type(), operation.user_id(), payload));
        Ok(())
    }
}

fn test_user(id: i32) -> users::Model {
    let now = chrono::Utc::now();
    users::Model {
        id,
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

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "203.0.113.9".to_string(),
        user_agent: "audit-test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://temps.test".to_string(),
        scheme: "https".to_string(),
        host: "temps.test".to_string(),
        is_secure: true,
    }
}

async fn seed_group(db: &sea_orm::DatabaseConnection) -> (i32, i32) {
    let now = chrono::Utc::now();
    let project = projects::ActiveModel {
        name: Set("Audit Project".to_string()),
        repo_name: Set("repo".to_string()),
        repo_owner: Set("owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        slug: Set(format!("audit-project-{}", uuid::Uuid::new_v4())),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert project");
    let group = error_groups::ActiveModel {
        title: Set("TypeError: x is undefined".to_string()),
        error_type: Set("TypeError".to_string()),
        message_template: Set(None),
        embedding: Set(None),
        first_seen: Set(now),
        last_seen: Set(now),
        total_count: Set(1),
        status: Set("unresolved".to_string()),
        assigned_to: Set(None),
        project_id: Set(project.id),
        environment_id: Set(None),
        deployment_id: Set(None),
        visitor_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert error group");
    (project.id, group.id)
}

/// #2489: a read-only key scoped to one project reads that project's
/// error groups, events and stats, and nothing of another project; it
/// cannot change a group even with the key's own project.
#[tokio::test]
async fn project_key_reads_only_its_own_projects_errors() {
    use tower::ServiceExt;
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping project key error-tracking test: {error}");
            return;
        }
        Err(error) => panic!("project key error-tracking test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let (project_id, group_id) = seed_group(db.as_ref()).await;
    let state = Arc::new(AppState {
        error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
        alert_service: Arc::new(ErrorAlertService::new(db.clone())),
        audit_service: Arc::new(RecordingAuditLogger::default()),
        project_access_checker: None,
    });
    let key = |project_id| {
        AuthContext::new_api_key(
            test_user(5),
            Some(Role::Reader),
            None,
            "tkp_synthetic".to_string(),
            1,
        )
        .with_api_key_scope(Some(temps_authz::ApiKeyScope {
            project_id,
            environment_id: None,
        }))
    };
    let send = |auth: AuthContext, method: &'static str, uri: String| {
        let router = configure_routes().with_state(state.clone());
        async move {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"status":"resolved"}"#))
                .expect("request");
            request.extensions_mut().insert(auth);
            request.extensions_mut().insert(metadata());
            let response = router.oneshot(request).await.expect("router answers");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            let body: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            (status, body)
        }
    };
    let reads = |project_id: i32| {
        [
            format!("/projects/{project_id}/error-groups"),
            format!("/projects/{project_id}/error-groups/{group_id}"),
            format!("/projects/{project_id}/error-groups/{group_id}/events"),
            format!("/projects/{project_id}/error-stats"),
        ]
    };
    for uri in reads(project_id) {
        let (status, body) = send(key(project_id), "GET", uri.clone()).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    for uri in reads(project_id) {
        let (status, body) = send(key(project_id + 10_000), "GET", uri.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(body["type"], "https://temps.sh/probs/api-key-scope-denied");
    }
    let (status, body) = send(
        key(project_id),
        "PUT",
        format!("/projects/{project_id}/error-groups/{group_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["type"], "https://temps.sh/probs/api-key-scope-denied");
}

/// #2489: the scope only checks the project in the path, so a key reading
/// its own project's routes with another project's group or event ID must
/// get nothing of that project: the neighbour's group is not listed, and
/// its group, events and event are not found through the key's project.
#[tokio::test]
async fn project_key_cannot_read_a_neighbours_errors_through_its_own_project() {
    use crate::services::types::CreateErrorEventData;
    use tower::ServiceExt;
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping neighbour error-tracking test: {error}");
            return;
        }
        Err(error) => panic!("neighbour error-tracking test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let (project_id, _) = seed_group(db.as_ref()).await;
    let (other_project, _) = seed_group(db.as_ref()).await;
    let state = Arc::new(AppState {
        error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
        alert_service: Arc::new(ErrorAlertService::new(db.clone())),
        audit_service: Arc::new(RecordingAuditLogger::default()),
        project_access_checker: None,
    });
    let ingest = |project_id: i32| CreateErrorEventData {
        source: Some("sentry".to_string()),
        exception_type: Some("RangeError".to_string()),
        exception_value: Some("index out of range".to_string()),
        project_id,
        ..Default::default()
    };
    let own_group = state
        .error_tracking_service
        .process_error_event(ingest(project_id))
        .await
        .expect("ingest into the key's project");
    let other_group = state
        .error_tracking_service
        .process_error_event(ingest(other_project))
        .await
        .expect("ingest into the neighbour");
    let event_of = |group_id: i32, project_id: i32| {
        let state = state.clone();
        async move {
            let (events, _) = state
                .error_tracking_service
                .list_error_events_filtered(
                    group_id,
                    project_id,
                    Some(1),
                    Some(1),
                    &crate::services::ErrorEventFilter::default(),
                )
                .await
                .expect("list events");
            events.first().expect("one event").id
        }
    };
    let own_event = event_of(own_group, project_id).await;
    let other_event = event_of(other_group, other_project).await;
    let send = |uri: String| {
        let router = configure_routes().with_state(state.clone());
        async move {
            let mut request = axum::http::Request::builder()
                .method("GET")
                .uri(uri)
                .body(axum::body::Body::empty())
                .expect("request");
            request.extensions_mut().insert(
                AuthContext::new_api_key(
                    test_user(5),
                    Some(Role::Reader),
                    None,
                    "tkp_synthetic".to_string(),
                    1,
                )
                .with_api_key_scope(Some(temps_authz::ApiKeyScope {
                    project_id,
                    environment_id: None,
                })),
            );
            request.extensions_mut().insert(metadata());
            let response = router.oneshot(request).await.expect("router answers");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            let body: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            (status, body)
        }
    };

    // The key's own data is readable, so the refusals below are about
    // the neighbour, not a broken route.
    let (status, body) = send(format!(
        "/projects/{project_id}/error-groups/{own_group}/events/{own_event}"
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = send(format!("/projects/{project_id}/error-groups")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed: Vec<i64> = body["data"]
        .as_array()
        .expect("a list of groups")
        .iter()
        .filter_map(|group| group["id"].as_i64())
        .collect();
    assert!(listed.contains(&i64::from(own_group)), "{body}");
    assert!(!listed.contains(&i64::from(other_group)), "{body}");

    for uri in [
        format!("/projects/{project_id}/error-groups/{other_group}"),
        format!("/projects/{project_id}/error-groups/{other_group}/events/{other_event}"),
        format!("/projects/{project_id}/error-groups/{own_group}/events/{other_event}"),
    ] {
        let (status, body) = send(uri.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
    }

    let uri = format!("/projects/{project_id}/error-groups/{other_group}/events");
    let (status, body) = send(uri.clone()).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    assert_eq!(body["data"].as_array().map(Vec::len), Some(0), "{body}");
    assert_eq!(body["pagination"]["total_count"], 0, "{body}");
}

/// #2489: the aggregates and the SDK-ID lookup a project key reaches count
/// and find only its own project, even when the neighbour has more of
/// everything and the request names the neighbour's environment or SDK
/// event ID.
#[tokio::test]
async fn project_key_aggregates_and_lookups_see_only_its_own_project() {
    use crate::services::types::CreateErrorEventData;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    use tower::ServiceExt;
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping neighbour error aggregate test: {error}");
            return;
        }
        Err(error) => panic!("neighbour error aggregate test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let (project_id, _) = seed_group(db.as_ref()).await;
    let (other_project, _) = seed_group(db.as_ref()).await;
    let other_environment = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id,
                 is_preview, created_at, updated_at)
               VALUES ('production', 'production', $1, $1, '[]'::json, $2, FALSE, NOW(), NOW())
               RETURNING id"#,
            [
                format!("neighbour-{}", uuid::Uuid::new_v4()).into(),
                other_project.into(),
            ],
        ))
        .await
        .expect("insert the neighbour's environment")
        .expect("a returned row")
        .try_get::<i32>("", "id")
        .expect("environment id");
    let state = Arc::new(AppState {
        error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
        alert_service: Arc::new(ErrorAlertService::new(db.clone())),
        audit_service: Arc::new(RecordingAuditLogger::default()),
        project_access_checker: None,
    });
    const OWN_SDK_ID: &str = "11111111111111111111111111111111";
    const OTHER_SDK_ID: &str = "22222222222222222222222222222222";
    let ingest = |project_id: i32,
                  environment_id: Option<i32>,
                  error_type: &str,
                  sdk_id: String| CreateErrorEventData {
        source: Some("sentry".to_string()),
        exception_type: Some(error_type.to_string()),
        exception_value: Some("index out of range".to_string()),
        raw_sentry_event: Some(serde_json::json!({ "event_id": sdk_id })),
        project_id,
        environment_id,
        ..Default::default()
    };
    // One event in one new group for the key's project: with the seeded
    // group, two groups. Three events in three new groups for the
    // neighbour, all in its environment.
    state
        .error_tracking_service
        .process_error_event(ingest(
            project_id,
            None,
            "RangeError",
            OWN_SDK_ID.to_string(),
        ))
        .await
        .expect("ingest into the key's project");
    for (index, error_type) in ["RangeError", "TypeError", "SyntaxError"]
        .into_iter()
        .enumerate()
    {
        let sdk_id = if index == 0 {
            OTHER_SDK_ID.to_string()
        } else {
            format!("{index:032x}")
        };
        state
            .error_tracking_service
            .process_error_event(ingest(
                other_project,
                Some(other_environment),
                error_type,
                sdk_id,
            ))
            .await
            .expect("ingest into the neighbour");
    }
    let send = |uri: String| {
        let router = configure_routes().with_state(state.clone());
        async move {
            let mut request = axum::http::Request::builder()
                .method("GET")
                .uri(uri)
                .body(axum::body::Body::empty())
                .expect("request");
            request.extensions_mut().insert(
                AuthContext::new_api_key(
                    test_user(5),
                    Some(Role::Reader),
                    None,
                    "tkp_synthetic".to_string(),
                    1,
                )
                .with_api_key_scope(Some(temps_authz::ApiKeyScope {
                    project_id,
                    environment_id: None,
                })),
            );
            request.extensions_mut().insert(metadata());
            let response = router.oneshot(request).await.expect("router answers");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            let body: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            (status, body)
        }
    };

    let (status, body) = send(format!("/projects/{project_id}/error-stats")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total_groups"], 2, "{body}");
    assert_eq!(body["unresolved_groups"], 2, "{body}");

    let now = chrono::Utc::now();
    let window = format!(
        "start_time={}&end_time={}&bucket=1h",
        (now - chrono::Duration::hours(1)).format("%Y-%m-%dT%H:%M:%SZ"),
        (now + chrono::Duration::hours(1)).format("%Y-%m-%dT%H:%M:%SZ"),
    );
    let events_in = |body: &serde_json::Value| -> i64 {
        body.as_array()
            .expect("a list of buckets")
            .iter()
            .filter_map(|bucket| bucket["count"].as_i64())
            .sum()
    };
    let (status, body) = send(format!("/projects/{project_id}/error-time-series?{window}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(events_in(&body), 1, "{body}");
    let (status, body) = send(format!(
        "/projects/{project_id}/error-time-series?{window}&environment_id={other_environment}"
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(events_in(&body), 0, "{body}");

    let (status, body) = send(format!(
        "/projects/{project_id}/error-groups?environment_id={other_environment}"
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().map(Vec::len), Some(0), "{body}");
    assert_eq!(body["pagination"]["total_count"], 0, "{body}");

    let (status, body) = send(format!(
        "/projects/{project_id}/errors/events/by-sentry-id/{OWN_SDK_ID}"
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(format!(
        "/projects/{project_id}/errors/events/by-sentry-id/{OTHER_SDK_ID}"
    ))
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn update_error_group_emits_audit_event_only_on_success() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping error-group audit test: {error}");
            return;
        }
        Err(error) => panic!("error-group audit test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let (project_id, group_id) = seed_group(db.as_ref()).await;

    let recorder = Arc::new(RecordingAuditLogger::default());
    let state = Arc::new(AppState {
        error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
        alert_service: Arc::new(ErrorAlertService::new(db.clone())),
        audit_service: recorder.clone(),
        project_access_checker: None,
    });
    let auth = AuthContext::new_session(test_user(5), Role::Admin);

    let status = update_error_group(
        State(state.clone()),
        RequireAuth(auth.clone()),
        Path((project_id, group_id)),
        Extension(metadata()),
        Json(UpdateErrorGroupRequest {
            ignore: None,
            in_next_release: false,
            in_current_release: false,
            in_release: None,
            status: "resolved".to_string(),
            assigned_to: Some(String::new()),
        }),
    )
    .await
    .expect("update succeeds");
    assert_eq!(status, StatusCode::OK);

    let group = error_groups::Entity::find_by_id(group_id)
        .one(db.as_ref())
        .await
        .expect("load group")
        .expect("group exists");
    assert_eq!(group.status, "resolved");

    {
        let entries = recorder.entries.lock().expect("lock");
        // The legacy assignee field is applied through the assignee
        // route, which audits it on its own.
        assert_eq!(entries.len(), 2, "the assignment, then the update");
        assert_eq!(entries[0].0, "ERROR_GROUP_ASSIGNED");
        let (op, user_id, payload) = &entries[1];
        assert_eq!(op, "ERROR_GROUP_UPDATED");
        assert_eq!(*user_id, Some(5));
        assert_eq!(payload["project_id"], project_id);
        assert_eq!(payload["group_id"], group_id);
        assert_eq!(payload["status"], "resolved");
        assert_eq!(payload["assigned_to"], "");
        assert_eq!(payload["context"]["ip_address"], "203.0.113.9");
    }

    // An email that is no user's is refused before anything is written.
    let unknown = update_error_group(
        State(state.clone()),
        RequireAuth(auth.clone()),
        Path((project_id, group_id)),
        Extension(metadata()),
        Json(UpdateErrorGroupRequest {
            ignore: None,
            in_next_release: false,
            in_current_release: false,
            in_release: None,
            status: "unresolved".to_string(),
            assigned_to: Some("nobody@example.com".to_string()),
        }),
    )
    .await
    .expect_err("an unknown email is refused");
    assert_eq!(
        axum::response::IntoResponse::into_response(unknown).status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(recorder.entries.lock().expect("lock").len(), 2);

    // A group from another project is not found: no write, no audit event.
    let missing = update_error_group(
        State(state),
        RequireAuth(auth),
        Path((project_id + 10_000, group_id)),
        Extension(metadata()),
        Json(UpdateErrorGroupRequest {
            ignore: None,
            in_next_release: false,
            in_current_release: false,
            in_release: None,
            status: "ignored".to_string(),
            assigned_to: None,
        }),
    )
    .await;
    assert!(missing.is_err(), "cross-project update must fail");
    assert_eq!(
        recorder.entries.lock().expect("lock").len(),
        2,
        "a failed update must not emit an audit event"
    );
}

#[tokio::test]
async fn resolving_in_a_named_release_is_audited_and_conflicting_options_are_400() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping resolve-in-release handler test: {error}");
            return;
        }
        Err(error) => panic!("resolve-in-release handler test setup failed: {error}"),
    };
    let db = test_db.connection_arc();
    let (project_id, group_id) = seed_group(db.as_ref()).await;
    let recorder = Arc::new(RecordingAuditLogger::default());
    let state = Arc::new(AppState {
        error_tracking_service: Arc::new(ErrorTrackingService::new(db.clone())),
        alert_service: Arc::new(ErrorAlertService::new(db.clone())),
        audit_service: recorder.clone(),
        project_access_checker: None,
    });
    let auth = AuthContext::new_session(test_user(5), Role::Admin);
    let request = |status: &str, next: bool, named: Option<&str>| UpdateErrorGroupRequest {
        ignore: None,
        in_next_release: next,
        in_current_release: false,
        in_release: named.map(str::to_string),
        status: status.to_string(),
        assigned_to: None,
    };

    for (body, what) in [
        (
            request("resolved", true, Some("2.1.0")),
            "two release options",
        ),
        (
            request("ignored", false, Some("2.1.0")),
            "a release with ignored",
        ),
    ] {
        let refused = update_error_group(
            State(state.clone()),
            RequireAuth(auth.clone()),
            Path((project_id, group_id)),
            Extension(metadata()),
            Json(body),
        )
        .await
        .expect_err(what);
        assert_eq!(refused.status_code, StatusCode::BAD_REQUEST, "{what}");
        assert!(
            refused.body.contains_key("detail"),
            "{what}: {:?}",
            refused.body
        );
    }
    assert!(recorder.entries.lock().expect("lock").is_empty());

    update_error_group(
        State(state),
        RequireAuth(auth),
        Path((project_id, group_id)),
        Extension(metadata()),
        Json(request("resolved", false, Some("2.1.0"))),
    )
    .await
    .expect("resolve in 2.1.0");
    let group = error_groups::Entity::find_by_id(group_id)
        .one(db.as_ref())
        .await
        .expect("load group")
        .expect("group exists");
    assert_eq!(group.status, "resolved");
    assert_eq!(group.resolved_in_release.as_deref(), Some("2.1.0"));
    let entries = recorder.entries.lock().expect("lock");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "ERROR_GROUP_UPDATED");
    assert_eq!(entries[0].2["in_release"], "2.1.0");
}
