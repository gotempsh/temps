// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::body::Body;
use axum::http::{header, Method, Request};
use chrono::{Duration, Utc};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult, Value};
use temps_core::{ChangeRequesterKind, EncryptionService, SensitiveActionDecision};
use temps_entities::{
    approval_requests, approval_settings, sessions, user_mfa_enrollments, user_roles,
};
use tower::ServiceExt as _;

use super::*;
use crate::approvals::gate::ApprovalGate;
use crate::approvals::replay::ApprovalReplayHandle;
use crate::approvals::service::ApprovalService;
use crate::approvals::settings::ApprovalSettingsService;
use crate::approvals::test_support::{
    session_of, user, MemoryApprovals, RecordingAudit, ScriptedAuthorizer,
};
use crate::permissions::Role;

const REQUESTER: i32 = 3;
const ADMIN: i32 = 7;

struct App {
    router: Router,
    db: Arc<DatabaseConnection>,
    audit: Arc<RecordingAudit>,
    held: Arc<MemoryApprovals>,
    replayed: Arc<Mutex<Vec<String>>>,
}

impl App {
    /// Every statement run so far, as text.
    fn statements(self) -> String {
        drop(self.router);
        let db = Arc::try_unwrap(self.db).expect("the router held the only other handle");
        // The SQL as written: `Debug` would escape the quotes assertions match.
        db.into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| format!("{} -- {:?}", statement.sql, statement.values))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn encryption() -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(&"7a".repeat(32)).expect("fixed test key must be valid"))
}

fn app_with(db: MockDatabase, decision: SensitiveActionDecision) -> App {
    let db = Arc::new(db.into_connection());
    let audit = Arc::new(RecordingAudit::default());
    let held = Arc::new(MemoryApprovals::default());
    let replayed = Arc::new(Mutex::new(Vec::new()));
    let replay = Arc::new(ApprovalReplayHandle::new());
    let seen = replayed.clone();
    replay.set(Router::new().fallback(move |request: Request<Body>| {
        let seen = seen.clone();
        async move {
            seen.lock().expect("replay lock").push(format!(
                "{} {}",
                request.method(),
                request.uri()
            ));
            StatusCode::OK
        }
    }));
    let state = Arc::new(ApprovalsState {
        approvals: Arc::new(ApprovalService::new(db.clone(), encryption(), replay)),
        settings: Arc::new(ApprovalSettingsService::new(db.clone())),
        gate: ApprovalGate::new(
            ScriptedAuthorizer::new(decision),
            held.clone(),
            audit.clone(),
        ),
        audit_service: audit.clone(),
    });
    App {
        router: configure_routes()
            .with_state(state)
            .layer(axum::middleware::from_fn(
                crate::http_test_support::insert_request_metadata,
            )),
        db,
        audit,
        held,
        replayed,
    }
}

fn app(db: MockDatabase) -> App {
    app_with(db, SensitiveActionDecision::Allow)
}

fn mock() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

fn count(n: i64) -> Vec<BTreeMap<&'static str, Value>> {
    vec![BTreeMap::from([("num_items", Value::BigInt(Some(n)))])]
}

fn wrote(rows_affected: u64) -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected,
    }
}

fn settings_row(enabled: bool) -> approval_settings::Model {
    let now = Utc::now();
    approval_settings::Model {
        id: approval_settings::SETTINGS_ROW_ID,
        enabled,
        approver_mfa_min_age_hours: 24,
        request_ttl_hours: 24,
        updated_by: Some(ADMIN),
        created_at: now,
        updated_at: now,
    }
}

fn request_row(id: i32, requested_by: i32, status: &str) -> approval_requests::Model {
    let now = Utc::now();
    approval_requests::Model {
        id,
        action: "create_project".to_string(),
        status: status.to_string(),
        requester_kind: ChangeRequesterKind::UserSession.as_str().to_string(),
        requested_by: Some(requested_by),
        requester_credential_id: None,
        project_id: None,
        environment_id: None,
        target_user_id: None,
        required_permission: "projects:create".to_string(),
        requester_grant: "user".to_string(),
        summary: "Creating project 'shop'".to_string(),
        details: serde_json::json!([{ "label": "Name", "value": "shop" }]),
        sealed_details_encrypted: None,
        request_method: "POST".to_string(),
        request_uri: "/api/projects?source=console".to_string(),
        request_digest: "digest".to_string(),
        request_body_encrypted: encryption()
            .encrypt(
                br#"{"name":"shop","environment_variables":[{"key":"TOKEN","value":"s3cret"}]}"#,
            )
            .expect("test body encrypts"),
        precondition: None,
        decided_by: None,
        decision_note: None,
        result_status: None,
        error: None,
        expires_at: now + Duration::hours(24),
        created_at: now,
        decided_at: None,
        finished_at: None,
        audit_due_at: None,
    }
}

fn administrator(user_id: i32) -> user_roles::Model {
    let promoted = Utc::now() - Duration::days(30);
    user_roles::Model {
        id: 1,
        user_id,
        role_id: 1,
        created_at: promoted,
        updated_at: promoted,
    }
}

fn verified_session(user_id: i32) -> sessions::Model {
    sessions::Model {
        id: 100 + user_id,
        user_id,
        session_token: "redacted".to_string(),
        expires_at: Utc::now() + Duration::days(1),
        mfa_pending: false,
        step_up_expires_at: Some(Utc::now() + Duration::minutes(5)),
        mfa_pending_origin: None,
        mfa_failed_attempts: 0,
        created_at: None,
        last_seen_at: Utc::now(),
    }
}

fn admin() -> AuthContext {
    session_of(ADMIN, Role::Admin)
}

async fn send(
    app: &App,
    method: Method,
    uri: &str,
    auth: Option<AuthContext>,
    body: Option<serde_json::Value>,
) -> (StatusCode, Option<String>, serde_json::Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let mut request = builder
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("a valid request");
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = app
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, content_type, json)
}

fn endpoints() -> Vec<(Method, &'static str, Option<serde_json::Value>)> {
    let settings = serde_json::json!({
        "enabled": true,
        "approver_mfa_min_age_hours": 24,
        "request_ttl_hours": 24,
    });
    vec![
        (Method::GET, "/approvals/status", None),
        (Method::GET, "/approvals/settings", None),
        (Method::PUT, "/approvals/settings", Some(settings)),
        (Method::GET, "/approvals/requests", None),
        (Method::GET, "/approvals/requests/41", None),
        (Method::POST, "/approvals/requests/41/approve", None),
        (
            Method::POST,
            "/approvals/requests/41/reject",
            Some(serde_json::json!({})),
        ),
        (Method::POST, "/approvals/requests/41/cancel", None),
    ]
}

fn assert_problem(content_type: &Option<String>, body: &serde_json::Value) {
    assert_eq!(content_type.as_deref(), Some("application/problem+json"));
    assert!(body["title"].is_string(), "{body}");
    assert!(body["detail"].is_string(), "{body}");
    assert!(body["type"].is_string(), "{body}");
}

// -- authentication and permissions -------------------------------------------

#[tokio::test]
async fn every_approvals_endpoint_requires_authentication() {
    for (method, uri, body) in endpoints() {
        let app = app(mock());
        let (status, _, _) = send(&app, method.clone(), uri, None, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        assert_eq!(app.statements(), "");
    }
}

#[tokio::test]
async fn every_approvals_endpoint_refuses_a_caller_without_the_approvals_permissions() {
    // An API key limited to something unrelated.
    let unrelated = AuthContext::new_api_key(
        user(REQUESTER, false),
        None,
        Some(vec![Permission::ProjectsRead]),
        "automation".to_string(),
        5,
    );
    for (method, uri, body) in endpoints() {
        let app = app(mock());
        let (status, content_type, problem) =
            send(&app, method.clone(), uri, Some(unrelated.clone()), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_problem(&content_type, &problem);
        assert_eq!(app.statements(), "", "{method} {uri}");
    }
}

#[tokio::test]
async fn deciding_requests_and_changing_the_settings_take_the_write_permission() {
    // A user may read and ask; only an administrator decides and configures.
    for (method, uri, body) in endpoints().into_iter().filter(|(method, uri, _)| {
        *method == Method::PUT || uri.ends_with("/approve") || uri.ends_with("/reject")
    }) {
        let app = app(mock());
        let (status, content_type, problem) = send(
            &app,
            method.clone(),
            uri,
            Some(session_of(REQUESTER, Role::User)),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_problem(&content_type, &problem);
        assert!(app.replayed.lock().expect("replay lock").is_empty());
        assert_eq!(app.statements(), "", "{method} {uri}");
    }
}

#[tokio::test]
async fn the_assistant_cannot_decide_a_request_or_change_the_settings_with_its_persons_session() {
    // The call carries the administrator's own verified session, so every
    // other rule sees somebody who may decide.
    for (method, uri, body) in endpoints().into_iter().filter(|(method, uri, _)| {
        *method == Method::PUT || uri.ends_with("/approve") || uri.ends_with("/reject")
    }) {
        let app = app(mock());
        let mut request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .expect("a valid request");
        request.extensions_mut().insert(admin());
        request.extensions_mut().insert(AiToolCall);
        let response = app
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");

        let (status, problem) = crate::approvals::test_support::read_json(response).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(problem["error_code"], "HUMAN_CALLER_REQUIRED", "{problem}");
        assert!(app.replayed.lock().expect("replay lock").is_empty());
        assert!(app.audit.events().is_empty(), "{method} {uri}");
        assert_eq!(app.statements(), "", "{method} {uri}");
    }
}

// -- status and settings -------------------------------------------------------

#[tokio::test]
async fn status_says_approvals_are_off_and_where_to_turn_them_on() {
    let db = mock()
        .append_query_results([Vec::<approval_settings::Model>::new()])
        .append_query_results([count(0)])
        .append_query_results([count(0)]);
    let app = app(db);

    let (status, _, body) = send(&app, Method::GET, "/approvals/status", Some(admin()), None).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({
            "configured": false,
            "reason": "Second-person approvals are turned off",
            "setup_path": "/settings/approvals/settings",
            "can_decide": true,
            "awaiting_my_decision": 0,
            "my_pending": 0,
        })
    );
}

#[tokio::test]
async fn status_counts_what_waits_for_the_caller_when_approvals_are_on() {
    let db = mock()
        .append_query_results([vec![settings_row(true)]])
        .append_query_results([count(1)]);
    let app = app(db);

    let (status, _, body) = send(
        &app,
        Method::GET,
        "/approvals/status",
        Some(session_of(REQUESTER, Role::User)),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({
            "configured": true,
            "reason": null,
            "setup_path": null,
            "can_decide": false,
            "awaiting_my_decision": 0,
            "my_pending": 1,
        })
    );
}

#[tokio::test]
async fn settings_default_to_off_when_nothing_is_stored() {
    let db = mock()
        .append_query_results([Vec::<approval_settings::Model>::new()])
        .append_query_results([count(2)]);
    let app = app(db);

    let (status, _, body) = send(
        &app,
        Method::GET,
        "/approvals/settings",
        Some(admin()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({
            "enabled": false,
            "approver_mfa_min_age_hours": 24,
            "request_ttl_hours": 24,
            "can_edit": true,
            "other_eligible_approvers": 2,
        })
    );
}

fn settings_body(enabled: bool, min_age: i32, ttl: i32) -> serde_json::Value {
    serde_json::json!({
        "enabled": enabled,
        "approver_mfa_min_age_hours": min_age,
        "request_ttl_hours": ttl,
    })
}

#[tokio::test]
async fn turning_approvals_on_saves_and_audits_when_someone_else_could_approve() {
    let db = mock()
        // The handler's read, then the service's own.
        .append_query_results([Vec::<approval_settings::Model>::new()])
        .append_query_results([Vec::<approval_settings::Model>::new()])
        .append_query_results([count(1)])
        // The actor's account, locked in the order an account change takes.
        .append_query_results([Vec::<temps_entities::users::Model>::new()])
        // The settings lock, then the save.
        .append_exec_results([wrote(1), wrote(1)])
        .append_query_results([count(1)]);
    let app = app(db);

    let (status, _, body) = send(
        &app,
        Method::PUT,
        "/approvals/settings",
        Some(admin()),
        Some(settings_body(true, 48, 12)),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true);
    assert_eq!(body["approver_mfa_min_age_hours"], 48);
    assert_eq!(body["request_ttl_hours"], 12);
    let events = app.audit.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation_type, "APPROVAL_SETTINGS_UPDATED");
    assert_eq!(events[0].user_id, Some(ADMIN));
    assert_eq!(events[0].data["old_enabled"], false);
    assert_eq!(events[0].data["new_enabled"], true);
    // Off to on is not held: there is nothing on yet to bypass.
    assert!(app.held.recorded().is_empty());
    assert!(app
        .statements()
        .contains(r#"INSERT INTO "approval_settings""#));
}

#[tokio::test]
async fn approvals_cannot_be_turned_on_when_nobody_else_could_approve() {
    let db = mock()
        .append_query_results([Vec::<approval_settings::Model>::new()])
        .append_query_results([Vec::<approval_settings::Model>::new()])
        .append_query_results([count(0)])
        .append_exec_results([wrote(1)]);
    let app = app(db);

    let (status, content_type, problem) = send(
        &app,
        Method::PUT,
        "/approvals/settings",
        Some(admin()),
        Some(settings_body(true, 24, 24)),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert_problem(&content_type, &problem);
    assert_eq!(problem["error_code"], "APPROVALS_NO_ELIGIBLE_APPROVER");
    assert!(app.audit.events().is_empty());
    assert!(!app.statements().contains("INSERT"));
}

#[tokio::test]
async fn out_of_range_settings_are_a_bad_request_naming_the_field() {
    for (body, field) in [
        (settings_body(false, -1, 24), "approver_mfa_min_age_hours"),
        (settings_body(false, 8761, 24), "approver_mfa_min_age_hours"),
        (settings_body(false, 24, 0), "request_ttl_hours"),
        (settings_body(false, 24, 721), "request_ttl_hours"),
    ] {
        let app = app(mock());
        let (status, content_type, problem) = send(
            &app,
            Method::PUT,
            "/approvals/settings",
            Some(admin()),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_problem(&content_type, &problem);
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(field)),
            "{problem}"
        );
        assert_eq!(app.statements(), "");
    }
}

#[tokio::test]
async fn turning_approvals_off_once_on_waits_for_a_second_person() {
    let db = mock().append_query_results([vec![settings_row(true)]]);
    let app = app_with(db, SensitiveActionDecision::RequireApproval);

    let (status, content_type, problem) = send(
        &app,
        Method::PUT,
        "/approvals/settings",
        Some(admin()),
        Some(settings_body(false, 24, 24)),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_problem(&content_type, &problem);
    assert_eq!(problem["error_code"], "APPROVAL_REQUIRED");
    assert_eq!(problem["action"], "change_approval_settings");
    assert_eq!(problem["approval_request_id"], 1);

    let held = app.held.recorded();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].action, "change_approval_settings");
    assert_eq!(held[0].summary, "Turning second-person approvals off");
    assert_eq!(held[0].required_permission, "approvals:write");
    assert_eq!(held[0].request.method, Method::PUT);
    assert_eq!(held[0].request.uri, "/approvals/settings");
    // Approved later, it only applies over the settings it was asked against.
    assert_eq!(
        held[0].precondition,
        Some(temps_core::state_fingerprint(&(true, 24, 24)))
    );
    // Nothing was saved.
    assert!(!app.statements().contains("INSERT"));
}

#[tokio::test]
async fn any_change_to_the_settings_while_on_waits_too() {
    // Otherwise the period a new second factor must wait could be set to
    // zero by the same person who then approves.
    let db = mock().append_query_results([vec![settings_row(true)]]);
    let app = app_with(db, SensitiveActionDecision::RequireApproval);

    let (status, _, problem) = send(
        &app,
        Method::PUT,
        "/approvals/settings",
        Some(admin()),
        Some(settings_body(true, 0, 24)),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(problem["error_code"], "APPROVAL_REQUIRED");
    assert_eq!(
        app.held.recorded()[0].summary,
        "Changing the approval settings"
    );
    assert!(!app.statements().contains("INSERT"));
}

#[tokio::test]
async fn a_save_checked_against_settings_changed_before_it_wrote_is_refused() {
    // The handler read approvals off, so this save needed no approval. An
    // approved change turned them on before the save took the settings lock:
    // writing now would turn them off without a second person.
    let db = mock()
        .append_query_results([Vec::<approval_settings::Model>::new()])
        .append_query_results([vec![settings_row(true)]])
        .append_exec_results([wrote(1)]);
    let app = app(db);

    let (status, content_type, problem) = send(
        &app,
        Method::PUT,
        "/approvals/settings",
        Some(admin()),
        Some(settings_body(false, 24, 12)),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_problem(&content_type, &problem);
    assert_eq!(problem["error_code"], "APPROVAL_SETTINGS_CHANGED");
    assert!(app.audit.events().is_empty());
    let statements = app.statements();
    assert!(statements.contains("pg_advisory_xact_lock"), "{statements}");
    assert!(!statements.contains("INSERT"), "{statements}");
}

#[tokio::test]
async fn saving_the_settings_unchanged_while_on_is_not_held() {
    let db = mock()
        .append_query_results([vec![settings_row(true)]])
        .append_query_results([vec![settings_row(true)]])
        // Who else could approve: for the save, then for the answer.
        .append_query_results([count(1)])
        // The actor's account, locked in the order an account change takes.
        .append_query_results([Vec::<temps_entities::users::Model>::new()])
        .append_exec_results([wrote(1), wrote(1)])
        .append_query_results([count(1)]);
    let app = app_with(db, SensitiveActionDecision::RequireApproval);

    let (status, _, _) = send(
        &app,
        Method::PUT,
        "/approvals/settings",
        Some(admin()),
        Some(settings_body(true, 24, 24)),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(app.held.recorded().is_empty());
}

#[tokio::test]
async fn an_approved_settings_change_is_saved() {
    let db = mock()
        .append_query_results([vec![settings_row(true)]])
        .append_query_results([vec![settings_row(true)]])
        // The actor's account, locked in the order an account change takes.
        .append_query_results([Vec::<temps_entities::users::Model>::new()])
        // The limit on lock waits, the settings lock and the save.
        .append_exec_results([wrote(0), wrote(1), wrote(1)])
        .append_query_results([count(1)]);
    let app = app_with(db, SensitiveActionDecision::RequireApproval);
    let approved = ApprovedChange::new(1, "change_approval_settings".to_string());
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri("/approvals/settings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(settings_body(false, 24, 24).to_string()))
        .expect("a valid request");
    request.extensions_mut().insert(admin());
    request.extensions_mut().insert(approved.clone());

    let response = app
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(approved.was_claimed());
    assert!(app.held.recorded().is_empty());
    assert_eq!(app.audit.events()[0].data["new_enabled"], false);
    assert!(app
        .statements()
        .contains(r#"INSERT INTO "approval_settings""#));
}

/// An audit log that takes until `release` to answer.
struct SlowAudit {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
    written: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for SlowAudit {
    async fn create_audit_log(
        &self,
        _operation: &dyn temps_core::audit::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.reached.notify_one();
        self.release.notified().await;
        self.written.notify_one();
        Ok(())
    }
}

/// An approval gives up on a change that started and does not answer, and
/// drops its request. A save that is committed by then is still audited.
#[tokio::test]
async fn a_saved_settings_change_is_audited_after_its_approval_gave_up() {
    let db = Arc::new(
        mock()
            .append_query_results([vec![settings_row(true)]])
            .append_query_results([vec![settings_row(true)]])
            .append_query_results([Vec::<temps_entities::users::Model>::new()])
            .append_exec_results([wrote(0), wrote(1), wrote(1)])
            .append_query_results([count(1)])
            .into_connection(),
    );
    let audit = Arc::new(SlowAudit {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        written: tokio::sync::Notify::new(),
    });
    let gate = ApprovalGate::new(
        ScriptedAuthorizer::new(SensitiveActionDecision::RequireApproval),
        Arc::new(MemoryApprovals::default()),
        audit.clone(),
    );
    let replay = Arc::new(ApprovalReplayHandle::new());
    let router = configure_routes()
        .with_state(Arc::new(ApprovalsState {
            approvals: Arc::new(ApprovalService::new(db.clone(), encryption(), replay)),
            settings: Arc::new(ApprovalSettingsService::new(db)),
            gate,
            audit_service: audit.clone(),
        }))
        .layer(axum::middleware::from_fn(
            crate::http_test_support::insert_request_metadata,
        ));
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri("/approvals/settings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(settings_body(false, 24, 24).to_string()))
        .expect("a valid request");
    request.extensions_mut().insert(admin());
    request
        .extensions_mut()
        .insert(ApprovedChange::new(1, "change_approval_settings"));

    let within = std::time::Duration::from_secs(10);
    let answer = router.oneshot(request);
    tokio::select! {
        _ = answer => panic!("answered before its audit entry was written"),
        reached = tokio::time::timeout(within, audit.reached.notified()) => {
            reached.expect("the save is audited");
        }
    }
    // The request is dropped by now.
    audit.release.notify_one();
    tokio::time::timeout(within, audit.written.notified())
        .await
        .expect("the entry is written all the same");
}

#[tokio::test]
async fn an_approved_settings_change_needs_an_approver_for_who_asked_not_for_who_approved() {
    // The only administrator who can approve just did. That person can also
    // approve what the requester asks for next, so the change is saved.
    const REQUESTER: i32 = 9001;
    let db = mock()
        .append_query_results([vec![settings_row(true)]])
        .append_query_results([vec![settings_row(true)]])
        // The limit on lock waits, the settings lock and the save.
        .append_exec_results([wrote(0), wrote(1), wrote(1)])
        .append_query_results([count(1)])
        // The actor's account, locked in the order an account change takes.
        .append_query_results([Vec::<temps_entities::users::Model>::new()])
        .append_query_results([count(0)]);
    let app = app_with(db, SensitiveActionDecision::RequireApproval);
    let approved = ApprovedChange::new(1, "change_approval_settings".to_string())
        .with_requested_by(Some(REQUESTER));
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri("/approvals/settings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(settings_body(true, 24, 48).to_string()))
        .expect("a valid request");
    request.extensions_mut().insert(admin());
    request.extensions_mut().insert(approved);

    let response = app
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::OK);
    let statements = app.statements();
    let counted = statements
        .lines()
        .find(|line| line.contains("num_items"))
        .expect("the save counts who could approve");
    assert!(counted.contains("Int(Some(9001))"), "{counted}");
}

#[tokio::test]
async fn an_approved_settings_change_over_settings_changed_since_is_refused() {
    // Asked while the enrolment age was 1 hour; it is 24 now. Saving the
    // stored body would quietly set it back.
    let db = mock().append_query_results([vec![settings_row(true)]]);
    let app = app_with(db, SensitiveActionDecision::RequireApproval);
    let approved = ApprovedChange::new(1, "change_approval_settings".to_string())
        .with_precondition(Some(temps_core::state_fingerprint(&(true, 1, 24))));
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri("/approvals/settings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(settings_body(false, 1, 24).to_string()))
        .expect("a valid request");
    request.extensions_mut().insert(admin());
    request.extensions_mut().insert(approved.clone());

    let response = app
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let problem: serde_json::Value = serde_json::from_slice(&body).expect("a JSON problem");
    assert_eq!(problem["error_code"], "APPROVED_CHANGE_STALE");
    assert!(!approved.was_claimed());
    assert!(!app.statements().contains("INSERT"));
}

#[tokio::test]
async fn an_approved_settings_change_held_before_approvals_were_turned_off_is_refused() {
    // Held while approvals were on, to change only the expiry. A second
    // request turned approvals off since; saving the first one's body now
    // would turn them back on.
    let db = mock().append_query_results([vec![settings_row(false)]]);
    let app = app_with(db, SensitiveActionDecision::RequireApproval);
    let approved = ApprovedChange::new(1, "change_approval_settings".to_string())
        .with_precondition(Some(temps_core::state_fingerprint(&(true, 24, 24))));
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri("/approvals/settings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(settings_body(true, 24, 6).to_string()))
        .expect("a valid request");
    request.extensions_mut().insert(admin());
    request.extensions_mut().insert(approved.clone());

    let response = app
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let problem: serde_json::Value = serde_json::from_slice(&body).expect("a JSON problem");
    assert_eq!(problem["error_code"], "APPROVED_CHANGE_STALE");
    assert!(!approved.was_claimed());
    assert!(!app.statements().contains("INSERT"));
}

// -- requests ------------------------------------------------------------------

#[tokio::test]
async fn the_list_returns_a_page_without_the_stored_body() {
    let db = mock()
        .append_exec_results([wrote(0), wrote(0)])
        .append_query_results([count(1)])
        .append_query_results([vec![request_row(41, REQUESTER, "pending")]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let app = app(db);

    let (status, _, body) = send(
        &app,
        Method::GET,
        "/approvals/requests?status=pending&page=1&page_size=20",
        Some(admin()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 20);
    assert_eq!(body["total_pages"], 1);
    let item = &body["items"][0];
    assert_eq!(item["id"], 41);
    assert_eq!(item["action"], "create_project");
    assert_eq!(item["status"], "pending");
    assert_eq!(item["summary"], "Creating project 'shop'");
    assert_eq!(item["details"][0]["label"], "Name");
    assert_eq!(item["requested_by"]["id"], REQUESTER);
    assert_eq!(item["request_method"], "POST");
    assert_eq!(item["request_path"], "/api/projects");
    assert_eq!(item["can_decide"], true);
    assert_eq!(item["can_cancel"], false);
    assert!(item["created_at"]
        .as_str()
        .is_some_and(|at| at.ends_with('Z')));
    // Neither the body nor its ciphertext leaves the server.
    let text = body.to_string();
    assert!(!text.contains("s3cret"));
    assert!(!text.contains("request_body"));
    assert!(!text.contains("environment_variables"));
}

#[tokio::test]
async fn only_a_person_in_a_browser_session_reads_what_a_request_sets() {
    // The assistant carries the administrator's own identity; a key can hold
    // every permission deciding needs, and still decides nothing.
    let key = || {
        AuthContext::new_api_key(
            user(9001, true),
            Some(Role::Admin),
            None,
            "automation".to_string(),
            5,
        )
    };
    let mut row = request_row(41, 9001, "pending");
    row.details = serde_json::json!([{ "label": "Command", "value": "shown on opening" }]);
    row.sealed_details_encrypted = Some(
        encryption()
            .encrypt(br#"[{"index":0,"value":"run --token s3aled"}]"#)
            .expect("test details encrypt"),
    );
    for (auth, assistant, opened) in [
        (admin(), false, true),
        (admin(), true, false),
        (key(), false, false),
    ] {
        let db = mock()
            .append_exec_results([wrote(0), wrote(0)])
            .append_query_results([vec![row.clone()]])
            .append_query_results([vec![user(9001, true)]]);
        let mut request = Request::builder()
            .uri("/approvals/requests/41")
            .body(Body::empty())
            .expect("a valid request");
        let who = format!("{:?}", auth.source);
        request.extensions_mut().insert(auth);
        if assistant {
            request.extensions_mut().insert(AiToolCall);
        }

        let response = app(db)
            .router
            .oneshot(request)
            .await
            .expect("the router answers");

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body reads");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("a JSON body");
        let what = format!("assistant: {assistant}, {who}, {body}");
        assert_eq!(body["request_fields"].is_array(), opened, "{what}");
        assert_eq!(body.to_string().contains("s3aled"), opened, "{what}");
        // It still reads what waits, and for whom.
        assert_eq!(body["summary"], "Creating project 'shop'", "{what}");
    }
}

#[tokio::test]
async fn the_requester_sees_their_request_as_theirs_to_withdraw_not_to_decide() {
    let db = mock()
        .append_exec_results([wrote(0), wrote(0)])
        .append_query_results([vec![request_row(41, ADMIN, "pending")]])
        .append_query_results([vec![user(ADMIN, true)]]);
    let app = app(db);

    let (status, _, body) = send(
        &app,
        Method::GET,
        "/approvals/requests/41",
        Some(admin()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["can_decide"], false);
    assert_eq!(body["can_cancel"], true);
}

#[tokio::test]
async fn a_missing_request_is_a_404_problem_naming_it() {
    let db = mock()
        .append_exec_results([wrote(0), wrote(0)])
        .append_query_results([Vec::<approval_requests::Model>::new()]);
    let app = app(db);

    let (status, content_type, problem) = send(
        &app,
        Method::GET,
        "/approvals/requests/404",
        Some(admin()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_problem(&content_type, &problem);
    assert_eq!(problem["title"], "Approval Request Not Found");
    assert!(problem["detail"]
        .as_str()
        .is_some_and(|detail| detail.contains("404")));
}

#[tokio::test]
async fn approving_runs_the_stored_request_and_audits_the_outcome() {
    let mut executed = request_row(41, REQUESTER, "executed");
    executed.decided_by = Some(ADMIN);
    executed.result_status = Some(200);
    let db = mock()
        .append_query_results([vec![request_row(41, REQUESTER, "pending")]])
        .append_query_results([vec![user(REQUESTER, false)]])
        // No password reset of theirs was approved; they are an administrator.
        .append_query_results([Vec::<approval_requests::Model>::new()])
        .append_query_results([count(1)])
        .append_query_results([vec![user(ADMIN, true)]])
        .append_query_results([vec![user_mfa_enrollments::Model {
            user_id: ADMIN,
            enrolled_at: Utc::now() - Duration::days(30),
        }]])
        .append_query_results([vec![settings_row(true)]])
        .append_query_results([vec![verified_session(ADMIN)]])
        .append_query_results([vec![administrator(ADMIN)]])
        .append_query_results([vec![settings_row(true)]])
        // The claim, the outcome, and the audit event marked as written.
        .append_exec_results([wrote(1), wrote(1), wrote(1)])
        // The requester's role again, right before the change runs.
        .append_query_results([count(1)])
        .append_query_results([vec![executed]])
        .append_query_results([vec![user(REQUESTER, false), user(ADMIN, true)]]);
    let app = app(db);

    let (status, _, body) = send(
        &app,
        Method::POST,
        "/approvals/requests/41/approve",
        Some(admin()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "executed");
    assert_eq!(body["decided_by"]["id"], ADMIN);
    assert_eq!(body["result_status"], 200);
    assert_eq!(
        *app.replayed.lock().expect("replay lock"),
        vec!["POST /api/projects?source=console".to_string()]
    );
    let events = app.audit.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation_type, "APPROVAL_GRANTED");
    assert_eq!(events[0].user_id, Some(ADMIN));
    assert_eq!(events[0].data["request_id"], 41);
    assert_eq!(events[0].data["requested_by"], REQUESTER);
    assert_eq!(events[0].data["outcome"], "executed");
    assert!(!events[0].data.to_string().contains("s3cret"));
}

#[tokio::test]
async fn approving_your_own_request_is_forbidden() {
    let db = mock().append_query_results([vec![request_row(41, ADMIN, "pending")]]);
    let app = app(db);

    let (status, content_type, problem) = send(
        &app,
        Method::POST,
        "/approvals/requests/41/approve",
        Some(admin()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_problem(&content_type, &problem);
    assert_eq!(problem["error_code"], "APPROVER_IS_REQUESTER");
    assert!(app.replayed.lock().expect("replay lock").is_empty());
    assert!(app.audit.events().is_empty());
}

#[tokio::test]
async fn an_administrators_api_key_cannot_approve_or_reject() {
    let key = AuthContext::new_api_key(
        user(ADMIN, true),
        Some(Role::Admin),
        None,
        "automation".to_string(),
        5,
    );
    for (uri, body) in [
        ("/approvals/requests/41/approve", None),
        ("/approvals/requests/41/reject", Some(serde_json::json!({}))),
    ] {
        let app = app(mock());
        let (status, content_type, problem) =
            send(&app, Method::POST, uri, Some(key.clone()), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_problem(&content_type, &problem);
        assert_eq!(problem["error_code"], "APPROVAL_SESSION_REQUIRED");
        assert!(app.replayed.lock().expect("replay lock").is_empty());
        assert_eq!(app.statements(), "");
    }
}

#[tokio::test]
async fn an_approver_who_has_not_verified_in_this_session_gets_the_step_up_response() {
    let db = mock()
        .append_query_results([vec![request_row(41, REQUESTER, "pending")]])
        .append_query_results([vec![user(REQUESTER, false)]])
        // No password reset of theirs was approved; they are an administrator.
        .append_query_results([Vec::<approval_requests::Model>::new()])
        .append_query_results([count(1)])
        .append_query_results([vec![user(ADMIN, true)]])
        .append_query_results([vec![user_mfa_enrollments::Model {
            user_id: ADMIN,
            enrolled_at: Utc::now() - Duration::days(30),
        }]])
        .append_query_results([vec![settings_row(true)]])
        .append_query_results([Vec::<sessions::Model>::new()]);
    let app = app(db);

    let (status, content_type, problem) = send(
        &app,
        Method::POST,
        "/approvals/requests/41/approve",
        Some(admin()),
        None,
    )
    .await;

    // The response every other step-up gives, so the console's verification
    // dialog handles it and retries.
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);
    assert_problem(&content_type, &problem);
    assert_eq!(problem["error_code"], "STEP_UP_REQUIRED");
    assert_eq!(problem["type"], "https://temps.sh/probs/step-up-required");
    assert!(app.replayed.lock().expect("replay lock").is_empty());
}

#[tokio::test]
async fn rejecting_records_the_note_and_audits_it() {
    let mut rejected = request_row(41, REQUESTER, "rejected");
    rejected.decided_by = Some(ADMIN);
    rejected.decision_note = Some("Wrong repository".to_string());
    let db = mock()
        .append_query_results([vec![request_row(41, REQUESTER, "pending")]])
        .append_exec_results([wrote(1)])
        .append_query_results([vec![rejected]])
        .append_query_results([vec![user(REQUESTER, false), user(ADMIN, true)]]);
    let app = app(db);

    let (status, _, body) = send(
        &app,
        Method::POST,
        "/approvals/requests/41/reject",
        Some(admin()),
        Some(serde_json::json!({ "note": "Wrong repository" })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "rejected");
    assert_eq!(body["decision_note"], "Wrong repository");
    assert_eq!(body["can_decide"], false);
    assert!(app.replayed.lock().expect("replay lock").is_empty());
    let events = app.audit.events();
    assert_eq!(events[0].operation_type, "APPROVAL_REJECTED");
    assert_eq!(events[0].data["note"], "Wrong repository");
}

#[tokio::test]
async fn the_requester_withdraws_their_own_request() {
    let db = mock()
        .append_query_results([vec![request_row(41, REQUESTER, "pending")]])
        .append_exec_results([wrote(1)])
        .append_query_results([vec![request_row(41, REQUESTER, "cancelled")]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let app = app(db);

    let (status, _, body) = send(
        &app,
        Method::POST,
        "/approvals/requests/41/cancel",
        Some(session_of(REQUESTER, Role::User)),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "cancelled");
    assert_eq!(app.audit.events()[0].operation_type, "APPROVAL_CANCELLED");
}

#[tokio::test]
async fn someone_else_cannot_withdraw_a_request() {
    let db = mock().append_query_results([vec![request_row(41, REQUESTER, "pending")]]);
    let app = app(db);

    let (status, content_type, problem) = send(
        &app,
        Method::POST,
        "/approvals/requests/41/cancel",
        Some(admin()),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_problem(&content_type, &problem);
    assert_eq!(problem["error_code"], "APPROVAL_NOT_REQUESTER");
    assert!(app.audit.events().is_empty());
}

// -- problem shapes ------------------------------------------------------------

#[test]
fn every_approval_error_maps_to_its_status_and_code() {
    let at = Utc::now();
    let cases: Vec<(ApprovalError, StatusCode, Option<&str>)> = vec![
        (
            ApprovalError::NotFound { request_id: 1 },
            StatusCode::NOT_FOUND,
            Some("NOT_FOUND"),
        ),
        (
            ApprovalError::NotPending {
                request_id: 1,
                status: "executed".to_string(),
            },
            StatusCode::CONFLICT,
            Some("APPROVAL_NOT_PENDING"),
        ),
        (
            ApprovalError::Expired {
                request_id: 1,
                expired_at: at,
            },
            StatusCode::CONFLICT,
            Some("APPROVAL_EXPIRED"),
        ),
        (
            ApprovalError::ApproverIsRequester {
                request_id: 1,
                user_id: 2,
            },
            StatusCode::FORBIDDEN,
            Some("APPROVER_IS_REQUESTER"),
        ),
        (
            ApprovalError::ApproverCreatedCredential {
                request_id: 1,
                user_id: 2,
            },
            StatusCode::FORBIDDEN,
            Some("APPROVER_IS_REQUESTER"),
        ),
        (
            ApprovalError::SessionRequired { request_id: 1 },
            StatusCode::FORBIDDEN,
            Some("APPROVAL_SESSION_REQUIRED"),
        ),
        (
            ApprovalError::ApproverMfaNotEnrolled {
                request_id: 1,
                user_id: 2,
            },
            StatusCode::FORBIDDEN,
            Some("APPROVER_MFA_REQUIRED"),
        ),
        (
            ApprovalError::ApproverMfaTooRecent {
                request_id: 1,
                user_id: 2,
                eligible_at: at,
            },
            StatusCode::FORBIDDEN,
            Some("APPROVER_MFA_TOO_RECENT"),
        ),
        (
            ApprovalError::ApproverMfaEnrollmentUnknown {
                request_id: 1,
                user_id: 2,
            },
            StatusCode::FORBIDDEN,
            Some("APPROVER_MFA_ENROLLMENT_UNKNOWN"),
        ),
        (
            ApprovalError::StepUpRequired {
                request_id: 1,
                user_id: 2,
            },
            StatusCode::PRECONDITION_REQUIRED,
            Some("STEP_UP_REQUIRED"),
        ),
        (
            ApprovalError::MissingPermission {
                request_id: 1,
                permission: "projects:create".to_string(),
            },
            StatusCode::FORBIDDEN,
            Some("APPROVER_PERMISSION_REQUIRED"),
        ),
        (
            ApprovalError::RequesterGone { request_id: 1 },
            StatusCode::CONFLICT,
            Some("APPROVAL_REQUESTER_GONE"),
        ),
        (
            ApprovalError::UnattributedCredential {
                request_id: 1,
                token_id: 9,
            },
            StatusCode::CONFLICT,
            Some("APPROVAL_REQUESTER_UNATTRIBUTED"),
        ),
        (
            ApprovalError::NotRequester { request_id: 1 },
            StatusCode::FORBIDDEN,
            Some("APPROVAL_NOT_REQUESTER"),
        ),
        (
            ApprovalError::NoteTooLong {
                request_id: 1,
                length: 501,
                limit: 500,
            },
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            ApprovalError::Clearance(temps_core::ClearanceRefused::RunEnded {
                request_id: 1,
                action: "change_approval_settings".to_string(),
            }),
            StatusCode::CONFLICT,
            Some("APPROVAL_RUN_ENDED"),
        ),
        (
            ApprovalError::ReplayUnavailable { request_id: 1 },
            StatusCode::SERVICE_UNAVAILABLE,
            None,
        ),
        (
            ApprovalError::InvalidSettings {
                field: "request_ttl_hours",
                reason: "0 is outside 1 to 720 hours".to_string(),
            },
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            ApprovalError::RequesterAllowedLess {
                request_id: 1,
                user_id: 3,
            },
            StatusCode::CONFLICT,
            Some("APPROVAL_REQUESTER_LOST_PERMISSION"),
        ),
        (
            ApprovalError::NoEligibleApprover {
                user_id: 2,
                min_age_hours: 24,
            },
            StatusCode::CONFLICT,
            Some("APPROVALS_NO_ELIGIBLE_APPROVER"),
        ),
        (
            ApprovalError::Encryption {
                operation: "decrypt",
                request_id: 1,
                reason: "bad key".to_string(),
            },
            StatusCode::INTERNAL_SERVER_ERROR,
            Some("INTERNAL_SERVER_ERROR"),
        ),
        (
            ApprovalError::Database(sea_orm::DbErr::Custom("connection lost".to_string())),
            StatusCode::INTERNAL_SERVER_ERROR,
            Some("INTERNAL_SERVER_ERROR"),
        ),
    ];
    for (error, status, code) in cases {
        let name = format!("{error:?}");
        let problem = Problem::from(error);
        assert_eq!(problem.status_code, status, "{name}");
        assert_eq!(
            problem
                .body
                .get("error_code")
                .and_then(|code| code.as_str()),
            code,
            "{name}"
        );
        assert!(problem.body.contains_key("title"), "{name}");
        assert!(problem.body.contains_key("detail"), "{name}");
    }
}

#[test]
fn internal_failures_do_not_leak_their_cause() {
    let problem = Problem::from(ApprovalError::Database(sea_orm::DbErr::Custom(
        "password authentication failed for user temps".to_string(),
    )));
    assert!(!format!("{:?}", problem.body).contains("password authentication"));
    let problem = Problem::from(ApprovalError::Encryption {
        operation: "decrypt",
        request_id: 1,
        reason: "aead tag mismatch".to_string(),
    });
    assert!(!format!("{:?}", problem.body).contains("aead"));
}
