// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::body::Bytes;
use axum::http::{Request, StatusCode};
use axum::Router;
use sea_orm::{DatabaseBackend, DbErr, MockDatabase, MockExecResult, Value};
use temps_core::{ApprovalDetail, ChangeRequester};
use temps_entities::approval_settings;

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
        required_permission: "projects:create".to_string(),
        summary: "Creating project 'shop'".to_string(),
        details: serde_json::json!([{ "label": "Name", "value": "shop" }]),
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
        last_used_at: None,
        created_at: now,
        updated_at: now,
        created_by,
        sandbox_id: None,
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
        last_used_at: None,
        created_at: now,
        updated_at: now,
        service_id: None,
        project_id: None,
        environment_id: None,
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
    }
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

/// The reads an approval makes for an approver who passes every rule, up to
/// the compare-and-set.
fn eligible_approver(db: MockDatabase, request: approval_requests::Model) -> MockDatabase {
    db.append_query_results([vec![request]])
        .append_query_results([vec![user(REQUESTER, false)]])
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([vec![verified_session()]])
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
        required_permission: "projects:create".to_string(),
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
            approved: Some((41, "create_project".to_string())),
            precondition: None,
        }]
    );
    let log = statements(service, db);
    assert!(log.contains("executing"), "{log}");
    assert!(log.contains("executed"), "{log}");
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
        .append_query_results([vec![user(REQUESTER, false)]]);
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
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 2)]])
        .append_query_results([vec![settings_row(true, 1, 24)]])
        .append_query_results([vec![verified_session()]])
        .append_exec_results([updated(1), updated(1)])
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
    let token_request = || asked_with(ChangeRequesterKind::DeploymentToken, None, 9);
    let key_request = || asked_with(ChangeRequesterKind::ApiKey, Some(REQUESTER), 5);
    type WithCredential = fn(MockDatabase) -> MockDatabase;
    let cases: [(&str, approval_requests::Model, WithCredential); 4] = [
        ("a deactivated token", token_request(), deactivated_token),
        ("an expired token", token_request(), expired_token),
        ("a deleted token", token_request(), deleted_token),
        ("a deactivated API key", key_request(), deactivated_key),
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
        .append_query_results([vec![user(APPROVER, true)]])
        .append_query_results([vec![enrollment(APPROVER, 48)]])
        .append_query_results([vec![settings_row(true, 24, 24)]])
        .append_query_results([vec![verified_session()]])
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

#[test]
fn whoever_stands_behind_a_request_is_not_offered_to_decide_it() {
    let viewer = ApprovalViewer {
        user_id: Some(APPROVER),
        can_decide: true,
    };
    let view = |requested_by: Option<i32>, credential: RequestCredential| ApprovalRequestView {
        request: request_row(41, requested_by, ApprovalStatus::Pending),
        requester: None,
        decided_by: None,
        credential,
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
async fn settling_expires_overdue_requests_and_fails_interrupted_runs() {
    let db = mock().append_exec_results([updated(2), updated(1)]);
    let (service, db) = service_with(db, None);

    service.settle_overdue().await.expect("settled");

    let log = statements(service, db);
    assert!(log.contains("expired"), "{log}");
    assert!(log.contains(r#""expires_at" <="#), "{log}");
    assert!(
        log.contains("The server stopped while this change was running"),
        "{log}"
    );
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

// -- the settings save on a one-connection pool (real database) ------------------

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
    let other = real_requester(setup.as_ref(), "second-admin@example.test").await;
    let mut admin: users::ActiveModel = users::Entity::find_by_id(other)
        .one(setup.as_ref())
        .await
        .expect("read user")
        .expect("the user exists")
        .into();
    admin.mfa_enabled = Set(true);
    admin.update(setup.as_ref()).await.expect("enrol a factor");
    // Migrations do not seed roles; the first boot does.
    let existing = temps_entities::roles::Entity::find()
        .filter(
            temps_entities::roles::Column::Name.eq(temps_entities::types::RoleType::Admin.as_str()),
        )
        .one(setup.as_ref())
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
        .insert(setup.as_ref())
        .await
        .expect("create the admin role"),
    };
    temps_entities::user_roles::ActiveModel {
        user_id: Set(other),
        role_id: Set(role.id),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(setup.as_ref())
    .await
    .expect("make them an administrator");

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
            current,
            crate::approvals::ApprovalSettings {
                enabled: true,
                ..current
            },
        ),
    )
    .await
    .expect("the save finished instead of waiting for a second connection")
    .expect("approvals turned on");
    assert!(change.current.enabled);
}
