// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::body::Bytes;
use axum::http::{Request, StatusCode};
use axum::Router;
use sea_orm::{DatabaseBackend, DbErr, IntoActiveModel, MockDatabase, MockExecResult, Value};
use temps_core::{ApprovalDetail, ChangeRequester};
use temps_entities::{approval_settings, user_roles};

use super::*;
use crate::permissions::Role;

const REQUESTER: i32 = 3;
const APPROVER: i32 = 7;
const SESSION: i32 = 11;
const STORED_BODY: &[u8] = br#"{"name":"shop","main_branch":"main"}"#;

fn encryption() -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(&"7a".repeat(32)).expect("fixed test key must be valid"))
}

fn user(id: i32, mfa_enabled: bool) -> users::Model {
    let now = Utc::now();
    users::Model {
        id,
        name: format!("Person {id}"),
        email: format!("person-{id}@example.com"),
        password_hash: None,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    }
}

fn request_row(
    id: i32,
    requested_by: Option<i32>,
    status: ApprovalStatus,
) -> approval_requests::Model {
    let now = Utc::now();
    approval_requests::Model {
        id,
        action: "create_project".to_string(),
        status: status.as_str().to_string(),
        requester_kind: ChangeRequesterKind::UserSession.as_str().to_string(),
        requested_by,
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
            .encrypt(STORED_BODY)
            .expect("test body encrypts"),
        precondition: None,
        decided_by: None,
        decision_note: None,
        result_status: None,
        error: None,
        expires_at: now + Duration::hours(24),
        created_at: now - Duration::minutes(5),
        decided_at: None,
        finished_at: None,
        audit_due_at: None,
    }
}

/// A request asked with a credential rather than a session.
fn asked_with(
    kind: ChangeRequesterKind,
    requested_by: Option<i32>,
    credential_id: i32,
) -> approval_requests::Model {
    let mut row = request_row(41, requested_by, ApprovalStatus::Pending);
    row.requester_kind = kind.as_str().to_string();
    row.requester_credential_id = Some(credential_id);
    row
}

fn deployment_token(
    id: i32,
    created_by: Option<i32>,
    is_active: bool,
) -> temps_entities::deployment_tokens::Model {
    let now = Utc::now();
    temps_entities::deployment_tokens::Model {
        id,
        project_id: 5,
        environment_id: None,
        deployment_id: None,
        name: "pipeline".to_string(),
        token_hash: "hash".to_string(),
        token_prefix: "dt_abcde".to_string(),
        encrypted_token: None,
        permissions: None,
        is_active,
        expires_at: None,
        rotated_at: None,
        last_used_at: None,
        created_at: now,
        updated_at: now,
        created_by,
        sandbox_id: None,
        auto_injected: false,
        managed_purpose: None,
    }
}

fn api_key(id: i32, user_id: i32, created_by: Option<i32>) -> temps_entities::api_keys::Model {
    let now = Utc::now();
    temps_entities::api_keys::Model {
        id,
        name: "automation".to_string(),
        key_hash: "hash".to_string(),
        key_prefix: "tk_abcde".to_string(),
        user_id,
        created_by_user_id: created_by,
        role_type: "admin".to_string(),
        permissions: None,
        is_active: true,
        expires_at: None,
        rotated_at: None,
        last_used_at: None,
        created_at: now,
        updated_at: now,
        service_id: None,
        project_id: None,
        environment_id: None,
        bundle_id: None,
        allowed_cidrs: None,
    }
}

fn pending(id: i32) -> approval_requests::Model {
    request_row(id, Some(REQUESTER), ApprovalStatus::Pending)
}

fn enrollment(user_id: i32, hours_ago: i64) -> user_mfa_enrollments::Model {
    user_mfa_enrollments::Model {
        user_id,
        enrolled_at: Utc::now() - Duration::hours(hours_ago),
    }
}

fn settings_row(enabled: bool, min_age_hours: i32, ttl_hours: i32) -> approval_settings::Model {
    let now = Utc::now();
    approval_settings::Model {
        id: approval_settings::SETTINGS_ROW_ID,
        enabled,
        approver_mfa_min_age_hours: min_age_hours,
        request_ttl_hours: ttl_hours,
        updated_by: Some(APPROVER),
        created_at: now,
        updated_at: now,
    }
}

fn session(step_up_expires_at: Option<chrono::DateTime<Utc>>) -> sessions::Model {
    sessions::Model {
        id: SESSION,
        user_id: APPROVER,
        session_token: "redacted".to_string(),
        expires_at: Utc::now() + Duration::days(1),
        mfa_pending: false,
        step_up_expires_at,
        mfa_pending_origin: None,
        mfa_failed_attempts: 0,
        created_at: None,
        last_seen_at: Utc::now(),
    }
}

/// The browser session a request was asked in.
const REQUESTER_SESSION: i32 = 31;

fn requester_session() -> sessions::Model {
    sessions::Model {
        id: REQUESTER_SESSION,
        user_id: REQUESTER,
        ..session(None)
    }
}

fn asked_in_session(session_id: i32) -> approval_requests::Model {
    asked_with(
        ChangeRequesterKind::UserSession,
        Some(REQUESTER),
        session_id,
    )
}

fn verified_session() -> sessions::Model {
    session(Some(Utc::now() + Duration::minutes(5)))
}

fn approver() -> AuthContext {
    AuthContext::new_persisted_session(user(APPROVER, true), Role::Admin, SESSION)
}

fn updated(rows_affected: u64) -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected,
    }
}

fn count_row(count: i64) -> Vec<BTreeMap<&'static str, Value>> {
    vec![BTreeMap::from([("num_items", Value::BigInt(Some(count)))])]
}

fn none<M>() -> Vec<M> {
    Vec::new()
}

/// What the stand-in for the API router received.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    uri: String,
    body: Vec<u8>,
    content_type: Option<String>,
    acting_user: Option<i32>,
    /// Whose change it is, as the replayed handler sees it.
    requested_by: Option<i32>,
    approved: Option<(i32, String)>,
    /// The state the approval was held against, as the replayed handler sees it.
    precondition: Option<String>,
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Seen>>>);

impl Recorder {
    fn seen(&self) -> Vec<Seen> {
        self.0.lock().expect("recorder lock").clone()
    }
}

/// A router that records every request and answers `status` with `body`.
fn recording_router(recorder: &Recorder, status: StatusCode, body: &'static str) -> Router {
    let recorder = recorder.clone();
    Router::new().fallback(move |request: Request<axum::body::Body>| {
        let recorder = recorder.clone();
        async move {
            let (parts, body_stream) = request.into_parts();
            let bytes: Bytes = axum::body::to_bytes(body_stream, usize::MAX)
                .await
                .expect("test body reads");
            recorder.0.lock().expect("recorder lock").push(Seen {
                method: parts.method.to_string(),
                uri: parts.uri.to_string(),
                body: bytes.to_vec(),
                content_type: parts
                    .headers
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string),
                acting_user: parts
                    .extensions
                    .get::<AuthContext>()
                    .and_then(AuthContext::user_id_opt),
                approved: parts
                    .extensions
                    .get::<ApprovedChange>()
                    .map(|approved| (approved.request_id(), approved.action().to_string())),
                requested_by: parts
                    .extensions
                    .get::<ApprovedChange>()
                    .and_then(ApprovedChange::requested_by),
                precondition: parts
                    .extensions
                    .get::<ApprovedChange>()
                    .and_then(ApprovedChange::precondition)
                    .map(str::to_string),
            });
            (status, body)
        }
    })
}

fn service_with(
    db: MockDatabase,
    router: Option<Router>,
) -> (ApprovalService, Arc<DatabaseConnection>) {
    let db = Arc::new(db.into_connection());
    let replay = Arc::new(ApprovalReplayHandle::new());
    if let Some(router) = router {
        replay.set(router);
    }
    (ApprovalService::new(db.clone(), encryption(), replay), db)
}

/// Every statement the service ran, as text, to assert what was written.
fn statements(service: ApprovalService, db: Arc<DatabaseConnection>) -> String {
    drop(service);
    let db = Arc::try_unwrap(db).expect("the service held the only other handle");
    statement_text(db.into_transaction_log())
}

/// The SQL of each statement as written (`Debug` would escape its quotes),
/// one per line with its bound values, or empty when nothing ran.
fn statement_text(log: Vec<sea_orm::Transaction>) -> String {
    log.iter()
        .flat_map(|transaction| transaction.statements())
        .map(|statement| format!("{} -- {:?}", statement.sql, statement.values))
        .collect::<Vec<_>>()
        .join("\n")
}

fn mock() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

/// The administrator role as `user_id` holds it since `hours_ago`.
fn administrator(user_id: i32, hours_ago: i64) -> user_roles::Model {
    let promoted = Utc::now() - Duration::hours(hours_ago);
    user_roles::Model {
        id: 1,
        user_id,
        role_id: 1,
        created_at: promoted,
        updated_at: promoted,
    }
}

/// The reads about a requester who passes every rule: their account exists,
/// no password reset of theirs was approved, and they are an administrator
/// (`current_session_role` counts the grants).
fn permitted_requester(db: MockDatabase) -> MockDatabase {
    db.append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
}

/// The reads about an approver who passes every rule, with a factor and an
/// administrator role that are `hours_ago` old, under `settings`.
fn qualified_approver(
    db: MockDatabase,
    hours_ago: i64,
    settings: approval_settings::Model,
) -> MockDatabase {
    db.append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, hours_ago)]])
        .append_query_results([vec![settings.clone()]])
        .append_query_results([vec![verified_session()]])
        .append_query_results([vec![administrator(APPROVER, hours_ago)]])
        .append_query_results([vec![settings]])
}

/// The reads an approval makes for an approver who passes every rule, up to
/// the compare-and-set.
fn eligible_approver(db: MockDatabase, request: approval_requests::Model) -> MockDatabase {
    qualified_approver(
        permitted_requester(db.append_query_results([vec![request]])),
        48,
        settings_row(true, 24, 24),
    )
}

fn new_request(body: &'static [u8]) -> NewChangeRequest {
    NewChangeRequest {
        action: "create_project",
        requester: ChangeRequester {
            kind: ChangeRequesterKind::UserSession,
            user_id: Some(REQUESTER),
            credential_id: None,
        },
        project_id: None,
        environment_id: None,
        target_user_id: None,
        required_permission: "projects:create".to_string(),
        requester_grant: "user".to_string(),
        summary: "Creating project 'shop'".to_string(),
        details: vec![ApprovalDetail::new("Name", "shop")],
        request: ReplayableRequest {
            method: Method::POST,
            uri: "/api/projects".to_string(),
            body: Bytes::from_static(body),
        },
        precondition: None,
    }
}

// -- recording ---------------------------------------------------------------

/// The requester lock `record` takes before it looks anything up.
fn locked(db: MockDatabase) -> MockDatabase {
    db.append_exec_results([MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }])
}

#[test]
fn the_requester_lock_is_keyed_like_the_pending_count() {
    let mut by_account = new_request(STORED_BODY);
    by_account.requester.user_id = Some(7);
    by_account.requester.credential_id = Some(3);
    let mut same_account_other_key = by_account.clone();
    same_account_other_key.requester.credential_id = Some(4);
    // One account is one requester whatever credential it used: the pending
    // limit counts the account.
    assert_eq!(
        requester_lock_key(&by_account),
        requester_lock_key(&same_account_other_key)
    );
    let mut token = new_request(STORED_BODY);
    token.requester.user_id = None;
    token.requester.kind = ChangeRequesterKind::DeploymentToken;
    token.requester.credential_id = Some(3);
    let mut other_token = token.clone();
    other_token.requester.credential_id = Some(4);
    assert_ne!(requester_lock_key(&token), requester_lock_key(&other_token));
    assert_ne!(requester_lock_key(&token), requester_lock_key(&by_account));
}

#[tokio::test]
async fn recording_stores_a_pending_request_with_an_encrypted_body_and_the_configured_expiry() {
    let mut stored = pending(41);
    stored.expires_at = Utc::now() + Duration::hours(6);
    let db = locked(mock())
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(0)])
        .append_query_results([vec![settings_row(true, 24, 6)]])
        .append_query_results([vec![stored.clone()]]);
    let (service, db) = service_with(db, None);

    let before = Utc::now();
    let ticket = service
        .request_approval(new_request(STORED_BODY))
        .await
        .expect("the request is recorded");

    assert_eq!(ticket.id, 41);
    assert_eq!(ticket.action, "create_project");
    assert_eq!(ticket.expires_at, stored.expires_at);

    let log = statements(service, db);
    assert!(log.contains(r#"INSERT INTO "approval_requests""#), "{log}");
    assert!(log.contains("pending"), "{log}");
    // The lookup, the count and the insert run under the requester's lock,
    // in one transaction that commits the insert.
    let lock = log
        .find("pg_advisory_xact_lock")
        .expect("the requester lock is taken");
    let lookup = log
        .find(r#"FROM "approval_requests""#)
        .expect("the lookup runs");
    assert!(lock < lookup, "{log}");
    assert!(log.contains("approval-requester:user:"), "{log}");
    assert!(log.contains("COMMIT"), "{log}");
    // The body is stored encrypted, never as it arrived.
    assert!(!log.contains("main_branch"), "{log}");
    // Expiry comes from the configured six hours, not the default 24.
    let expected = (before + Duration::hours(6)).format("%Y-%m-%d").to_string();
    assert!(log.contains(&expected), "{log}");
}

#[tokio::test]
async fn asking_again_for_the_same_change_returns_the_waiting_request() {
    let db = locked(mock()).append_query_results([vec![pending(41)]]);
    let (service, db) = service_with(db, None);

    let ticket = service
        .request_approval(new_request(STORED_BODY))
        .await
        .expect("the waiting request answers");

    assert_eq!(ticket.id, 41);
    let log = statements(service, db);
    assert!(!log.contains("INSERT"), "{log}");
    // Matched on the credential as well as the account.
    assert!(
        log.contains(r#""requester_credential_id" IS NULL"#),
        "{log}"
    );
    assert!(log.contains(r#""requester_kind" = "#), "{log}");
}

#[tokio::test]
async fn a_later_request_with_other_parameters_is_its_own_request() {
    // The first request is looked up by the digest of what was sent. A
    // different body has a different digest, so it does not find (or
    // replace) the first one: it is recorded beside it.
    let first = request_digest(&new_request(STORED_BODY).request);
    let later = request_digest(&new_request(br#"{"name":"shop","main_branch":"other"}"#).request);
    assert_ne!(first, later);

    let db = locked(mock())
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([none::<approval_settings::Model>()])
        .append_query_results([vec![pending(42)]]);
    let (service, db) = service_with(db, None);
    let ticket = service
        .request_approval(new_request(br#"{"name":"shop","main_branch":"other"}"#))
        .await
        .expect("the later request is recorded");

    assert_eq!(ticket.id, 42);
    let log = statements(service, db);
    assert!(log.contains(&later), "{log}");
    assert!(log.contains(r#"INSERT INTO "approval_requests""#), "{log}");
    assert!(!log.contains("UPDATE"), "{log}");
}

#[tokio::test]
async fn the_digest_covers_the_method_the_path_and_the_body() {
    let base = new_request(STORED_BODY).request;
    let mut other_method = base.clone();
    other_method.method = Method::PUT;
    let mut other_path = base.clone();
    other_path.uri = "/api/projects/9".to_string();
    assert_ne!(request_digest(&base), request_digest(&other_method));
    assert_ne!(request_digest(&base), request_digest(&other_path));
    assert_eq!(request_digest(&base), request_digest(&base.clone()));
}

#[tokio::test]
async fn a_requester_at_the_pending_limit_is_refused() {
    let db = locked(mock())
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(MAX_PENDING_PER_REQUESTER as i64)]);
    let (service, db) = service_with(db, None);

    let error = service
        .request_approval(new_request(STORED_BODY))
        .await
        .expect_err("the limit refuses");

    assert!(matches!(
        error,
        ChangeApprovalError::TooManyPending {
            action: "create_project",
            pending: MAX_PENDING_PER_REQUESTER,
            limit: MAX_PENDING_PER_REQUESTER,
        }
    ));
    assert!(!statements(service, db).contains("INSERT"));
}

#[tokio::test]
async fn a_body_too_large_to_hold_is_refused_before_any_query() {
    let (service, db) = service_with(mock(), None);
    let mut request = new_request(STORED_BODY);
    request.request.body = Bytes::from(vec![b'a'; MAX_HELD_REQUEST_BYTES + 1]);

    let error = service
        .request_approval(request)
        .await
        .expect_err("too large");

    assert!(matches!(
        error,
        ChangeApprovalError::RequestTooLarge { action: "create_project", bytes, limit }
            if bytes == MAX_HELD_REQUEST_BYTES + 1 && limit == MAX_HELD_REQUEST_BYTES
    ));
    assert_eq!(statements(service, db), "");
}

#[tokio::test]
async fn a_database_error_while_recording_is_a_storage_error_naming_the_action() {
    let db = locked(mock()).append_query_errors([DbErr::Custom("connection lost".to_string())]);
    let (service, _db) = service_with(db, None);

    let error = service
        .request_approval(new_request(STORED_BODY))
        .await
        .expect_err("storage fails");

    assert!(matches!(
        &error,
        ChangeApprovalError::Storage { action: "create_project", reason } if reason.contains("connection lost")
    ));
}

// -- approving ---------------------------------------------------------------

#[tokio::test]
async fn an_approval_runs_the_stored_request_unchanged_as_the_approver() {
    let recorder = Recorder::default();
    let mut executed = pending(41);
    executed.status = ApprovalStatus::Executed.as_str().to_string();
    executed.decided_by = Some(APPROVER);
    executed.result_status = Some(200);
    let db = eligible_approver(mock(), pending(41))
        .append_exec_results([updated(1), updated(1)])
        // The requester's role again, right before the change runs.
        .append_query_results([count_row(1)])
        .append_query_results([vec![executed]])
        .append_query_results([vec![user(REQUESTER, false), user(APPROVER, true)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let view = service
        .approve(41, &approver())
        .await
        .expect("the approval runs");

    assert_eq!(view.request.status, "executed");
    assert_eq!(
        view.requester.as_ref().map(|person| person.id),
        Some(REQUESTER)
    );
    assert_eq!(
        view.decided_by.as_ref().map(|person| person.id),
        Some(APPROVER)
    );
    // Exactly the stored method, path, query and bytes; under the approver's
    // identity; carrying the approval for this request and action.
    assert_eq!(
        recorder.seen(),
        vec![Seen {
            method: "POST".to_string(),
            uri: "/api/projects?source=console".to_string(),
            body: STORED_BODY.to_vec(),
            content_type: Some("application/json".to_string()),
            acting_user: Some(APPROVER),
            requested_by: Some(REQUESTER),
            approved: Some((41, "create_project".to_string())),
            precondition: None,
        }]
    );
    let log = statements(service, db);
    assert!(log.contains("executing"), "{log}");
    assert!(log.contains("executed"), "{log}");
}

/// The rights a replayed handler is given for a requester whose role is read
/// as an administrator's `admin_grants` times.
async fn rights_handed_to_the_handler(admin_grants: i64) -> temps_core::RequesterRights {
    let handed = Arc::new(Mutex::new(None));
    let router = {
        let handed = handed.clone();
        Router::new().fallback(move |request: Request<axum::body::Body>| {
            let handed = handed.clone();
            async move {
                *handed.lock().expect("rights lock") = request
                    .extensions()
                    .get::<ApprovedChange>()
                    .map(|approved| approved.requester_rights().clone());
                StatusCode::OK
            }
        })
    };
    let mut executed = pending(41);
    executed.status = ApprovalStatus::Executed.as_str().to_string();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(admin_grants)]);
    let db = qualified_approver(db, 48, settings_row(true, 24, 24))
        .append_exec_results([updated(1), updated(1)])
        .append_query_results([count_row(admin_grants)])
        .append_query_results([vec![executed]])
        .append_query_results([vec![user(REQUESTER, false), user(APPROVER, true)]]);
    let (service, _db) = service_with(db, Some(router));

    service.approve(41, &approver()).await.expect("approved");

    let rights = handed.lock().expect("rights lock").take();
    rights.expect("the handler ran with an approval")
}

#[tokio::test]
async fn an_approval_hands_the_handler_the_requesters_rights_not_the_approvers() {
    // The approver administers the instance; an ordinary user asked.
    let settings_write = Permission::SettingsWrite.to_string();
    let user_rights = rights_handed_to_the_handler(0).await;
    assert!(!user_rights.administers);
    assert!(user_rights
        .permissions
        .contains(&Permission::ProjectsCreate.to_string()));
    assert!(!user_rights.permissions.contains(&settings_write));

    let admin_rights = rights_handed_to_the_handler(1).await;
    assert!(admin_rights.administers);
    assert!(admin_rights.permissions.contains(&settings_write));
}

#[tokio::test]
async fn an_approval_hands_the_handler_the_state_the_request_was_held_against() {
    // The replayed handler compares it with the target as it is now and
    // refuses a change that would overwrite something done since.
    let recorder = Recorder::default();
    let mut held = pending(41);
    held.precondition = Some("state-when-held".to_string());
    let mut executed = held.clone();
    executed.status = ApprovalStatus::Executed.as_str().to_string();
    executed.decided_by = Some(APPROVER);
    let db = eligible_approver(mock(), held)
        .append_exec_results([updated(1), updated(1)])
        // The requester's role again, right before the change runs.
        .append_query_results([count_row(1)])
        .append_query_results([vec![executed]])
        .append_query_results([vec![user(REQUESTER, false), user(APPROVER, true)]]);
    let (service, _db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    service.approve(41, &approver()).await.expect("approved");

    let seen = recorder.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].precondition.as_deref(), Some("state-when-held"));
}

#[tokio::test]
async fn a_run_that_fails_is_recorded_as_failed_with_the_reason() {
    let recorder = Recorder::default();
    let mut failed = pending(41);
    failed.status = ApprovalStatus::Failed.as_str().to_string();
    failed.result_status = Some(409);
    failed.error = Some("Project slug is taken".to_string());
    let db = eligible_approver(mock(), pending(41))
        .append_exec_results([updated(1), updated(1)])
        // The requester's role again, right before the change runs.
        .append_query_results([count_row(1)])
        .append_query_results([vec![failed]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let router = recording_router(
        &recorder,
        StatusCode::CONFLICT,
        r#"{"title":"Conflict","detail":"Project slug is taken"}"#,
    );
    let (service, db) = service_with(db, Some(router));

    let view = service
        .approve(41, &approver())
        .await
        .expect("a failed run is still an answered approval");

    assert_eq!(view.request.status, "failed");
    assert_eq!(recorder.seen().len(), 1);
    let log = statements(service, db);
    assert!(log.contains("failed"), "{log}");
    assert!(log.contains("Project slug is taken"), "{log}");
    assert!(log.contains("409"), "{log}");
}

#[tokio::test(start_paused = true)]
async fn a_run_that_never_answers_is_recorded_as_interrupted_not_failed() {
    let mut interrupted = pending(41);
    interrupted.status = ApprovalStatus::Interrupted.as_str().to_string();
    let db = eligible_approver(mock(), pending(41))
        .append_exec_results([updated(1), updated(1)])
        // The requester's role again, right before the change runs.
        .append_query_results([count_row(1)])
        .append_query_results([vec![interrupted]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let handed = Arc::new(Mutex::new(None));
    let to_handler = handed.clone();
    let never = Router::new().fallback(
        move |axum::Extension(approved): axum::Extension<temps_core::ApprovedChange>| async move {
            assert!(!approved.run().has_ended(), "its time has just begun");
            *to_handler.lock().expect("handed lock") = Some(approved);
            std::future::pending::<()>().await;
            StatusCode::OK
        },
    );
    let (service, db) = service_with(db, Some(never));

    service.approve(41, &approver()).await.expect("answered");

    // A handler that went on by itself is told that it is too late to write.
    let handed = handed.lock().expect("handed lock").take();
    assert!(handed.expect("the change ran").run().has_ended());

    let log = statements(service, db);
    assert!(log.contains("interrupted"), "{log}");
    assert!(log.contains("may or may not have"), "{log}");
    assert!(!log.contains(r#""failed""#), "{log}");
}

/// Its write can no longer be called back, so what it answers is recorded, and
/// not that nobody knows.
#[tokio::test(start_paused = true)]
async fn a_run_that_is_writing_when_its_time_is_over_is_waited_for() {
    for (takes, status, recorded) in [
        (FINISH_TIMEOUT / 2, ApprovalStatus::Executed, "executed"),
        // Not for ever: the sweep would call it interrupted soon after.
        (
            FINISH_TIMEOUT * 2,
            ApprovalStatus::Interrupted,
            "interrupted",
        ),
    ] {
        let mut done = pending(41);
        done.status = status.as_str().to_string();
        let db = eligible_approver(mock(), pending(41))
            .append_exec_results([updated(1), updated(1)])
            .append_query_results([count_row(1)])
            .append_query_results([vec![done]])
            .append_query_results([vec![user(REQUESTER, false)]]);
        let slow = Router::new().fallback(
            move |axum::Extension(approved): axum::Extension<temps_core::ApprovedChange>| async move {
                assert!(approved.run().start(), "in time");
                tokio::time::sleep(RUN_TIMEOUT + takes).await;
                StatusCode::OK
            },
        );
        let (service, db) = service_with(db, Some(slow));
        service.approve(41, &approver()).await.expect("answered");
        let log = statements(service, db);
        for outcome in ["executed", "interrupted"] {
            let said = log.contains(&format!("\"{outcome}\""));
            assert_eq!(said, outcome == recorded, "{outcome}: {log}");
        }
    }
}

/// A handler that runs on no task of its own is stopped here. A row or a lock
/// it held would otherwise hold up recording that it was.
#[tokio::test(start_paused = true)]
async fn a_stopped_run_is_gone_before_its_outcome_is_recorded() {
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let held = lock.clone();
    let waiting = Router::new().fallback(move || async move {
        let _guard = held.lock().await;
        std::future::pending::<()>().await;
    });
    let stored = ReplayableRequest {
        method: Method::POST,
        uri: "/projects".to_string(),
        body: Bytes::new(),
    };
    let outcome = run_in_time(
        waiting,
        &stored,
        approver(),
        ApprovedChange::new(41, "create_project"),
    )
    .await;
    assert_eq!(outcome.status, None);
    assert!(outcome
        .error
        .is_some_and(|error| error.contains("30 minutes")));
    assert!(lock.try_lock().is_ok());
}

// -- the audit event of a decision ---------------------------------------------

/// An audit log that is down until told otherwise.
#[derive(Default)]
struct FlakyAudit {
    up: std::sync::atomic::AtomicBool,
    written: Mutex<Vec<serde_json::Value>>,
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for FlakyAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        if !self.up.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(temps_core::AuditError::Write {
                operation: operation.operation_type(),
                source: "the audit log is down".into(),
            });
        }
        let mut event: serde_json::Value =
            serde_json::from_str(&temps_core::AuditOperation::serialize(operation)?)
                .expect("an audit event is JSON");
        event["operation"] = operation.operation_type().into();
        event["acting_user"] = operation.user_id().into();
        self.written.lock().expect("audit lock").push(event);
        Ok(())
    }
}

#[tokio::test]
async fn an_audit_event_that_could_not_be_written_is_written_later() {
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let requester = real_requester(db.as_ref(), "asked@example.test").await;
    let approver = real_requester(db.as_ref(), "approved@example.test").await;
    let service = ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    );
    // Two approvals: one ran and its event is being written; the other was
    // cut off by a restart, so nobody was left to write its event.
    let insert = |status: ApprovalStatus, digest: &str, decided_at| {
        let mut row: approval_requests::ActiveModel =
            request_row(0, Some(requester), status).into();
        row.id = sea_orm::ActiveValue::NotSet;
        row.request_digest = Set(digest.to_string());
        row.decided_by = Set(Some(approver));
        row.decided_at = Set(Some(decided_at));
        row.audit_due_at = Set((status == ApprovalStatus::Executed).then(Utc::now));
        let db = db.clone();
        async move { row.insert(db.as_ref()).await.expect("insert request") }
    };
    let executed = insert(ApprovalStatus::Executed, "ran", Utc::now()).await;
    let cut_off = insert(
        ApprovalStatus::Executing,
        "cut-off",
        Utc::now() - Duration::hours(2),
    )
    .await;
    let audit = FlakyAudit::default();
    let context = temps_core::AuditContext {
        user_id: approver,
        ip_address: None,
        user_agent: "browser".to_string(),
    };
    let due = |id: i32| {
        let db = db.clone();
        async move {
            approval_requests::Entity::find_by_id(id)
                .one(db.as_ref())
                .await
                .expect("read request")
                .expect("the request exists")
                .audit_due_at
        }
    };

    service.audit_decision(&audit, context, &executed).await;
    assert!(due(executed.id).await.is_some(), "still owed");

    service.settle_overdue().await.expect("settled");
    audit.up.store(true, std::sync::atomic::Ordering::SeqCst);
    service.deliver_due_audits(&audit).await.expect("delivered");
    // Delivered once: nothing is due any more.
    service.deliver_due_audits(&audit).await.expect("delivered");

    let mut written = audit.written.lock().expect("audit lock").clone();
    written.sort_by_key(|event| event["request_id"].as_i64());
    let seen: Vec<_> = written
        .iter()
        .map(|event| {
            (
                event["request_id"].as_i64(),
                event["operation"].as_str(),
                event["requested_by"].as_i64(),
                event["acting_user"].as_i64(),
                event["outcome"].as_str(),
            )
        })
        .collect();
    let link = |id: i32, outcome| {
        (
            Some(i64::from(id)),
            Some("APPROVAL_GRANTED"),
            Some(i64::from(requester)),
            Some(i64::from(approver)),
            Some(outcome),
        )
    };
    assert_eq!(
        seen,
        vec![
            link(executed.id, "executed"),
            link(cut_off.id, "interrupted")
        ]
    );
    assert_eq!(due(executed.id).await, None);
    assert_eq!(due(cut_off.id).await, None);
}

/// The rule under test refused the approval: nothing ran and nothing was
/// written.
fn assert_nothing_ran(recorder: &Recorder, service: ApprovalService, db: Arc<DatabaseConnection>) {
    assert!(recorder.seen().is_empty(), "the stored request ran");
    let log = statements(service, db);
    assert!(!log.contains("UPDATE"), "{log}");
}

#[tokio::test]
async fn the_requester_cannot_approve_their_own_request() {
    let recorder = Recorder::default();
    let db = mock().append_query_results([vec![request_row(
        41,
        Some(APPROVER),
        ApprovalStatus::Pending,
    )]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(matches!(
        error,
        ApprovalError::ApproverIsRequester {
            request_id: 41,
            user_id: APPROVER
        }
    ));
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn machine_credentials_cannot_approve() {
    let api_key = AuthContext::new_api_key(
        user(APPROVER, true),
        Some(Role::Admin),
        None,
        "automation".to_string(),
        5,
    );
    let cli_token = AuthContext::new_cli_token(user(APPROVER, true), Role::Admin);
    let deployment_token = AuthContext::new_deployment_token(
        1,
        None,
        None,
        9,
        "deploy".to_string(),
        vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
    );
    // A session the server holds no row for cannot be stepped up either.
    let unpersisted_session = AuthContext::new_session(user(APPROVER, true), Role::Admin);

    for credential in [api_key, cli_token, deployment_token, unpersisted_session] {
        let recorder = Recorder::default();
        let (service, db) = service_with(
            mock(),
            Some(recording_router(&recorder, StatusCode::OK, "{}")),
        );

        let error = service.approve(41, &credential).await.expect_err("refused");

        assert!(
            matches!(error, ApprovalError::SessionRequired { request_id: 41 }),
            "{error:?}"
        );
        // Refused before the request is even read.
        assert!(recorder.seen().is_empty());
        assert_eq!(statements(service, db), "");
    }
}

#[tokio::test]
async fn an_approver_without_the_actions_own_permission_is_refused() {
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));
    let reader = AuthContext::new_persisted_session(user(APPROVER, true), Role::Reader, SESSION);

    let error = service.approve(41, &reader).await.expect_err("refused");

    assert!(matches!(
        &error,
        ApprovalError::MissingPermission { request_id: 41, permission } if permission == "projects:create"
    ));
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn an_approver_without_a_second_factor_is_refused() {
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
        // Read fresh: the factor was removed since the session started.
        .append_query_results([vec![user(APPROVER, false)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(matches!(
        error,
        ApprovalError::ApproverMfaNotEnrolled {
            request_id: 41,
            user_id: APPROVER
        }
    ));
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn an_approver_whose_enrolment_time_is_unknown_is_refused() {
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([none::<user_mfa_enrollments::Model>()]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(matches!(
        error,
        ApprovalError::ApproverMfaEnrollmentUnknown {
            request_id: 41,
            user_id: APPROVER
        }
    ));
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_second_factor_enrolled_too_recently_cannot_approve() {
    let recorder = Recorder::default();
    let recent = enrollment(APPROVER, 2);
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![recent.clone()]])
        .append_query_results([vec![settings_row(true, 24, 24)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    match error {
        ApprovalError::ApproverMfaTooRecent {
            request_id: 41,
            user_id: APPROVER,
            eligible_at,
        } => assert_eq!(eligible_at, recent.enrolled_at + Duration::hours(24)),
        other => panic!("expected ApproverMfaTooRecent, got {other:?}"),
    }
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn the_minimum_enrolment_age_is_the_configured_one() {
    // The same two-hour-old factor approves when the period is one hour.
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 2)]])
        .append_query_results([vec![settings_row(true, 1, 24)]])
        .append_query_results([vec![verified_session()]])
        .append_query_results([vec![administrator(APPROVER, 2)]])
        .append_query_results([vec![settings_row(true, 1, 24)]])
        .append_exec_results([updated(1), updated(1)])
        // The requester's role again, right before the change runs.
        .append_query_results([count_row(1)])
        .append_query_results([vec![request_row(
            41,
            Some(REQUESTER),
            ApprovalStatus::Executed,
        )]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let (service, _db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    service
        .approve(41, &approver())
        .await
        .expect("old enough for a one-hour period");

    assert_eq!(recorder.seen().len(), 1);
}

#[tokio::test]
async fn an_approver_who_has_not_verified_the_second_factor_in_this_session_is_asked_to() {
    for stale in [
        // No row: the session ended, belongs to someone else, or is still
        // waiting for its sign-in second factor.
        none::<sessions::Model>(),
        // Never stepped up.
        vec![session(None)],
        // Stepped up, but the elevation has lapsed.
        vec![session(Some(Utc::now() - Duration::seconds(1)))],
    ] {
        let recorder = Recorder::default();
        let db = mock()
            .append_query_results([vec![pending(41)]])
            .append_query_results([vec![user(REQUESTER, false)]])
            .append_query_results([none::<approval_requests::Model>()])
            .append_query_results([count_row(1)])
            .append_query_results([vec![user(APPROVER, true)]])
            .append_query_results([vec![enrollment(APPROVER, 48)]])
            .append_query_results([vec![settings_row(true, 24, 24)]])
            .append_query_results([stale]);
        let (service, db) =
            service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

        let error = service.approve(41, &approver()).await.expect_err("refused");

        assert!(
            matches!(
                error,
                ApprovalError::StepUpRequired {
                    request_id: 41,
                    user_id: APPROVER
                }
            ),
            "{error:?}"
        );
        assert_nothing_ran(&recorder, service, db);
    }
}

#[tokio::test]
async fn a_request_whose_requester_is_gone_cannot_be_approved() {
    let mut deleted = user(REQUESTER, false);
    deleted.deleted_at = Some(Utc::now());
    for requester in [vec![deleted], none::<users::Model>()] {
        let recorder = Recorder::default();
        let db = mock()
            .append_query_results([vec![pending(41)]])
            .append_query_results([requester]);
        let (service, db) =
            service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

        let error = service.approve(41, &approver()).await.expect_err("refused");

        assert!(matches!(
            error,
            ApprovalError::RequesterGone { request_id: 41 }
        ));
        assert_nothing_ran(&recorder, service, db);
    }
}

#[tokio::test]
async fn an_unattended_request_without_an_account_can_be_approved() {
    // A plugin's call has no account behind it and no credential a person
    // made; a second person decides it like any other.
    let recorder = Recorder::default();
    let mut unattended = request_row(41, None, ApprovalStatus::Pending);
    unattended.requester_kind = ChangeRequesterKind::Unattended.as_str().to_string();
    let db = mock()
        .append_query_results([vec![unattended.clone()]])
        // No requester or credential lookup: there is none to look up.
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([vec![verified_session()]])
        .append_query_results([vec![administrator(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_exec_results([updated(1), updated(1)])
        .append_query_results([vec![unattended]]);
    let (service, _db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    service.approve(41, &approver()).await.expect("approved");

    assert_eq!(recorder.seen().len(), 1);
}

#[tokio::test]
async fn a_request_from_a_token_a_person_created_cannot_be_approved_either() {
    // The deploy path reuses a person's non-expiring token for a running
    // deployment when one fits, so its creator does not prove who used it.
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::DeploymentToken,
            None,
            9,
        )]])
        .append_query_results([vec![deployment_token(9, Some(REQUESTER), true)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::UnattributedCredential {
                request_id: 41,
                token_id: 9
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_user_request_that_lost_its_account_cannot_be_approved() {
    // `requested_by` is cleared when the account's row goes; a request a
    // person made then has nobody standing behind it.
    let recorder = Recorder::default();
    let db = mock().append_query_results([vec![request_row(41, None, ApprovalStatus::Pending)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(matches!(
        error,
        ApprovalError::RequesterGone { request_id: 41 }
    ));
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn whoever_created_the_token_that_asked_cannot_approve_or_reject() {
    // A token acts for the person who created it: letting them approve what
    // it asked for would let one person do both halves.
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::DeploymentToken,
            None,
            9,
        )]])
        .append_query_results([vec![deployment_token(9, Some(APPROVER), true)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::ApproverCreatedCredential {
                request_id: 41,
                user_id: APPROVER
            }
        ),
        "{error:?}"
    );
    let log = statements(service, db);
    assert!(log.contains(r#"FROM "deployment_tokens""#), "{log}");
    assert!(!log.contains("UPDATE"), "{log}");
    assert!(recorder.seen().is_empty());

    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::DeploymentToken,
            None,
            9,
        )]])
        .append_query_results([vec![deployment_token(9, Some(APPROVER), true)]]);
    let (service, db) = service_with(db, None);

    let error = service
        .reject(41, &approver(), None)
        .await
        .expect_err("refused");

    assert!(matches!(
        error,
        ApprovalError::ApproverCreatedCredential {
            request_id: 41,
            user_id: APPROVER
        }
    ));
    assert!(!statements(service, db).contains("UPDATE"));
}

#[tokio::test]
async fn a_request_from_a_token_temps_minted_for_a_workload_cannot_be_approved() {
    // Deployments receive a token nobody created. Anyone who can read a
    // workload's environment holds it, so it binds no person: approving what
    // it asked would let that person act alone.
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::DeploymentToken,
            None,
            9,
        )]])
        .append_query_results([vec![deployment_token(9, None, true)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::UnattributedCredential {
                request_id: 41,
                token_id: 9
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_request_from_a_workspace_token_cannot_be_approved_even_by_another_member() {
    // A workspace's TEMPS_API_TOKEN names the workspace's creator, but every
    // member who can open a shell in the workspace can read it. Binding the
    // creator would let such a member ask with it and approve alone.
    let recorder = Recorder::default();
    let mut workspace_token = deployment_token(9, Some(REQUESTER), true);
    workspace_token.sandbox_id = Some(12);
    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::DeploymentToken,
            None,
            9,
        )]])
        .append_query_results([vec![workspace_token]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::UnattributedCredential {
                request_id: 41,
                token_id: 9
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_request_from_a_workload_token_can_still_be_rejected() {
    let mut rejected = asked_with(ChangeRequesterKind::DeploymentToken, None, 9);
    rejected.status = ApprovalStatus::Rejected.as_str().to_string();
    rejected.decided_by = Some(APPROVER);
    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::DeploymentToken,
            None,
            9,
        )]])
        .append_query_results([vec![deployment_token(9, None, true)]])
        .append_exec_results([updated(1)])
        .append_query_results([vec![rejected]])
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![deployment_token(9, None, true)]]);
    let (service, _db) = service_with(db, None);

    let view = service
        .reject(41, &approver(), None)
        .await
        .expect("rejected");

    assert_eq!(view.request.status, "rejected");
    assert!(view.credential.unattributed);
}

#[tokio::test]
async fn whoever_issued_the_api_key_that_asked_cannot_approve() {
    // The key belongs to the requester, but the approver issued it for them.
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::ApiKey,
            Some(REQUESTER),
            5,
        )]])
        .append_query_results([vec![api_key(5, REQUESTER, Some(APPROVER))]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::ApproverCreatedCredential {
                request_id: 41,
                user_id: APPROVER
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_request_from_a_revoked_expired_or_deleted_credential_cannot_be_approved() {
    // Revoking the credential withdraws what it asked for.
    fn deactivated_token(db: MockDatabase) -> MockDatabase {
        db.append_query_results([vec![deployment_token(9, Some(REQUESTER), false)]])
    }
    fn expired_token(db: MockDatabase) -> MockDatabase {
        let mut expired = deployment_token(9, Some(REQUESTER), true);
        expired.expires_at = Some(Utc::now() - Duration::minutes(1));
        db.append_query_results([vec![expired]])
    }
    fn deleted_token(db: MockDatabase) -> MockDatabase {
        db.append_query_results([none::<temps_entities::deployment_tokens::Model>()])
    }
    fn deactivated_key(db: MockDatabase) -> MockDatabase {
        let mut key = api_key(5, REQUESTER, None);
        key.is_active = false;
        db.append_query_results([vec![key]])
    }
    // Signing out, or ending a session, deletes its row.
    fn ended_session(db: MockDatabase) -> MockDatabase {
        db.append_query_results([none::<sessions::Model>()])
    }
    fn expired_session(db: MockDatabase) -> MockDatabase {
        let mut expired = requester_session();
        expired.expires_at = Utc::now() - Duration::minutes(1);
        db.append_query_results([vec![expired]])
    }
    let token_request = || asked_with(ChangeRequesterKind::DeploymentToken, None, 9);
    let key_request = || asked_with(ChangeRequesterKind::ApiKey, Some(REQUESTER), 5);
    let session_request = || asked_in_session(REQUESTER_SESSION);
    type WithCredential = fn(MockDatabase) -> MockDatabase;
    let cases: [(&str, approval_requests::Model, WithCredential); 6] = [
        ("a deactivated token", token_request(), deactivated_token),
        ("an expired token", token_request(), expired_token),
        ("a deleted token", token_request(), deleted_token),
        ("a deactivated API key", key_request(), deactivated_key),
        ("an ended browser session", session_request(), ended_session),
        (
            "an expired browser session",
            session_request(),
            expired_session,
        ),
    ];
    for (what, row, credential) in cases {
        let recorder = Recorder::default();
        let db = credential(mock().append_query_results([vec![row]]));
        let (service, db) =
            service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

        let error = service.approve(41, &approver()).await.expect_err(what);

        assert!(
            matches!(error, ApprovalError::RequesterGone { request_id: 41 }),
            "{what}: {error:?}"
        );
        assert_nothing_ran(&recorder, service, db);
    }
}

#[tokio::test]
async fn a_key_revoked_after_the_checks_but_before_the_claim_stops_the_approval() {
    // Every rule passes while the key is active; it is revoked before the
    // claim. The claim checks the key itself, so nothing runs.
    let recorder = Recorder::default();
    let key_request = asked_with(ChangeRequesterKind::ApiKey, Some(REQUESTER), 5);
    let mut revoked = api_key(5, REQUESTER, None);
    revoked.is_active = false;
    let db = mock()
        .append_query_results([vec![key_request.clone()]])
        .append_query_results([vec![api_key(5, REQUESTER, None)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([vec![api_key(5, REQUESTER, None)]])
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([vec![verified_session()]])
        .append_query_results([vec![administrator(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        // Asked again right before the claim, and still fine.
        .append_query_results([count_row(1)])
        .append_query_results([vec![api_key(5, REQUESTER, None)]])
        // The claim finds nothing to move: the key is no longer active.
        .append_exec_results([updated(0)])
        .append_query_results([vec![key_request]])
        .append_query_results([vec![revoked]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service
        .approve(41, &approver())
        .await
        .expect_err("the revoked key stops it");

    assert!(
        matches!(error, ApprovalError::RequesterGone { request_id: 41 }),
        "{error:?}"
    );
    assert!(recorder.seen().is_empty(), "the stored request ran");
    let log = statements(service, db);
    assert!(
        log.contains(r#"AND EXISTS(SELECT $7 FROM "api_keys" WHERE "api_keys"."id" = $8"#),
        "{log}"
    );
    assert!(log.contains(r#""api_keys"."is_active" = $"#), "{log}");
}

#[tokio::test]
async fn a_session_ended_after_the_checks_but_before_the_claim_stops_the_approval() {
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![asked_in_session(REQUESTER_SESSION)]])
        .append_query_results([vec![requester_session()]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([vec![verified_session()]])
        .append_query_results([vec![administrator(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([count_row(1)])
        // The claim finds nothing to move: the session is gone.
        .append_exec_results([updated(0)])
        .append_query_results([vec![asked_in_session(REQUESTER_SESSION)]])
        .append_query_results([none::<sessions::Model>()]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service
        .approve(41, &approver())
        .await
        .expect_err("the ended session stops it");

    assert!(
        matches!(error, ApprovalError::RequesterGone { request_id: 41 }),
        "{error:?}"
    );
    assert!(recorder.seen().is_empty(), "the stored request ran");
    let log = statements(service, db);
    assert!(
        log.contains(r#"FROM "sessions" WHERE "sessions"."id" = $"#),
        "{log}"
    );
    assert!(log.contains(r#""sessions"."expires_at" > $"#), "{log}");
    // The account is checked in the same statement.
    assert!(
        log.contains(r#"FROM "users" WHERE "users"."id" = $"#),
        "{log}"
    );
}

#[test]
fn a_request_asked_in_a_browser_session_records_that_session() {
    // Recorded without it, ending the session could not withdraw the request.
    let requester = ChangeRequester::from(&temps_core::SensitiveActionPrincipal::UserSession {
        user_id: REQUESTER,
        session_id: REQUESTER_SESSION,
        mfa_enabled: true,
    });
    assert_eq!(requester.credential_id, Some(REQUESTER_SESSION));
}

#[test]
fn whoever_stands_behind_a_request_is_not_offered_to_decide_it() {
    let viewer = ApprovalViewer {
        user_id: Some(APPROVER),
        can_decide: true,
        confined: None,
    };
    let view = |requested_by: Option<i32>, credential: RequestCredential| ApprovalRequestView {
        request: request_row(41, requested_by, ApprovalStatus::Pending),
        requester: None,
        decided_by: None,
        credential,
        request_fields: None,
        issued_credential: None,
    };
    // (may decide, i.e. reject; may also approve)
    let offered = |view: ApprovalRequestView| {
        let response = crate::approvals::types::ApprovalRequestResponse::new(view, viewer);
        (response.can_decide, response.can_approve)
    };

    assert_eq!(
        offered(view(Some(REQUESTER), RequestCredential::default())),
        (true, true)
    );
    // Asking, or creating the credential that asked, rules out both.
    assert_eq!(
        offered(view(Some(APPROVER), RequestCredential::default())),
        (false, false)
    );
    assert_eq!(
        offered(view(
            None,
            RequestCredential {
                created_by: Some(APPROVER),
                ..RequestCredential::default()
            }
        )),
        (false, false)
    );
    // A revoked credential, or a token Temps minted for a workload, cannot
    // have its request approved; anyone else may still reject it, so it does
    // not wait out its expiry.
    assert_eq!(
        offered(view(
            None,
            RequestCredential {
                created_by: Some(REQUESTER),
                revoked: true,
                ..RequestCredential::default()
            }
        )),
        (true, false)
    );
    assert_eq!(
        offered(view(
            None,
            RequestCredential {
                unattributed: true,
                ..RequestCredential::default()
            }
        )),
        (true, false)
    );
}

// -- one person must not be both people ----------------------------------------

#[tokio::test]
async fn the_account_a_change_is_about_cannot_approve_it() {
    // Someone asks to reset the approver's own password: approving it, the
    // approver would decide who controls their account.
    let recorder = Recorder::default();
    let mut about_the_approver = pending(41);
    about_the_approver.target_user_id = Some(APPROVER);
    let db = mock()
        .append_query_results([vec![about_the_approver]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::ApproverIsTarget {
                request_id: 41,
                user_id: APPROVER
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn whoever_was_shown_the_requesters_password_cannot_approve_for_them() {
    // Approving a password reset shows the new password. With it, that
    // person signs in as the requester, asks, and would approve as themselves.
    let recorder = Recorder::default();
    let reset = password_reset(30, REQUESTER, APPROVER);
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([vec![reset]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::ApproverHoldsRequesterPassword {
                request_id: 41,
                user_id: APPROVER,
                requester_id: REQUESTER,
                reset_request_id: 30,
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

/// `approver` was shown the password of `target` by approving request `id`.
fn password_reset(id: i32, target: i32, approver: i32) -> user_password_recipients::Model {
    user_password_recipients::Model {
        user_id: target,
        recipient_id: approver,
        approval_request_id: id,
        received_at: Utc::now(),
    }
}

#[tokio::test]
async fn whoever_was_shown_the_password_of_the_keys_issuer_cannot_approve() {
    // Signed in as the issuer, they would make a key for a third account,
    // ask with it, and approve as themselves.
    const ISSUER: i32 = 55;
    let recorder = Recorder::default();
    let mut asked_with_key = pending(41);
    asked_with_key.requester_kind = "api_key".to_string();
    asked_with_key.requester_credential_id = Some(12);
    let db = mock()
        .append_query_results([vec![asked_with_key]])
        .append_query_results([vec![api_key(12, REQUESTER, Some(ISSUER))]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([vec![password_reset(30, ISSUER, APPROVER)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::ApproverHoldsRequesterPassword {
                request_id: 41,
                user_id: APPROVER,
                requester_id: ISSUER,
                reset_request_id: 30,
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn an_account_whose_password_the_requester_was_shown_cannot_approve() {
    // The other way round: the requester could sign in as the approver.
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([vec![password_reset(30, APPROVER, REQUESTER)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterHoldsApproverPassword {
                request_id: 41,
                user_id: APPROVER,
                requester_id: REQUESTER,
                reset_request_id: 30,
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn an_administrator_promoted_too_recently_cannot_approve() {
    // The second factor is old enough; the role is two hours old. Counting
    // only the factor, an account promoted for the purpose approves at once.
    let recorder = Recorder::default();
    let recent = administrator(APPROVER, 2);
    let eligible = recent.created_at + Duration::hours(24);
    let db = permitted_requester(mock().append_query_results([vec![pending(41)]]))
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([vec![verified_session()]])
        .append_query_results([vec![recent]])
        .append_query_results([vec![settings_row(true, 24, 24)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    match error {
        ApprovalError::ApproverRoleTooRecent {
            request_id: 41,
            user_id: APPROVER,
            eligible_at,
        } => assert_eq!(eligible_at, eligible),
        other => panic!("expected ApproverRoleTooRecent, got {other:?}"),
    }
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_requester_who_lost_the_permission_cannot_have_the_change_approved() {
    // Asked as an administrator, demoted since: they could not ask today.
    let recorder = Recorder::default();
    let mut needs_admin = pending(41);
    needs_admin.required_permission = "users:manage".to_string();
    let db = mock()
        .append_query_results([vec![needs_admin]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(0)]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            &error,
            ApprovalError::RequesterLostPermission {
                request_id: 41,
                user_id: REQUESTER,
                permission,
            } if permission == "users:manage"
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_demoted_requester_is_refused_even_with_the_permission_the_request_names() {
    // The Compose security policy: its handler asks for an administrator, and
    // the request names only `projects:write`, which every user holds.
    let recorder = Recorder::default();
    let mut asked_as_admin = pending(41);
    asked_as_admin.required_permission = "projects:write".to_string();
    asked_as_admin.requester_grant = "admin".to_string();
    let db = mock()
        .append_query_results([vec![asked_as_admin]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<user_password_recipients::Model>()])
        .append_query_results([count_row(0)]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterAllowedLess {
                request_id: 41,
                user_id: REQUESTER,
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_demotion_between_the_check_and_the_run_stops_what_only_the_role_allowed() {
    let recorder = Recorder::default();
    let mut asked_as_admin = pending(41);
    asked_as_admin.required_permission = "projects:write".to_string();
    asked_as_admin.requester_grant = "admin".to_string();
    let db = eligible_approver(mock(), asked_as_admin).append_query_results([count_row(0)]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service
        .approve(41, &approver())
        .await
        .expect_err("the demotion stops it");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterAllowedLess { request_id: 41, .. }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_key_narrowed_since_it_asked_is_refused() {
    let recorder = Recorder::default();
    let mut narrowed = api_key(5, REQUESTER, None);
    narrowed.role_type = "custom".to_string();
    narrowed.permissions = Some(r#"["projects:create"]"#.to_string());
    let mut asked = asked_with(ChangeRequesterKind::ApiKey, Some(REQUESTER), 5);
    asked.requester_grant = "custom:external_services:write,projects:create".to_string();
    let db = mock()
        .append_query_results([vec![asked]])
        .append_query_results([vec![narrowed.clone()]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<user_password_recipients::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([vec![narrowed]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterAllowedLess { request_id: 41, .. }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_requester_demoted_between_the_check_and_the_run_stops_the_change() {
    // The role is there when the rules are checked and gone once the request
    // is claimed: the demotion landed in between.
    let recorder = Recorder::default();
    let mut needs_admin = pending(41);
    needs_admin.required_permission = "users:manage".to_string();
    let db = eligible_approver(mock(), needs_admin).append_query_results([count_row(0)]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service
        .approve(41, &approver())
        .await
        .expect_err("the demotion stops it");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterLostPermission { request_id: 41, .. }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

/// The statement that claims the request.
fn claim_statement(log: &str) -> &str {
    log.lines()
        .find(|line| {
            line.starts_with(r#"UPDATE "approval_requests""#) && line.contains("executing")
        })
        .expect("the request was claimed")
}

#[tokio::test]
async fn a_requester_demoted_after_the_last_check_is_stopped_by_the_claim() {
    // Every check passes; the role goes before the claim, which asks for it
    // itself and finds nothing to move.
    let recorder = Recorder::default();
    let mut needs_admin = pending(41);
    needs_admin.required_permission = "users:manage".to_string();
    let db = eligible_approver(mock(), needs_admin.clone())
        .append_query_results([count_row(1)])
        .append_exec_results([updated(0)])
        .append_query_results([vec![needs_admin]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([count_row(0)]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service
        .approve(41, &approver())
        .await
        .expect_err("the demotion stops it");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterLostPermission { request_id: 41, .. }
        ),
        "{error:?}"
    );
    assert!(recorder.seen().is_empty(), "the stored request ran");
    let log = statements(service, db);
    let claim = claim_statement(&log);
    // The requester's administrator role and the approver's.
    assert_eq!(claim.matches(r#"FROM "user_roles""#).count(), 2, "{claim}");
}

#[tokio::test]
async fn a_requester_who_is_a_user_is_not_asked_for_a_role_they_never_had() {
    let mut executed = pending(41);
    executed.status = ApprovalStatus::Executed.as_str().to_string();
    let recorder = Recorder::default();
    let db = qualified_approver(
        mock()
            .append_query_results([vec![pending(41)]])
            .append_query_results([vec![user(REQUESTER, false)]])
            .append_query_results([none::<user_password_recipients::Model>()])
            .append_query_results([count_row(0)]),
        48,
        settings_row(true, 24, 24),
    )
    .append_query_results([count_row(0)])
    .append_exec_results([updated(1), updated(1)])
    .append_query_results([vec![executed]])
    .append_query_results([vec![user(REQUESTER, false)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    service.approve(41, &approver()).await.expect("approved");

    assert_eq!(recorder.seen().len(), 1);
    let log = statements(service, db);
    let claim = claim_statement(&log);
    assert_eq!(claim.matches(r#"FROM "user_roles""#).count(), 1, "{claim}");
}

#[tokio::test]
async fn an_approver_who_signed_out_after_the_checks_does_not_run_the_request() {
    let recorder = Recorder::default();
    let db = eligible_approver(mock(), pending(41))
        .append_query_results([count_row(1)])
        // The claim finds nothing to move: the approver's session is gone.
        .append_exec_results([updated(0)])
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([count_row(1)])
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([none::<sessions::Model>()]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service
        .approve(41, &approver())
        .await
        .expect_err("the ended session stops it");

    assert!(
        matches!(
            error,
            ApprovalError::StepUpRequired {
                request_id: 41,
                user_id: APPROVER
            }
        ),
        "{error:?}"
    );
    assert!(recorder.seen().is_empty(), "the stored request ran");
    let log = statements(service, db);
    let claim = claim_statement(&log);
    assert!(
        claim.contains(r#""sessions"."step_up_expires_at" > $"#),
        "{claim}"
    );
    assert!(claim.contains(r#""users"."mfa_enabled" = $"#), "{claim}");
}

#[tokio::test]
async fn a_key_that_does_not_grant_the_permission_does_not_count_as_holding_it() {
    // The account is an administrator, but the key that asked is limited to
    // reading, so the key could not ask for this.
    let recorder = Recorder::default();
    let mut limited = api_key(5, REQUESTER, None);
    limited.role_type = "custom".to_string();
    limited.permissions = Some(r#"["projects:read"]"#.to_string());
    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::ApiKey,
            Some(REQUESTER),
            5,
        )]])
        .append_query_results([vec![limited.clone()]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([vec![limited]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterLostPermission { request_id: 41, .. }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn whoever_issued_the_key_a_plugin_was_called_with_cannot_approve() {
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![asked_with(
            ChangeRequesterKind::Unattended,
            Some(REQUESTER),
            5,
        )]])
        .append_query_results([vec![api_key(5, REQUESTER, Some(APPROVER))]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::ApproverCreatedCredential {
                request_id: 41,
                user_id: APPROVER
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

/// Team access that lets nobody in.
struct NoProjectAccess;

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for NoProjectAccess {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(false)
    }
}

#[tokio::test]
async fn a_requester_removed_from_the_project_cannot_have_its_change_approved() {
    let recorder = Recorder::default();
    let mut about_project = pending(41);
    about_project.project_id = Some(5);
    let db = mock()
        .append_query_results([vec![about_project]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        // A user, not an administrator: team access applies to them.
        .append_query_results([count_row(0)]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));
    service.set_project_access(Arc::new(NoProjectAccess));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterLostPermission { request_id: 41, .. }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

/// A server that still remembers the role a requester had before another server
/// lowered it.
struct RemembersTheOldRole;

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for RemembersTheOldRole {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(true)
    }

    async fn effective_project_permissions(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Some(vec!["projects:create".to_string()]))
    }

    async fn current_project_permissions(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Some(vec!["projects:read".to_string()]))
    }
}

#[tokio::test]
async fn a_requester_demoted_on_another_server_cannot_have_its_change_approved() {
    let recorder = Recorder::default();
    let mut about_project = pending(41);
    about_project.project_id = Some(5);
    let db = mock()
        .append_query_results([vec![about_project]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(0)]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));
    service.set_project_access(Arc::new(RemembersTheOldRole));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::RequesterLostPermission { request_id: 41, .. }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

/// What `approve` answers about project 5, which nobody may enter, when an
/// administrator asked with a key of this role.
async fn approving_for_an_administrators_key(
    role_type: &str,
    permissions: Option<&str>,
    requester_grant: &str,
) -> ApprovalError {
    let recorder = Recorder::default();
    let mut key = api_key(5, REQUESTER, None);
    key.role_type = role_type.to_string();
    key.permissions = permissions.map(str::to_string);
    let mut asked = asked_with(ChangeRequesterKind::ApiKey, Some(REQUESTER), 5);
    asked.project_id = Some(5);
    asked.requester_grant = requester_grant.to_string();
    let db = mock()
        .append_query_results([vec![asked]])
        .append_query_results([vec![key.clone()]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([none::<user_password_recipients::Model>()])
        .append_query_results([count_row(1)])
        .append_query_results([vec![key]])
        // The next thing looked at is the approver, who does not qualify.
        .append_query_results([vec![user(APPROVER, false)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));
    service.set_project_access(Arc::new(NoProjectAccess));

    let error = service.approve(41, &approver()).await.expect_err("refused");
    assert_nothing_ran(&recorder, service, db);
    error
}

/// A direct request with a restricted key needs its owner to be in the project,
/// whatever the owner's own role. Only a key that administers the instance, as
/// its owner does, needs no project.
#[tokio::test]
async fn an_administrators_restricted_key_is_held_to_their_project_access() {
    let error = approving_for_an_administrators_key(
        "custom",
        Some(r#"["projects:create"]"#),
        "custom:projects:create",
    )
    .await;
    assert!(
        matches!(
            error,
            ApprovalError::RequesterLostPermission { request_id: 41, .. }
        ),
        "{error:?}"
    );

    let error = approving_for_an_administrators_key("admin", None, "admin").await;
    assert!(
        matches!(error, ApprovalError::ApproverMfaNotEnrolled { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_credential_the_change_made_is_handed_back_once_and_stored_nowhere() {
    let mut executed = pending(41);
    executed.status = ApprovalStatus::Executed.as_str().to_string();
    let db = eligible_approver(mock(), pending(41))
        .append_exec_results([updated(1), updated(1)])
        .append_query_results([count_row(1)])
        .append_query_results([vec![executed]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let router = Router::new().fallback(|| async {
        let mut response = axum::response::IntoResponse::into_response(StatusCode::OK);
        response.extensions_mut().insert(IssuedCredential {
            label: "Temporary password",
            secret: temps_core::secret_string::SecretString::new("one-time-value"),
        });
        response
    });
    let (service, db) = service_with(db, Some(router));

    let view = service.approve(41, &approver()).await.expect("approved");

    let issued = view.issued_credential.clone().expect("handed back");
    assert!(!format!("{view:?}").contains("one-time-value"));
    assert_eq!(issued.secret.into_exposed(), "one-time-value");
    assert!(!statements(service, db).contains("one-time-value"));
}

#[test]
fn someone_a_change_is_about_may_reject_it_but_not_approve_it() {
    let mut request = pending(41);
    request.target_user_id = Some(APPROVER);
    let view = ApprovalRequestView {
        request,
        requester: None,
        decided_by: None,
        credential: RequestCredential::default(),
        request_fields: None,
        issued_credential: None,
    };
    let response = crate::approvals::types::ApprovalRequestResponse::new(
        view,
        ApprovalViewer {
            user_id: Some(APPROVER),
            can_decide: true,
            confined: None,
        },
    );
    assert_eq!((response.can_decide, response.can_approve), (true, false));
}

// -- what the approver is shown --------------------------------------------------

const DECIDER: ApprovalViewer = ApprovalViewer {
    user_id: Some(APPROVER),
    can_decide: true,
    confined: None,
};

/// A held deployment whose command was sealed and whose body has a secret.
fn sealed_request() -> approval_requests::Model {
    let command = format!("[\"sh\",\"-c\",\"{}last-step\"]", "step && ".repeat(100));
    let (plain, sealed) = stored_details(&[
        ApprovalDetail::new("Image", "registry.example/app:1"),
        ApprovalDetail::sealed("Command", command),
    ]);
    let mut row = pending(41);
    row.details = serde_json::Value::Array(plain);
    row.sealed_details_encrypted = Some(
        encryption()
            .encrypt(&serde_json::to_vec(&sealed).expect("sealed details serialize"))
            .expect("test details encrypt"),
    );
    row.request_body_encrypted = encryption()
        .encrypt(
            br#"{"image_ref":"registry.example/app:1","environment_variables":{"API_TOKEN":"s3cret"}}"#,
        )
        .expect("test body encrypts");
    row
}

async fn opened_by(viewer: ApprovalViewer, row: approval_requests::Model) -> ApprovalRequestView {
    let db = mock()
        .append_exec_results([updated(0), updated(0)])
        .append_query_results([vec![row]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let (service, _db) = service_with(db, None);
    service.get(41, viewer).await.expect("read")
}

#[tokio::test]
async fn opening_a_request_shows_its_decider_the_whole_command_and_every_field() {
    let view = opened_by(DECIDER, sealed_request()).await;

    // Far longer than a plain detail may be, and whole to its last word.
    let shown = view.request.details[1]["value"]
        .as_str()
        .expect("a value")
        .to_string();
    assert!(
        shown.chars().count() > MAX_DETAIL_VALUE_CHARS,
        "cut: {shown}"
    );
    assert!(shown.ends_with("last-step\"]"), "{shown}");
    let fields = view.request_fields.expect("the fields are listed");
    assert!(fields
        .iter()
        .any(|field| field.name == "image_ref" && field.value == "registry.example/app:1"));
    let secret = fields
        .iter()
        .find(|field| field.name.contains("API_TOKEN"))
        .expect("the variable's name shows");
    assert!(secret.masked);
    assert!(!format!("{fields:?}").contains("s3cret"));
}

#[tokio::test]
async fn nobody_else_is_shown_what_a_request_sets() {
    let requester = ApprovalViewer {
        user_id: Some(REQUESTER),
        // Even an administrator: it is their own request.
        can_decide: true,
        confined: None,
    };
    let mut decided = sealed_request();
    decided.status = ApprovalStatus::Rejected.as_str().to_string();
    for (what, view) in [
        (
            "its requester",
            opened_by(requester, sealed_request()).await,
        ),
        ("anyone, once decided", opened_by(DECIDER, decided).await),
    ] {
        assert_eq!(view.request_fields, None, "{what}");
        assert_eq!(view.request.details[1]["value"], SEALED_VALUE, "{what}");
        assert!(
            !view.request.details.to_string().contains("last-step"),
            "{what}"
        );
    }
}

#[tokio::test]
async fn a_list_never_opens_a_request() {
    let db = mock()
        .append_exec_results([updated(0), updated(0)])
        .append_query_results([count_row(1)])
        .append_query_results([vec![sealed_request()]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let (service, _db) = service_with(db, None);

    let page = service
        .list(DECIDER, ApprovalListFilter::Pending, None, None, None)
        .await
        .expect("listed");

    assert_eq!(page.items[0].request_fields, None);
    assert_eq!(page.items[0].request.details[1]["value"], SEALED_VALUE);
}

#[tokio::test]
async fn a_sealed_detail_is_recorded_encrypted_only() {
    let mut request = new_request(STORED_BODY);
    request.details = vec![
        ApprovalDetail::new("Image", "registry.example/app:1"),
        ApprovalDetail::sealed("Command", "deploy --with sealed-argument"),
    ];
    let db = locked(mock())
        .append_query_results([none::<approval_requests::Model>()])
        .append_query_results([count_row(0)])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([vec![pending(41)]]);
    let (service, db) = service_with(db, None);

    service
        .request_approval(request.clone())
        .await
        .expect("recorded");

    let log = statements(service, db);
    assert!(log.contains("registry.example/app:1"), "{log}");
    assert!(log.contains(SEALED_VALUE), "{log}");
    assert!(!log.contains("sealed-argument"), "{log}");
    assert!(!format!("{request:?}").contains("sealed-argument"));
}

#[test]
fn a_detail_that_was_cut_says_so() {
    let (plain, sealed) = stored_details(&[ApprovalDetail::new(
        "Note",
        "n".repeat(MAX_DETAIL_VALUE_CHARS + 25),
    )]);
    assert!(sealed.is_empty());
    let shown = plain[0]["value"].as_str().expect("a value");
    assert!(shown.ends_with("… (cut, 25 more characters)"), "{shown}");

    let many: Vec<_> = (0..MAX_DETAILS + 3)
        .map(|n| ApprovalDetail::new(format!("Field {n}"), "x"))
        .collect();
    let (plain, _) = stored_details(&many);
    assert_eq!(plain.len(), MAX_DETAILS + 1);
    assert_eq!(
        plain[MAX_DETAILS]["value"],
        "3 further details are not listed here"
    );
}

#[tokio::test]
async fn an_expired_request_cannot_be_approved() {
    let recorder = Recorder::default();
    let mut overdue = pending(41);
    overdue.expires_at = Utc::now() - Duration::minutes(1);
    let db = mock().append_query_results([vec![overdue.clone()]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(matches!(
        error,
        ApprovalError::Expired { request_id: 41, expired_at } if expired_at == overdue.expires_at
    ));
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_request_that_was_already_decided_cannot_be_approved_again() {
    for status in [
        ApprovalStatus::Executing,
        ApprovalStatus::Executed,
        ApprovalStatus::Failed,
        ApprovalStatus::Rejected,
        ApprovalStatus::Cancelled,
        ApprovalStatus::Expired,
    ] {
        let recorder = Recorder::default();
        let db = mock().append_query_results([vec![request_row(41, Some(REQUESTER), status)]]);
        let (service, db) =
            service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

        let error = service.approve(41, &approver()).await.expect_err("refused");

        assert!(
            matches!(
                &error,
                ApprovalError::NotPending { request_id: 41, status: found } if found == status.as_str()
            ),
            "{error:?}"
        );
        assert_nothing_ran(&recorder, service, db);
    }
}

#[tokio::test]
async fn approving_a_request_that_does_not_exist_names_it() {
    let db = mock().append_query_results([none::<approval_requests::Model>()]);
    let (service, _db) = service_with(db, None);

    let error = service
        .approve(404, &approver())
        .await
        .expect_err("missing");

    assert!(matches!(error, ApprovalError::NotFound { request_id: 404 }));
    assert!(error.to_string().contains("404"));
}

#[tokio::test]
async fn the_approver_who_loses_the_race_does_not_run_the_request() {
    let recorder = Recorder::default();
    let mut taken = pending(41);
    taken.status = ApprovalStatus::Executing.as_str().to_string();
    let db = eligible_approver(mock(), pending(41))
        .append_query_results([count_row(1)])
        // The compare-and-set matched nothing: someone else got there first.
        .append_exec_results([updated(0)])
        .append_query_results([vec![taken]]);
    let (service, _db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("lost");

    assert!(matches!(
        &error,
        ApprovalError::NotPending { request_id: 41, status } if status == "executing"
    ));
    assert!(recorder.seen().is_empty(), "the stored request ran twice");
}

#[tokio::test]
async fn an_approval_before_the_router_is_connected_changes_nothing() {
    let db = eligible_approver(mock(), pending(41));
    let (service, db) = service_with(db, None);

    let error = service.approve(41, &approver()).await.expect_err("not yet");

    assert!(matches!(
        error,
        ApprovalError::ReplayUnavailable { request_id: 41 }
    ));
    assert!(!statements(service, db).contains("UPDATE"));
}

#[tokio::test]
async fn a_stored_body_that_cannot_be_decrypted_is_not_run() {
    let recorder = Recorder::default();
    let mut unreadable = pending(41);
    unreadable.request_body_encrypted = "not-a-ciphertext".to_string();
    let db = eligible_approver(mock(), unreadable);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service
        .approve(41, &approver())
        .await
        .expect_err("unreadable");

    assert!(matches!(
        error,
        ApprovalError::Encryption {
            operation: "decrypt",
            request_id: 41,
            ..
        }
    ));
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn a_database_error_while_approving_is_reported_as_one() {
    let db = mock().append_query_errors([DbErr::Custom("connection lost".to_string())]);
    let (service, _db) = service_with(db, None);

    let error = service.approve(41, &approver()).await.expect_err("fails");

    assert!(matches!(error, ApprovalError::Database(_)));
}

// -- rejecting ---------------------------------------------------------------

#[tokio::test]
async fn a_second_person_can_reject_with_a_note_and_nothing_runs() {
    let recorder = Recorder::default();
    let mut rejected = pending(41);
    rejected.status = ApprovalStatus::Rejected.as_str().to_string();
    rejected.decided_by = Some(APPROVER);
    rejected.decision_note = Some("Wrong repository".to_string());
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_exec_results([updated(1)])
        .append_query_results([vec![rejected]])
        .append_query_results([vec![user(REQUESTER, false), user(APPROVER, true)]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let view = service
        .reject(41, &approver(), Some("  Wrong repository  ".to_string()))
        .await
        .expect("rejected");

    assert_eq!(view.request.status, "rejected");
    assert_eq!(
        view.request.decision_note.as_deref(),
        Some("Wrong repository")
    );
    assert!(recorder.seen().is_empty());
    let log = statements(service, db);
    assert!(log.contains("rejected"), "{log}");
    assert!(log.contains("Wrong repository"), "{log}");
    assert!(!log.contains("  Wrong repository  "), "{log}");
}

#[tokio::test]
async fn the_requester_cannot_reject_their_own_request() {
    let db = mock().append_query_results([vec![request_row(
        41,
        Some(APPROVER),
        ApprovalStatus::Pending,
    )]]);
    let (service, db) = service_with(db, None);

    let error = service
        .reject(41, &approver(), None)
        .await
        .expect_err("refused");

    assert!(matches!(
        error,
        ApprovalError::ApproverIsRequester {
            request_id: 41,
            user_id: APPROVER
        }
    ));
    assert!(!statements(service, db).contains("UPDATE"));
}

#[tokio::test]
async fn machine_credentials_cannot_reject() {
    let api_key = AuthContext::new_api_key(
        user(APPROVER, true),
        Some(Role::Admin),
        None,
        "automation".to_string(),
        5,
    );
    let (service, db) = service_with(mock(), None);

    let error = service
        .reject(41, &api_key, None)
        .await
        .expect_err("refused");

    assert!(matches!(
        error,
        ApprovalError::SessionRequired { request_id: 41 }
    ));
    assert_eq!(statements(service, db), "");
}

#[tokio::test]
async fn a_rejection_note_over_the_limit_is_refused_with_its_length() {
    let (service, db) = service_with(mock(), None);

    let error = service
        .reject(
            41,
            &approver(),
            Some("n".repeat(MAX_DECISION_NOTE_CHARS + 1)),
        )
        .await
        .expect_err("too long");

    assert!(matches!(
        error,
        ApprovalError::NoteTooLong { request_id: 41, length, limit }
            if length == MAX_DECISION_NOTE_CHARS + 1 && limit == MAX_DECISION_NOTE_CHARS
    ));
    assert_eq!(statements(service, db), "");
}

#[tokio::test]
async fn rejecting_a_request_someone_else_just_decided_reports_its_status() {
    let mut executed = pending(41);
    executed.status = ApprovalStatus::Executed.as_str().to_string();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_exec_results([updated(0)])
        .append_query_results([vec![executed]]);
    let (service, _db) = service_with(db, None);

    let error = service
        .reject(41, &approver(), None)
        .await
        .expect_err("already decided");

    assert!(matches!(
        &error,
        ApprovalError::NotPending { request_id: 41, status } if status == "executed"
    ));
}

// -- cancelling --------------------------------------------------------------

#[tokio::test]
async fn the_requester_can_withdraw_a_request_with_any_of_their_credentials() {
    let mut cancelled = pending(41);
    cancelled.status = ApprovalStatus::Cancelled.as_str().to_string();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_exec_results([updated(1)])
        .append_query_results([vec![cancelled]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let (service, db) = service_with(db, None);
    let requester_key = AuthContext::new_api_key(
        user(REQUESTER, false),
        Some(Role::User),
        None,
        "automation".to_string(),
        5,
    );

    let view = service.cancel(41, &requester_key).await.expect("withdrawn");

    assert_eq!(view.request.status, "cancelled");
    assert!(statements(service, db).contains("cancelled"));
}

/// An API key bound to a project, or to one of its environments.
fn bound_key(user_id: i32, key_id: i32, environment_id: Option<i32>) -> AuthContext {
    AuthContext::new_api_key(
        user(user_id, false),
        // An administrator's: the binding narrows it all the same.
        Some(Role::Admin),
        None,
        "pipeline".to_string(),
        key_id,
    )
    .with_api_key_scope(ApiKeyScope::from_ids(Some(7001), environment_id).expect("a valid binding"))
}

#[tokio::test]
async fn a_key_bound_to_a_project_asks_only_for_the_requests_it_made() {
    for (environment_id, names_environment) in [(None, false), (Some(9001), true)] {
        let key = bound_key(REQUESTER, 5, environment_id);
        let viewer = ApprovalViewer::from_auth(&key);
        assert!(!viewer.can_decide);

        let db = mock()
            .append_exec_results([updated(0), updated(0)])
            .append_query_results([count_row(0)])
            .append_query_results([none::<approval_requests::Model>()])
            .append_exec_results([updated(0), updated(0)])
            .append_query_results([none::<approval_requests::Model>()])
            .append_query_results([none::<approval_requests::Model>()]);
        let (service, db) = service_with(db, None);
        service
            .list(viewer, ApprovalListFilter::All, None, None, None)
            .await
            .expect("listed");
        assert!(matches!(
            service.get_undisclosed(41, viewer).await,
            Err(ApprovalError::NotFound { request_id: 41 })
        ));
        assert!(matches!(
            service.cancel(41, &key).await,
            Err(ApprovalError::NotFound { request_id: 41 })
        ));

        // The count, the page, the one request and the one to withdraw.
        let log = statements(service, db);
        for column in ["requester_credential_id", "project_id"] {
            let condition = format!(r#""approval_requests"."{column}" ="#);
            assert_eq!(log.matches(&condition).count(), 4, "{column}: {log}");
        }
        assert_eq!(
            log.matches(r#""approval_requests"."environment_id" ="#)
                .count(),
            if names_environment { 4 } else { 0 },
            "{log}"
        );
    }
}

#[tokio::test]
async fn someone_else_cannot_withdraw_a_request() {
    // Someone who can decide requests is told it is not theirs to withdraw.
    let db = mock().append_query_results([vec![pending(41)]]);
    let (service, db) = service_with(db, None);
    let error = service.cancel(41, &approver()).await.expect_err("refused");
    assert!(matches!(
        error,
        ApprovalError::NotRequester { request_id: 41 }
    ));
    assert!(!statements(service, db).contains("UPDATE"));

    // Someone who could not see it at all learns nothing about it.
    let db = mock().append_query_results([vec![pending(41)]]);
    let (service, db) = service_with(db, None);
    let stranger = AuthContext::new_persisted_session(user(99, false), Role::User, 12);
    let error = service.cancel(41, &stranger).await.expect_err("refused");
    assert!(matches!(error, ApprovalError::NotFound { request_id: 41 }));
    assert!(!statements(service, db).contains("UPDATE"));
}

#[tokio::test]
async fn a_decided_request_cannot_be_withdrawn() {
    let db = mock().append_query_results([vec![request_row(
        41,
        Some(REQUESTER),
        ApprovalStatus::Executed,
    )]]);
    let (service, db) = service_with(db, None);
    let requester = AuthContext::new_persisted_session(user(REQUESTER, false), Role::User, 12);

    let error = service.cancel(41, &requester).await.expect_err("refused");

    assert!(matches!(
        &error,
        ApprovalError::NotPending { request_id: 41, status } if status == "executed"
    ));
    assert!(!statements(service, db).contains("UPDATE"));
}

// -- expiry and reading ------------------------------------------------------

#[tokio::test]
async fn settling_expires_overdue_requests_and_marks_interrupted_runs_as_unknown() {
    let db = mock().append_exec_results([updated(2), updated(1)]);
    let (service, db) = service_with(db, None);

    service.settle_overdue().await.expect("settled");

    let log = statements(service, db);
    assert!(log.contains("expired"), "{log}");
    assert!(log.contains(r#""expires_at" <="#), "{log}");
    assert!(log.contains("it may or may not have taken effect"), "{log}");
    // The run may have committed: never recorded as failed, and its audit
    // event, which nobody was left to write, is due.
    assert!(log.contains("interrupted"), "{log}");
    assert!(!log.contains("failed"), "{log}");
    assert!(log.contains(r#""audit_due_at" = $"#), "{log}");
    assert!(log.contains(r#""decided_at" <"#), "{log}");
}

#[tokio::test]
async fn someone_who_cannot_decide_sees_only_their_own_requests() {
    let db = mock()
        .append_exec_results([updated(0), updated(0)])
        .append_query_results([count_row(1)])
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]]);
    let (service, db) = service_with(db, None);

    let page = service
        .list(
            ApprovalViewer {
                user_id: Some(REQUESTER),
                can_decide: false,
                confined: None,
            },
            ApprovalListFilter::Pending,
            None,
            None,
            Some(500),
        )
        .await
        .expect("listed");

    assert_eq!(page.total, 1);
    assert_eq!(page.page, 1);
    assert_eq!(page.page_size, MAX_PAGE_SIZE);
    assert_eq!(page.items.len(), 1);
    let log = statements(service, db);
    assert!(
        log.contains(r#""approval_requests"."requested_by" ="#),
        "{log}"
    );
    assert!(
        log.contains(r#"ORDER BY "approval_requests"."created_at" DESC"#),
        "{log}"
    );
}

#[tokio::test]
async fn someone_who_can_decide_sees_every_request() {
    let db = mock()
        .append_exec_results([updated(0), updated(0)])
        .append_query_results([count_row(0)])
        .append_query_results([none::<approval_requests::Model>()]);
    let (service, db) = service_with(db, None);

    let page = service
        .list(
            ApprovalViewer {
                user_id: Some(APPROVER),
                can_decide: true,
                confined: None,
            },
            ApprovalListFilter::All,
            None,
            Some(0),
            None,
        )
        .await
        .expect("listed");

    assert_eq!(
        (page.total, page.page, page.page_size),
        (0, 1, DEFAULT_PAGE_SIZE)
    );
    let log = statements(service, db);
    assert!(
        !log.contains(r#""approval_requests"."requested_by" ="#),
        "{log}"
    );
}

#[tokio::test]
async fn a_project_filter_narrows_the_list_and_keeps_the_viewer_scope() {
    let db = mock()
        .append_exec_results([updated(0), updated(0)])
        .append_query_results([count_row(0)])
        .append_query_results([none::<approval_requests::Model>()])
        .append_exec_results([updated(0), updated(0)])
        .append_query_results([count_row(0)])
        .append_query_results([none::<approval_requests::Model>()]);
    let (service, db) = service_with(db, None);
    let own_only = ApprovalViewer {
        user_id: Some(REQUESTER),
        can_decide: false,
        confined: None,
    };

    service
        .list(own_only, ApprovalListFilter::Pending, Some(12), None, None)
        .await
        .expect("listed for the project");
    service
        .list(own_only, ApprovalListFilter::Pending, None, None, None)
        .await
        .expect("listed");

    let log = statements(service, db);
    // Each list is a count and a page. Both lists stay limited to the
    // viewer's own requests; only the first names the project.
    assert_eq!(
        log.matches(r#""approval_requests"."requested_by" ="#)
            .count(),
        4,
        "{log}"
    );
    assert_eq!(
        log.matches(r#""approval_requests"."project_id" ="#).count(),
        2,
        "{log}"
    );
}

#[tokio::test]
async fn a_viewer_with_no_account_and_no_decision_right_sees_nothing() {
    let (service, db) = service_with(mock(), None);
    let viewer = ApprovalViewer {
        user_id: None,
        can_decide: false,
        confined: None,
    };

    let page = service
        .list(viewer, ApprovalListFilter::All, None, None, None)
        .await
        .expect("empty");
    let error = service.get(41, viewer).await.expect_err("hidden");
    let counts = service.counts(viewer).await.expect("zero");

    assert!(page.items.is_empty());
    assert!(matches!(error, ApprovalError::NotFound { request_id: 41 }));
    assert_eq!(counts, ApprovalCounts::default());
    assert_eq!(statements(service, db), "");
}

#[tokio::test]
async fn a_request_outside_the_viewers_scope_reads_as_not_found() {
    let db = mock()
        .append_exec_results([updated(0), updated(0)])
        .append_query_results([none::<approval_requests::Model>()]);
    let (service, db) = service_with(db, None);

    let error = service
        .get(
            41,
            ApprovalViewer {
                user_id: Some(99),
                can_decide: false,
                confined: None,
            },
        )
        .await
        .expect_err("hidden");

    assert!(matches!(error, ApprovalError::NotFound { request_id: 41 }));
    assert!(statements(service, db).contains(r#""approval_requests"."requested_by" ="#));
}

#[tokio::test]
async fn counts_separate_what_waits_for_me_from_what_i_asked_for() {
    let db = mock()
        .append_query_results([count_row(2)])
        .append_query_results([count_row(5)]);
    let (service, db) = service_with(db, None);

    let counts = service
        .counts(ApprovalViewer {
            user_id: Some(APPROVER),
            can_decide: true,
            confined: None,
        })
        .await
        .expect("counted");

    assert_eq!(
        counts,
        ApprovalCounts {
            awaiting_my_decision: 5,
            my_pending: 2,
        }
    );
    // My own requests never count as waiting for my decision, nor those
    // asked with a key or a token I created, which I may not decide either.
    let log = statements(service, db);
    assert!(
        log.contains(r#""approval_requests"."requested_by" <>"#),
        "{log}"
    );
    assert!(
        log.contains(r#"NOT ("approval_requests"."requester_kind" = $"#),
        "{log}"
    );
    assert!(
        log.contains(r#"SELECT "id" FROM "api_keys" WHERE "api_keys"."created_by_user_id" = $"#),
        "{log}"
    );
    assert!(
        log.contains(
            r#"SELECT "id" FROM "deployment_tokens" WHERE "deployment_tokens"."created_by" = $"#
        ),
        "{log}"
    );
    assert!(
        log.contains(r#""approval_requests"."requester_credential_id" IS NOT NULL"#),
        "{log}"
    );
}

#[test]
fn pagination_is_clamped_to_what_the_list_serves() {
    assert_eq!(normalize_pagination(None, None), (1, DEFAULT_PAGE_SIZE));
    assert_eq!(normalize_pagination(Some(0), Some(0)), (1, 1));
    assert_eq!(
        normalize_pagination(Some(3), Some(1000)),
        (3, MAX_PAGE_SIZE)
    );
    // A page past the ceiling would overflow the offset.
    assert_eq!(
        normalize_pagination(Some(u64::MAX), None).0,
        temps_core::config::MAX_PAGE
    );
}

// -- recording under concurrency (real database) -------------------------------

async fn real_database() -> Option<temps_test_utils::TestDatabase> {
    match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error)
            if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_none()
                && temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
        {
            println!("Docker not available, skipping: {error}");
            None
        }
        Err(error) => panic!("test database failed to start: {error}"),
    }
}

async fn real_requester(db: &DatabaseConnection, email: &str) -> i32 {
    users::ActiveModel {
        name: Set(email.to_string()),
        email: Set(email.to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert user")
    .id
}

fn from_requester(requester: i32, body: Vec<u8>) -> NewChangeRequest {
    let mut request = new_request(STORED_BODY);
    request.requester.user_id = Some(requester);
    request.request.body = Bytes::from(body);
    request
}

async fn pending_rows(db: &DatabaseConnection, requester: i32) -> u64 {
    approval_requests::Entity::find()
        .filter(approval_requests::Column::RequestedBy.eq(requester))
        .count(db)
        .await
        .expect("count requests")
}

#[tokio::test]
async fn asking_again_with_other_rights_is_a_request_of_its_own() {
    // Answered with the one asked as an administrator, they would wait for a
    // request that can no longer run.
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let requester = real_requester(db.as_ref(), "demoted@example.test").await;
    let service = ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    );
    let ask = |grant: &str| {
        let mut request = from_requester(requester, STORED_BODY.to_vec());
        request.requester_grant = grant.to_string();
        service.request_approval(request)
    };

    let as_admin = ask("admin").await.expect("recorded");
    assert_eq!(ask("admin").await.expect("the same one").id, as_admin.id);
    assert_ne!(ask("user").await.expect("recorded").id, as_admin.id);
    assert_eq!(pending_rows(db.as_ref(), requester).await, 2);
}

#[tokio::test]
async fn the_same_change_submitted_at_once_is_recorded_once() {
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let requester = real_requester(db.as_ref(), "concurrent-same@example.test").await;
    let service = Arc::new(ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    ));

    let submissions: Vec<_> = (0..8)
        .map(|_| {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .request_approval(from_requester(requester, STORED_BODY.to_vec()))
                    .await
            })
        })
        .collect();
    let mut tickets = Vec::new();
    for submission in submissions {
        tickets.push(submission.await.expect("task ran").expect("recorded").id);
    }

    assert_eq!(pending_rows(db.as_ref(), requester).await, 1);
    assert!(tickets.iter().all(|id| *id == tickets[0]), "{tickets:?}");
}

#[tokio::test]
async fn submissions_at_once_never_pass_the_pending_limit_together() {
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let requester = real_requester(db.as_ref(), "concurrent-limit@example.test").await;
    let other = real_requester(db.as_ref(), "concurrent-other@example.test").await;
    let service = Arc::new(ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    ));

    let extra = 6;
    let submissions: Vec<_> = (0..MAX_PENDING_PER_REQUESTER + extra)
        .map(|n| {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .request_approval(from_requester(
                        requester,
                        format!(r#"{{"name":"shop-{n}"}}"#).into_bytes(),
                    ))
                    .await
            })
        })
        .collect();
    let mut refused = 0_u64;
    for submission in submissions {
        match submission.await.expect("task ran") {
            Ok(_) => {}
            Err(ChangeApprovalError::TooManyPending { .. }) => refused += 1,
            Err(error) => panic!("unexpected failure: {error}"),
        }
    }

    assert_eq!(
        pending_rows(db.as_ref(), requester).await,
        MAX_PENDING_PER_REQUESTER
    );
    assert_eq!(refused, extra);
    // Another requester is not held up by this one's limit.
    service
        .request_approval(from_requester(other, STORED_BODY.to_vec()))
        .await
        .expect("another requester records");
}

// -- credential attribution (real database) -------------------------------------

async fn real_api_key(db: &DatabaseConnection, user_id: i32, created_by: i32, tag: &str) -> i32 {
    let mut key: temps_entities::api_keys::ActiveModel =
        api_key(0, user_id, Some(created_by)).into();
    key.id = sea_orm::ActiveValue::NotSet;
    key.name = Set(format!("automation-{tag}"));
    key.key_hash = Set(format!("hash-{tag}"));
    key.key_prefix = Set(format!("tk_{tag}"));
    key.insert(db).await.expect("insert api key").id
}

fn through_key(requester: i32, key_id: i32, body: &[u8]) -> NewChangeRequest {
    let mut request = from_requester(requester, body.to_vec());
    request.requester.kind = ChangeRequesterKind::ApiKey;
    request.requester.credential_id = Some(key_id);
    request
}

#[tokio::test]
async fn the_same_change_through_another_key_is_its_own_request() {
    // Asked through a key that was revoked since, the first request can no
    // longer be approved; asking again through a valid key must not be
    // answered with it.
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let requester = real_requester(db.as_ref(), "two-keys@example.test").await;
    let first_key = real_api_key(db.as_ref(), requester, requester, "first").await;
    let second_key = real_api_key(db.as_ref(), requester, requester, "second").await;
    let service = ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    );

    let first = service
        .request_approval(through_key(requester, first_key, STORED_BODY))
        .await
        .expect("recorded");
    let second = service
        .request_approval(through_key(requester, second_key, STORED_BODY))
        .await
        .expect("recorded");
    let again = service
        .request_approval(through_key(requester, first_key, STORED_BODY))
        .await
        .expect("answered");

    assert_ne!(first.id, second.id);
    assert_eq!(again.id, first.id);
    assert_eq!(pending_rows(db.as_ref(), requester).await, 2);
}

#[tokio::test]
async fn the_badge_leaves_out_what_was_asked_with_a_key_the_viewer_issued() {
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let viewer = real_requester(db.as_ref(), "issuer@example.test").await;
    let requester = real_requester(db.as_ref(), "holder@example.test").await;
    let issued_by_viewer = real_api_key(db.as_ref(), requester, viewer, "issued").await;
    let own_key = real_api_key(db.as_ref(), requester, requester, "own").await;
    let service = ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    );
    let deciding = ApprovalViewer {
        user_id: Some(viewer),
        can_decide: true,
        confined: None,
    };

    service
        .request_approval(through_key(requester, issued_by_viewer, br#"{"name":"a"}"#))
        .await
        .expect("recorded");
    // The viewer may neither approve nor reject it, so it is not theirs to
    // decide.
    assert_eq!(
        service
            .counts(deciding)
            .await
            .expect("counts")
            .awaiting_my_decision,
        0
    );

    service
        .request_approval(through_key(requester, own_key, br#"{"name":"b"}"#))
        .await
        .expect("recorded");
    // Asked without a credential: still counted (no `NULL IN (...)` drop).
    service
        .request_approval(from_requester(requester, br#"{"name":"c"}"#.to_vec()))
        .await
        .expect("recorded");
    assert_eq!(
        service
            .counts(deciding)
            .await
            .expect("counts")
            .awaiting_my_decision,
        2
    );
}

// -- the settings save (real database) -------------------------------------------

/// An administrator whose second factor and role are as old as given, in hours.
async fn real_administrator(
    db: &DatabaseConnection,
    email: &str,
    factor_hours: i64,
    role_hours: i64,
) -> i32 {
    let id = real_requester(db, email).await;
    let mut row: users::ActiveModel = users::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("read user")
        .expect("the user exists")
        .into();
    row.mfa_enabled = Set(true);
    row.update(db).await.expect("enrol a factor");
    // The table's trigger recorded the factor as enrolled now.
    let recorded = user_mfa_enrollments::Entity::update_many()
        .col_expr(
            user_mfa_enrollments::Column::EnrolledAt,
            Expr::value(Utc::now() - Duration::hours(factor_hours)),
        )
        .filter(user_mfa_enrollments::Column::UserId.eq(id))
        .exec(db)
        .await
        .expect("age the factor");
    assert_eq!(recorded.rows_affected, 1);
    // Migrations do not seed roles; the first boot does.
    let existing = temps_entities::roles::Entity::find()
        .filter(
            temps_entities::roles::Column::Name.eq(temps_entities::types::RoleType::Admin.as_str()),
        )
        .one(db)
        .await
        .expect("read roles");
    let role = match existing {
        Some(role) => role,
        None => temps_entities::roles::ActiveModel {
            name: Set(temps_entities::types::RoleType::Admin.as_str().to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("create the admin role"),
    };
    let granted = user_roles::ActiveModel {
        user_id: Set(id),
        role_id: Set(role.id),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("make them an administrator");
    // Inserting stamps the time itself.
    user_roles::Entity::update_many()
        .col_expr(
            user_roles::Column::CreatedAt,
            Expr::value(Utc::now() - Duration::hours(role_hours)),
        )
        .filter(user_roles::Column::Id.eq(granted.id))
        .exec(db)
        .await
        .expect("age the role");
    id
}

#[tokio::test]
async fn approvals_stay_on_only_under_settings_somebody_else_meets() {
    // A minimum age nobody else meets would hold every later change, turning
    // approvals back off included.
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let actor = real_administrator(db.as_ref(), "actor@example.test", 900, 900).await;
    // One was promoted, the other enrolled, too recently for 24 hours.
    real_administrator(db.as_ref(), "new-role@example.test", 900, 2).await;
    real_administrator(db.as_ref(), "new-factor@example.test", 2, 900).await;
    let settings = crate::approvals::ApprovalSettingsService::new(db.clone());
    let off = settings.get().await.expect("read settings");
    let wanted = |hours| crate::approvals::ApprovalSettings {
        enabled: true,
        approver_mfa_min_age_hours: hours,
        ..off
    };
    let refused = |result: Result<_, ApprovalError>, hours: i32| {
        let error = result.map(|_| ()).expect_err("nobody else meets it");
        assert!(
            matches!(
                error,
                ApprovalError::NoEligibleApprover { user_id, min_age_hours }
                    if user_id == actor && min_age_hours == hours
            ),
            "{error:?}"
        );
    };

    refused(
        settings
            .update(
                actor,
                actor,
                off,
                wanted(24),
                &temps_core::Clearance::Settled,
            )
            .await,
        24,
    );
    assert_eq!(settings.get().await.expect("read settings"), off);

    real_administrator(db.as_ref(), "settled@example.test", 48, 48).await;
    settings
        .update(
            actor,
            actor,
            off,
            wanted(24),
            &temps_core::Clearance::Settled,
        )
        .await
        .expect("one other administrator meets 24 hours");
    // Raised while on: nobody else is that old, so it is refused too.
    refused(
        settings
            .update(
                actor,
                actor,
                wanted(24),
                wanted(72),
                &temps_core::Clearance::Settled,
            )
            .await,
        72,
    );
    // Turning them off is never refused for want of an approver.
    settings
        .update(
            actor,
            actor,
            wanted(24),
            off,
            &temps_core::Clearance::Settled,
        )
        .await
        .expect("turned off");
}

#[tokio::test]
async fn an_administrator_who_holds_the_others_password_does_not_count_as_an_approver() {
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let actor = real_administrator(db.as_ref(), "actor@example.test", 900, 900).await;
    let other = real_administrator(db.as_ref(), "other@example.test", 900, 900).await;
    // Someone else's reset says nothing about these two.
    let bystander = real_requester(db.as_ref(), "bystander@example.test").await;
    let settings = crate::approvals::ApprovalSettingsService::new(db.clone());
    let off = settings.get().await.expect("read settings");
    let on = crate::approvals::ApprovalSettings {
        enabled: true,
        ..off
    };
    let record = |reset: user_password_recipients::Model| {
        user_password_recipients::Entity::insert(reset.into_active_model())
    };
    record(password_reset(29, bystander, other))
        .exec_without_returning(db.as_ref())
        .await
        .expect("record the unrelated reset");
    let count = || settings.other_eligible_approvers(actor, on);
    assert_eq!(count().await.expect("count"), 1);

    // In either direction, `approve` refuses one of them for the other.
    for (target, approver) in [(actor, other), (other, actor)] {
        record(password_reset(30, target, approver))
            .exec_without_returning(db.as_ref())
            .await
            .expect("record the reset");
        assert_eq!(count().await.expect("count"), 0);
        let refused = settings
            .update(actor, actor, off, on, &temps_core::Clearance::Settled)
            .await
            .expect_err("nobody could approve for them");
        assert!(
            matches!(refused, ApprovalError::NoEligibleApprover { user_id, .. } if user_id == actor),
            "{refused:?}"
        );
        user_password_recipients::Entity::delete_by_id((target, approver))
            .exec(db.as_ref())
            .await
            .expect("forget the reset");
    }
    settings
        .update(actor, actor, off, on, &temps_core::Clearance::Settled)
        .await
        .expect("neither holds the other's password");
}

#[tokio::test]
async fn a_later_reset_does_not_make_someone_shown_the_password_a_second_person_again() {
    // `first` was shown the account's password, signed in as it and made a
    // key. The next reset ends the sessions and leaves the key.
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let account = real_requester(db.as_ref(), "reset-twice@example.test").await;
    let first = real_requester(db.as_ref(), "approved-first@example.test").await;
    let second = real_requester(db.as_ref(), "approved-second@example.test").await;
    let bystander = real_requester(db.as_ref(), "approved-none@example.test").await;
    let service = ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    );
    let accounts = crate::user_service::UserService::new(
        db.clone(),
        crate::mfa_guard::test_support::encryption(),
    );
    // `first` approved two of them, which is one record of the latest.
    for (user_id, approval_request_id) in [(first, 30), (second, 31), (first, 32), (second, 33)] {
        let shown_to = crate::user_service::PasswordRecipient {
            user_id,
            approval_request_id,
        };
        accounts
            .admin_reset_password(account, Some(shown_to), &temps_core::Clearance::Settled)
            .await
            .expect("reset");
    }

    let asked = service
        .request_approval(from_requester(account, STORED_BODY.to_vec()))
        .await
        .expect("recorded");
    let row = approval_requests::Entity::find_by_id(asked.id)
        .one(db.as_ref())
        .await
        .expect("read request")
        .expect("it exists");
    for (approver, reset) in [(first, 32), (second, 33)] {
        let refused = service
            .ensure_not_in_control_of_requester(&row, RequestCredential::default(), approver)
            .await
            .expect_err("they were shown a password of the account");
        assert!(
            matches!(
                refused,
                ApprovalError::ApproverHoldsRequesterPassword { user_id, reset_request_id, .. }
                    if user_id == approver && reset_request_id == reset
            ),
            "{refused:?}"
        );
    }
    service
        .ensure_not_in_control_of_requester(&row, RequestCredential::default(), bystander)
        .await
        .expect("they were never shown one");
}

#[tokio::test]
async fn everyone_ever_shown_the_password_is_refused_not_only_the_last() {
    const LATER: i32 = 56;
    let recorder = Recorder::default();
    let db = mock()
        .append_query_results([vec![pending(41)]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([vec![
            password_reset(31, REQUESTER, LATER),
            password_reset(30, REQUESTER, APPROVER),
        ]]);
    let (service, db) = service_with(db, Some(recording_router(&recorder, StatusCode::OK, "{}")));

    let error = service.approve(41, &approver()).await.expect_err("refused");

    assert!(
        matches!(
            error,
            ApprovalError::ApproverHoldsRequesterPassword {
                user_id: APPROVER,
                requester_id: REQUESTER,
                reset_request_id: 30,
                ..
            }
        ),
        "{error:?}"
    );
    assert_nothing_ran(&recorder, service, db);
}

#[tokio::test]
async fn ending_every_session_of_an_account_withdraws_what_it_asked_for() {
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let suspected = real_requester(db.as_ref(), "suspected@example.test").await;
    let other = real_requester(db.as_ref(), "other@example.test").await;
    let service = ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    );
    // Asked with no session at all, so only the withdrawal can stop it.
    let withdrawn = service
        .request_approval(from_requester(suspected, STORED_BODY.to_vec()))
        .await
        .expect("recorded");
    let kept = service
        .request_approval(from_requester(other, STORED_BODY.to_vec()))
        .await
        .expect("recorded");
    let status = |id: i32| {
        let db = db.clone();
        async move {
            approval_requests::Entity::find_by_id(id)
                .one(db.as_ref())
                .await
                .expect("read request")
                .expect("the request exists")
                .status
        }
    };

    crate::user_service::revoke_sessions_except(db.as_ref(), suspected, None)
        .await
        .expect("sessions ended");

    assert_eq!(status(withdrawn.id).await, "cancelled");
    assert_eq!(status(kept.id).await, "pending");
}

/// Another save holds the settings when an approved one gets to them. It is
/// made if they are free again in time, and not once its time is over.
#[tokio::test]
async fn an_approved_save_still_waiting_for_the_settings_when_its_time_is_over_is_not_made() {
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let actor = real_requester(db.as_ref(), "turns-off@example.test").await;
    let settings = crate::approvals::ApprovalSettingsService::new(db.clone());
    let current = settings.get().await.expect("read settings");
    let wanted = crate::approvals::ApprovalSettings {
        request_ttl_hours: current.request_ttl_hours + 1,
        ..current
    };
    for in_time in [false, true] {
        let approved = ApprovedChange::new(41, "change_approval_settings");
        let clearance = temps_core::Clearance::approved(&approved);
        let holder = db.begin().await.expect("transaction");
        crate::approvals::settings::lock_settings(&holder)
            .await
            .expect("hold the settings");
        let pid = crate::test_locks::backend_pid(&holder).await;
        let (answer, ()) = tokio::join!(
            settings.update(actor, actor, current, wanted, &clearance),
            async {
                crate::test_locks::wait_until_blocked_by(
                    db.as_ref(),
                    pid,
                    crate::test_locks::REACHES_LOCK_WITHIN,
                )
                .await;
                if !in_time {
                    assert!(approved.run().end(), "it only waits");
                }
                holder.rollback().await.expect("let go of the settings");
            }
        );
        let stored = settings.get().await.expect("read settings");
        if in_time {
            answer.expect("approved, and in time");
            assert_eq!(stored, wanted);
            assert!(!approved.run().end(), "it is made already");
        } else {
            assert!(
                matches!(
                    answer,
                    Err(ApprovalError::Clearance(
                        temps_core::ClearanceRefused::RunEnded { request_id: 41, .. }
                    ))
                ),
                "{answer:?}"
            );
            assert_eq!(stored, current, "nothing was saved");
        }
    }
}

#[tokio::test]
async fn turning_approvals_on_needs_only_one_pooled_connection() {
    // The save holds its transaction (and the settings lock) while it counts
    // who else could approve: counted on a second connection, it would wait
    // forever for the one it holds when the pool has one.
    let Some(database) = real_database().await else {
        return;
    };
    let setup = database.connection_arc();
    let actor = real_requester(setup.as_ref(), "enabler@example.test").await;
    real_administrator(setup.as_ref(), "second-admin@example.test", 48, 48).await;

    let mut options = temps_database::connect_options(database.database_url.clone());
    options
        .max_connections(1)
        .min_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5));
    let single = Arc::new(
        sea_orm::Database::connect(options)
            .await
            .expect("connect a one-connection pool"),
    );
    let settings = crate::approvals::ApprovalSettingsService::new(single);
    let current = settings.get().await.expect("read settings");

    let change = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        settings.update(
            actor,
            actor,
            current,
            crate::approvals::ApprovalSettings {
                enabled: true,
                ..current
            },
            &temps_core::Clearance::Settled,
        ),
    )
    .await
    .expect("the save finished instead of waiting for a second connection")
    .expect("approvals turned on");
    assert!(change.current.enabled);
}

#[tokio::test]
async fn ending_the_browser_session_that_asked_withdraws_the_request() {
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let requester = real_requester(db.as_ref(), "signs-out@example.test").await;
    let mut row: sessions::ActiveModel = requester_session().into();
    row.id = sea_orm::ActiveValue::NotSet;
    row.user_id = Set(requester);
    row.session_token = Set("asked-from-here".to_string());
    let session = row.insert(db.as_ref()).await.expect("insert session");
    let service = ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    );
    let mut request = from_requester(requester, STORED_BODY.to_vec());
    request.requester.credential_id = Some(session.id);
    let ticket = service.request_approval(request).await.expect("recorded");
    let viewer = ApprovalViewer {
        user_id: Some(requester + 1),
        can_decide: true,
        confined: None,
    };
    let revoked = |view: ApprovalRequestView| view.credential.revoked;
    // Counted by the claim's own condition, as well as shown.
    let claimable = || async {
        let row = approval_requests::Entity::find_by_id(ticket.id)
            .one(db.as_ref())
            .await
            .expect("read request")
            .expect("the request exists");
        approval_requests::Entity::find()
            .filter(credential_still_valid(&row, Utc::now()))
            .filter(requester_still_exists(&row))
            .count(db.as_ref())
            .await
            .expect("count")
    };

    assert!(!revoked(
        service.get(ticket.id, viewer).await.expect("read")
    ));
    assert_eq!(claimable().await, 1);

    sessions::Entity::delete_by_id(session.id)
        .exec(db.as_ref())
        .await
        .expect("sign out");

    assert!(revoked(service.get(ticket.id, viewer).await.expect("read")));
    assert_eq!(claimable().await, 0);
}

#[tokio::test]
async fn a_bound_key_follows_its_own_requests_and_no_neighbour() {
    use sea_orm::ConnectionTrait;
    let Some(database) = real_database().await else {
        return;
    };
    let db = database.connection_arc();
    let requester = real_requester(db.as_ref(), "pipeline-owner@example.test").await;
    db.execute_unprepared(
        "INSERT INTO projects(id,name,slug,repo_name,repo_owner,directory,main_branch,preset,\
         created_at,updated_at) VALUES\
         (7001,'bound','bound','app','example','.','main','static',now(),now()),\
         (7003,'other','other','app','example','.','main','static',now(),now())",
    )
    .await
    .expect("insert projects");
    let service = ApprovalService::new(
        db.clone(),
        encryption(),
        Arc::new(ApprovalReplayHandle::new()),
    );
    let ask = |kind: ChangeRequesterKind, credential_id: i32, project_id: i32, environment: i32| {
        // Its own body, so no two are the same request.
        let body = format!(
            r#"{{"as":"{}{credential_id}{project_id}{environment}"}}"#,
            kind.as_str()
        );
        let mut request = from_requester(requester, body.into_bytes());
        request.requester.kind = kind;
        request.requester.credential_id = Some(credential_id);
        request.project_id = Some(project_id);
        request.environment_id = Some(environment);
        let service = &service;
        async move {
            service
                .request_approval(request)
                .await
                .expect("recorded")
                .id
        }
    };
    let own = ask(ChangeRequesterKind::ApiKey, 5, 7001, 9001).await;
    let own_elsewhere = ask(ChangeRequesterKind::ApiKey, 5, 7001, 9002).await;
    let neighbours = [
        // Another key of the same person, the same key on another project,
        // and a session that happens to carry the same number.
        ask(ChangeRequesterKind::ApiKey, 6, 7001, 9001).await,
        ask(ChangeRequesterKind::ApiKey, 5, 7003, 9001).await,
        ask(ChangeRequesterKind::UserSession, 5, 7001, 9001).await,
    ];

    for (environment_id, seen) in [(Some(9001), vec![own]), (None, vec![own_elsewhere, own])] {
        let key = bound_key(requester, 5, environment_id);
        let page = service
            .list(
                ApprovalViewer::from_auth(&key),
                ApprovalListFilter::Pending,
                None,
                None,
                None,
            )
            .await
            .expect("listed");
        let ids: Vec<i32> = page.items.iter().map(|view| view.request.id).collect();
        assert_eq!(ids, seen);
        for id in neighbours {
            assert!(matches!(
                service.cancel(id, &key).await,
                Err(ApprovalError::NotFound { .. })
            ));
        }
    }
    let key = bound_key(requester, 5, Some(9001));
    assert!(service.cancel(own_elsewhere, &key).await.is_err());
    let withdrawn = service.cancel(own, &key).await.expect("its own request");
    assert_eq!(withdrawn.request.status, "cancelled");
    let waiting = approval_requests::Entity::find()
        .filter(approval_requests::Column::Status.eq(ApprovalStatus::Pending.as_str()))
        .count(db.as_ref())
        .await
        .expect("count");
    assert_eq!(waiting, 4, "every other request still waits");
}

// -- access ended while an approval is being made (real database) --------------

/// What ends while the approval waits for the last check before it runs.
#[derive(Debug, Clone, Copy)]
enum Ends {
    Nothing,
    RequesterSignsOut,
    RequesterKeyDeactivated,
    RequesterKeyRotated,
    EverySessionOfTheRequester,
    ApproverSignsOut,
    ApproverDemoted,
}

/// Team access that lets everyone in. The second time an approval asks, which
/// is the last thing it waits for before the request runs, `ends` has happened
/// by the time it answers.
struct EndsMeanwhile {
    db: Arc<DatabaseConnection>,
    asked: std::sync::atomic::AtomicUsize,
    ends: Ends,
    requester: i32,
    requester_session: i32,
    requester_key: i32,
    approver: i32,
    approver_session: i32,
}

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for EndsMeanwhile {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        if self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 1 {
            return Ok(true);
        }
        let db = self.db.as_ref();
        match self.ends {
            Ends::Nothing => {}
            Ends::RequesterSignsOut => {
                sessions::Entity::delete_by_id(self.requester_session)
                    .exec(db)
                    .await?;
            }
            Ends::RequesterKeyDeactivated => {
                temps_entities::api_keys::Entity::update_many()
                    .col_expr(
                        temps_entities::api_keys::Column::IsActive,
                        Expr::value(false),
                    )
                    .filter(temps_entities::api_keys::Column::Id.eq(self.requester_key))
                    .exec(db)
                    .await?;
            }
            Ends::RequesterKeyRotated => {
                crate::approvals::withdraw::withdraw_requests_of_key(db, self.requester_key)
                    .await?;
            }
            Ends::EverySessionOfTheRequester => {
                crate::approvals::withdraw::withdraw_requests_of(db, self.requester).await?;
            }
            Ends::ApproverSignsOut => {
                sessions::Entity::delete_by_id(self.approver_session)
                    .exec(db)
                    .await?;
            }
            Ends::ApproverDemoted => {
                user_roles::Entity::delete_many()
                    .filter(user_roles::Column::UserId.eq(self.approver))
                    .exec(db)
                    .await?;
            }
        }
        Ok(true)
    }
}

async fn real_session(db: &DatabaseConnection, user_id: i32, stepped_up: bool) -> i32 {
    sessions::ActiveModel {
        user_id: Set(user_id),
        session_token: Set(format!("session-of-{user_id}")),
        expires_at: Set(Utc::now() + Duration::days(1)),
        mfa_pending: Set(false),
        step_up_expires_at: Set(stepped_up.then(|| Utc::now() + Duration::minutes(5))),
        mfa_failed_attempts: Set(0),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert session")
    .id
}

async fn real_project(db: &DatabaseConnection) -> i32 {
    temps_entities::projects::ActiveModel {
        name: Set("shop".to_string()),
        slug: Set("shop".to_string()),
        repo_name: Set("shop".to_string()),
        repo_owner: Set("example".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::Static),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert project")
    .id
}

#[tokio::test]
async fn access_that_ends_while_the_approval_waits_stops_the_change() {
    // Checked before the request was claimed, and claimed before the last
    // check, a request ran for a credential that no longer worked: withdrawing
    // it only finds requests nobody has claimed.
    let cases = [
        (Ends::Nothing, "executed"),
        (Ends::RequesterSignsOut, "pending"),
        (Ends::RequesterKeyDeactivated, "pending"),
        (Ends::RequesterKeyRotated, "cancelled"),
        (Ends::EverySessionOfTheRequester, "cancelled"),
        (Ends::ApproverSignsOut, "pending"),
        (Ends::ApproverDemoted, "pending"),
    ];
    for (ends, left) in cases {
        let Some(database) = real_database().await else {
            return;
        };
        let db = database.connection_arc();
        let requester = real_requester(db.as_ref(), "asks@example.test").await;
        let approver = real_administrator(db.as_ref(), "approves@example.test", 48, 48).await;
        let requester_session = real_session(db.as_ref(), requester, false).await;
        let approver_session = real_session(db.as_ref(), approver, true).await;
        let requester_key = real_api_key(db.as_ref(), requester, requester, "asks").await;
        let project_id = real_project(db.as_ref()).await;

        let recorder = Recorder::default();
        let replay = Arc::new(ApprovalReplayHandle::new());
        replay.set(recording_router(&recorder, StatusCode::OK, "{}"));
        let service = ApprovalService::new(db.clone(), encryption(), replay);
        service.set_project_access(Arc::new(EndsMeanwhile {
            db: db.clone(),
            asked: Default::default(),
            ends,
            requester,
            requester_session,
            requester_key,
            approver,
            approver_session,
        }));
        let mut request = match ends {
            Ends::RequesterKeyDeactivated | Ends::RequesterKeyRotated => {
                through_key(requester, requester_key, STORED_BODY)
            }
            Ends::Nothing
            | Ends::RequesterSignsOut
            | Ends::EverySessionOfTheRequester
            | Ends::ApproverSignsOut
            | Ends::ApproverDemoted => {
                let mut request = from_requester(requester, STORED_BODY.to_vec());
                request.requester.credential_id = Some(requester_session);
                request
            }
        };
        request.project_id = Some(project_id);
        let ticket = service.request_approval(request).await.expect("recorded");

        let outcome = service
            .approve(
                ticket.id,
                &AuthContext::new_persisted_session(
                    user(approver, true),
                    Role::Admin,
                    approver_session,
                ),
            )
            .await;

        let ran = matches!(ends, Ends::Nothing);
        assert_eq!(outcome.is_ok(), ran, "{ends:?}: {outcome:?}");
        assert_eq!(recorder.seen().len(), usize::from(ran), "{ends:?}");
        let status = approval_requests::Entity::find_by_id(ticket.id)
            .one(db.as_ref())
            .await
            .expect("read request")
            .expect("the request exists")
            .status;
        assert_eq!(status, left, "{ends:?}");
    }
}
