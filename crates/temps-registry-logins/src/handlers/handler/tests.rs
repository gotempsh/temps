// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Mutex;

use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{DatabaseBackend, MockDatabase};
use temps_authz::{Permission, Role};
use temps_entities::users;
use tower::ServiceExt;

use super::*;
use crate::check::CheckResult;
use crate::services::RegistryLoginWatch;
use crate::test_support::{database, logins, ScriptedChecker};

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

/// An API key that holds these permissions and nothing else.
fn key(permissions: &[Permission]) -> AuthContext {
    AuthContext::new_api_key(
        user(),
        None,
        Some(permissions.to_vec()),
        "rotation".to_string(),
        9,
    )
}

fn router(
    db: Arc<sea_orm::DatabaseConnection>,
    auth: Option<AuthContext>,
) -> (Router, Arc<RecordingAudit>) {
    let audit = Arc::new(RecordingAudit::default());
    let logins = logins(db);
    let state = Arc::new(RegistryLoginsAppState {
        logins: logins.clone(),
        watch: Arc::new(RegistryLoginWatch::new(
            logins,
            ScriptedChecker::new(vec![CheckResult::working()]),
            None,
        )),
        audit_service: audit.clone(),
    });
    let mut router = configure_routes().layer(Extension(metadata()));
    if let Some(auth) = auth {
        router = router.layer(Extension(auth));
    }
    (router.with_state(state), audit)
}

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    body: &str,
) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

const NEW: &str =
    r#"{"registry":"registry.example.com","username":"robot","password":"s3cret-one"}"#;

const EVERY_ROUTE: [(&str, &str, &str); 6] = [
    ("GET", "/registry-logins", ""),
    ("POST", "/registry-logins", NEW),
    ("GET", "/registry-logins/1", ""),
    ("PATCH", "/registry-logins/1", "{}"),
    ("DELETE", "/registry-logins/1", ""),
    ("POST", "/registry-logins/1/check", ""),
];

/// A database that answers nothing: a refused request must not reach it.
fn no_database() -> Arc<sea_orm::DatabaseConnection> {
    Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection())
}

#[tokio::test]
async fn every_route_needs_a_sign_in() {
    let (router, audit) = router(no_database(), None);
    for (method, path, body) in EVERY_ROUTE {
        let (status, _) = send(&router, method, path, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    assert!(audit.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn every_route_needs_its_own_permission() {
    let everything_else: Vec<Permission> = Permission::all()
        .into_iter()
        .filter(|permission| {
            !matches!(
                permission,
                Permission::RegistryLoginsRead | Permission::RegistryLoginsWrite
            )
        })
        .collect();
    for auth in [
        session(Role::User),
        session(Role::Reader),
        key(&everything_else),
    ] {
        let (router, audit) = router(no_database(), Some(auth));
        for (method, path, body) in EVERY_ROUTE {
            let (status, _) = send(&router, method, path, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        }
        assert!(audit.0.lock().unwrap().is_empty());
    }

    let (router, _) = router(no_database(), Some(key(&[Permission::RegistryLoginsRead])));
    for (method, path, body) in EVERY_ROUTE.into_iter().filter(|route| route.0 != "GET") {
        let (status, _) = send(&router, method, path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
}

/// The whole life of a login with a key that can do nothing else.
#[tokio::test]
async fn a_key_for_registry_logins_alone_manages_them() {
    let Some(database) = database().await else {
        return;
    };
    let (router, audit) = router(
        database.connection_arc(),
        Some(key(&[
            Permission::RegistryLoginsRead,
            Permission::RegistryLoginsWrite,
        ])),
    );

    let (status, login) = send(&router, "POST", "/registry-logins", NEW).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(login["name"], "registry.example.com");
    assert_eq!(login["has_password"], true);
    assert_eq!(login["status"], "unchecked");
    assert!(login.get("project_ids").is_none(), "every project");
    assert!(login.get("password").is_none());
    let path = format!("/registry-logins/{}", login["id"]);

    let (status, conflict) = send(&router, "POST", "/registry-logins", NEW).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(conflict["detail"]
        .as_str()
        .unwrap()
        .contains("registry.example.com"));

    let (status, checked) = send(&router, "POST", &format!("{path}/check"), "").await;
    assert_eq!(
        (status, &checked["status"]),
        (StatusCode::OK, &"working".into())
    );

    let change = r#"{"username":"robot-2","password":"s3cret-two","expires_at":"2030-01-02T03:04:05Z","expected_revision":1}"#;
    let (status, changed) = send(&router, "PATCH", &path, change).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(changed["username"], "robot-2");
    assert_eq!(changed["expires_at"], "2030-01-02T03:04:05Z");
    assert_eq!(changed["status"], "unchecked");
    let (status, _) = send(&router, "PATCH", &path, change).await;
    assert_eq!(status, StatusCode::CONFLICT, "a stale revision");
    let (_, changed) = send(&router, "PATCH", &path, r#"{"expires_at":null}"#).await;
    assert!(changed.get("expires_at").is_none());
    let (status, _) = send(&router, "PATCH", &path, r#"{"registry":"evil.test"}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, list) = send(&router, "GET", "/registry-logins", "").await;
    assert_eq!(list["total"], 1);
    assert!(!list.to_string().contains("s3cret"));

    let (status, _) = send(&router, "DELETE", &path, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(&router, "GET", &path, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let audited = audit.0.lock().unwrap();
    let operations: Vec<&str> = audited.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        operations,
        [
            "REGISTRY_LOGIN_CREATED",
            "REGISTRY_LOGIN_UPDATED",
            "REGISTRY_LOGIN_UPDATED",
            "REGISTRY_LOGIN_DELETED"
        ]
    );
    let update: serde_json::Value = serde_json::from_str(&audited[1].1).unwrap();
    assert_eq!(update["before"]["username"], "robot");
    assert_eq!(update["after"]["username"], "robot-2");
    assert_eq!(update["password_changed"], true);
    assert!(audited.iter().all(|(_, body)| !body.contains("s3cret")));
}

#[test]
fn a_request_does_not_print_its_password() {
    let request: CreateRegistryLoginRequest = serde_json::from_str(NEW).unwrap();
    assert!(!format!("{request:?}").contains("s3cret-one"));
}

#[test]
fn a_refused_settings_change_is_a_conflict_with_its_reason() {
    let problem = Problem::from(RegistryLoginError::Settings {
        operation: "save",
        source: temps_config::ConfigServiceError::ChangeRefused(
            temps_core::settings_refusal::SettingsWriteRefusal::Refused {
                reason: "Not on this instance.".to_string(),
            },
        ),
    });
    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    assert_eq!(problem.body["detail"], "Not on this instance.");
}
