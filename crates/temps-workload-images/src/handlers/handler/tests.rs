// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Mutex;

use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_authz::Role;
use temps_docker_util::image_reference::ImageReference;
use temps_entities::{image_policies, users};
use tower::ServiceExt;

use super::*;
use crate::services::{ImagePolicyService, RuleOrigin, StoredImagePolicy};

/// Keeps what was audited, as operation type and serialized body.
#[derive(Default)]
struct RecordingAudit(Mutex<Vec<(String, String)>>);

#[async_trait::async_trait]
impl temps_core::AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.0
            .lock()
            .expect("audit lock")
            .push((operation.operation_type(), operation.serialize()?));
        Ok(())
    }
}

fn user() -> users::Model {
    let now = chrono::Utc::now();
    users::Model {
        id: 1,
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

fn session(role: Role) -> AuthContext {
    AuthContext::new_session(user(), role)
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

fn row(require_digest: bool, revision: i32) -> image_policies::Model {
    let now = chrono::Utc::now();
    image_policies::Model {
        id: 1,
        environment_id: None,
        require_digest,
        revision,
        updated_by: None,
        created_at: now,
        updated_at: now,
    }
}

fn state(rows: Vec<Vec<image_policies::Model>>) -> (Arc<ImagePolicyAppState>, Arc<RecordingAudit>) {
    let audit = Arc::new(RecordingAudit::default());
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(rows)
        .into_connection();
    let state = Arc::new(ImagePolicyAppState {
        policy_service: Arc::new(ImagePolicyService::new(Arc::new(db))),
        audit_service: audit.clone(),
        project_access_checker: None,
    });
    (state, audit)
}

fn turn_on(expected_revision: i32) -> UpdateImagePolicyRequest {
    UpdateImagePolicyRequest {
        require_digest: true,
        expected_revision,
    }
}

async fn change_server(
    auth: AuthContext,
    rows: Vec<Vec<image_policies::Model>>,
) -> (Option<StatusCode>, Vec<(String, String)>) {
    let (state, audit) = state(rows);
    let status = update_server_image_policy(
        RequireAuth(auth),
        State(state),
        Extension(metadata()),
        Json(turn_on(1)),
    )
    .await
    .err()
    .map(|problem| problem.status_code);
    let recorded = audit.0.lock().expect("audit lock").clone();
    (status, recorded)
}

#[tokio::test]
async fn every_route_needs_a_sign_in() {
    for path in ["/image-policy", "/projects/1/environments/2/image-policy"] {
        for (method, body) in [
            ("GET", ""),
            ("PUT", r#"{"require_digest":false,"expected_revision":0}"#),
        ] {
            let (state, audit) = state(vec![]);
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = configure_routes()
                .layer(Extension(metadata()))
                .with_state(state)
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
            assert!(audit.0.lock().expect("audit lock").is_empty());
        }
    }
}

#[tokio::test]
async fn only_an_instance_administrator_changes_the_server_policy() {
    for role in [Role::Reader, Role::User] {
        let (status, audited) = change_server(session(role), vec![]).await;
        assert_eq!(status, Some(StatusCode::FORBIDDEN));
        assert!(audited.is_empty());
    }
}

/// An API key that holds settings:write, made by an administrator, still
/// cannot loosen what the server runs.
#[test]
fn a_custom_key_is_not_an_instance_administrator() {
    let auth = AuthContext::new_api_key(
        user(),
        None,
        Some(vec![temps_authz::Permission::SettingsWrite]),
        "ci".to_string(),
        9,
    );
    let refusal = require_instance_admin(&auth).unwrap_err();
    assert_eq!(refusal.status_code, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_change_is_audited_with_the_old_and_the_new_value() {
    let (status, audited) = change_server(
        session(Role::Admin),
        vec![vec![row(false, 1)], vec![row(true, 2)]],
    )
    .await;
    assert_eq!(status, None);
    assert_eq!(audited.len(), 1);
    let (operation, body) = &audited[0];
    assert_eq!(operation, "SERVER_IMAGE_POLICY_UPDATED");
    assert!(body.contains("\"old_require_digest\":false"), "{body}");
    assert!(body.contains("\"new_require_digest\":true"), "{body}");
}

#[tokio::test]
async fn a_stale_change_is_a_conflict_and_is_not_audited() {
    let (status, audited) = change_server(session(Role::Admin), vec![vec![row(false, 4)]]).await;
    assert_eq!(status, Some(StatusCode::CONFLICT));
    assert!(audited.is_empty());
}

#[tokio::test]
async fn a_reader_cannot_change_an_environments_policy() {
    let (state, _) = state(vec![]);
    let status = update_environment_image_policy(
        RequireAuth(session(Role::Reader)),
        State(state),
        Extension(metadata()),
        Path((1, 2)),
        Json(turn_on(0)),
    )
    .await
    .err()
    .map(|problem| problem.status_code);
    assert_eq!(status, Some(StatusCode::FORBIDDEN));
}

#[test]
fn an_environment_response_says_what_applies_and_why() {
    let on = StoredImagePolicy {
        require_digest: true,
        revision: 1,
        updated_at: None,
    };
    let response = EnvironmentImagePolicyResponse::new(StoredImagePolicy::default(), &on);
    assert!(!response.require_digest);
    assert!(response.server_require_digest && response.effective_require_digest);
    let response = EnvironmentImagePolicyResponse::new(on, &StoredImagePolicy::default());
    assert!(response.require_digest && response.effective_require_digest);
    assert!(!response.server_require_digest);
}

#[test]
fn a_refusal_is_a_problem_the_client_can_act_on() {
    let refusal = Problem::from(ImageAdmissionError::DigestRequired {
        reference: "nginx:1".into(),
        name: "docker.io/library/nginx".into(),
        origin: RuleOrigin::Server,
    });
    assert_eq!(refusal.status_code, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        refusal.body.get("type").and_then(|value| value.as_str()),
        Some(IMAGE_NOT_ALLOWED_PROBLEM_TYPE)
    );

    let invalid = ImageReference::parse("not valid").unwrap_err();
    assert_eq!(
        Problem::from(ImageAdmissionError::InvalidReference(invalid)).status_code,
        StatusCode::BAD_REQUEST
    );
}
