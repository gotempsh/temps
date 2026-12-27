// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may review and apply a proposal, and what is audited.

use std::sync::Mutex;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use temps_authz::permissions::Role;
use temps_authz::AuthContext;
use tower::ServiceExt;

use super::*;
use crate::tests::{fixture, ON_WORKER};

#[derive(Default)]
struct Audits(Mutex<Vec<(String, serde_json::Value)>>);

#[async_trait::async_trait]
impl AuditLogger for Audits {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let data = serde_json::from_str(&AuditOperation::serialize(operation)?).unwrap();
        self.0
            .lock()
            .unwrap()
            .push((operation.operation_type(), data));
        Ok(())
    }
}

/// An audit log that waits, so a test can drop the request meanwhile.
#[derive(Default)]
struct SlowAudit {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    recorded: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl AuditLogger for SlowAudit {
    async fn create_audit_log(&self, _: &dyn AuditOperation) -> temps_core::AuditResult<()> {
        self.entered.notify_one();
        self.release.notified().await;
        self.recorded.notify_one();
        Ok(())
    }
}

fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "test".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

fn auth(role: Role) -> AuthContext {
    let now = chrono::Utc::now();
    AuthContext::new_session(
        temps_entities::users::Model {
            id: 7,
            name: "Policy Tester".to_string(),
            email: "policy-tester@example.test".to_string(),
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
        },
        role,
    )
}

async fn insert_the_tester(conn: &sea_orm::DatabaseConnection) {
    sea_orm::ConnectionTrait::execute_unprepared(
        conn,
        "INSERT INTO users (id, name, email, email_verified, created_at, updated_at) \
         VALUES (7, 'Policy Tester', 'policy-tester@example.test', true, now(), now())",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_client_that_disconnects_does_not_stop_the_audit() {
    let Some(f) = fixture().await else { return };
    insert_the_tester(f.db.connection()).await;
    let audit = Arc::new(SlowAudit::default());
    let app = router(Arc::new(EgressProposalAppState {
        service: crate::proposal::tests::service(&f).await,
        audit: audit.clone(),
    }));
    let mut request = Request::post(format!(
        "/network-policy/subjects/sandbox/{ON_WORKER}/egress-proposal"
    ))
    .header("content-type", "application/json")
    .extension(metadata())
    .body(Body::from(
        r#"{"destinations":[{"address":"203.0.113.7","port":443}]}"#,
    ))
    .unwrap();
    request.extensions_mut().insert(auth(Role::Admin));

    let mut request = tokio::spawn(app.oneshot(request));
    tokio::select! {
        () = audit.entered.notified() => {}
        early = &mut request => panic!("answered before the audit: {early:?}"),
    }
    request.abort();
    assert!(request.await.expect_err("aborted").is_cancelled());
    audit.release.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        audit.recorded.notified(),
    )
    .await
    .expect("the audit is still recorded");
}

/// The answer is an error a client can read: Problem Details that say `says`.
async fn assert_problem(answer: axum::response::Response, status: StatusCode, says: &str) {
    assert_eq!(answer.status(), status, "{says}");
    assert_eq!(
        answer.headers()[axum::http::header::CONTENT_TYPE],
        "application/problem+json",
        "{says}"
    );
    let body = axum::body::to_bytes(answer.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let text = |field: &str| body[field].as_str().unwrap_or_default().to_string();
    assert!(!text("title").is_empty(), "{body}");
    assert!(text("detail").contains(says), "{says:?} not in {body}");
}

#[tokio::test]
async fn only_an_instance_administrator_reviews_and_applies_and_it_is_audited() {
    let Some(f) = fixture().await else { return };
    insert_the_tester(f.db.connection()).await;
    let audits = Arc::new(Audits::default());
    let app = router(Arc::new(EgressProposalAppState {
        service: crate::proposal::tests::service(&f).await,
        audit: audits.clone(),
    }));
    let send = |role: Option<Role>, method: &str, kind: &str, body: &str| {
        let mut request = Request::builder()
            .method(method)
            .uri(format!(
                "/network-policy/subjects/{kind}/{ON_WORKER}/egress-proposal"
            ))
            .header("content-type", "application/json")
            .extension(metadata())
            .body(Body::from(body.to_string()))
            .unwrap();
        if let Some(role) = role {
            request.extensions_mut().insert(auth(role));
        }
        app.clone().oneshot(request)
    };
    let apply =
        r#"{"destinations":[{"address":"203.0.113.7","port":443,"host":"api.example.com"}]}"#;

    for (role, status, says) in [
        (None, StatusCode::UNAUTHORIZED, ""),
        (Some(Role::User), StatusCode::FORBIDDEN, "permission"),
        (Some(Role::Reader), StatusCode::FORBIDDEN, "permission"),
    ] {
        for (method, body) in [("GET", ""), ("POST", apply)] {
            let answer = send(role.clone(), method, "sandbox", body).await.unwrap();
            assert_problem(answer, status, says).await;
        }
    }
    assert!(audits.0.lock().unwrap().is_empty());

    let admin = || Some(Role::Admin);
    let proposal = send(admin(), "GET", "sandbox", "").await.unwrap();
    assert_eq!(proposal.status(), StatusCode::OK);
    let unknown = send(admin(), "GET", "toaster", "").await.unwrap();
    assert_problem(unknown, StatusCode::BAD_REQUEST, "toaster").await;
    let empty = send(admin(), "POST", "sandbox", r#"{"destinations":[]}"#)
        .await
        .unwrap();
    assert_problem(empty, StatusCode::BAD_REQUEST, "0 destinations chosen").await;
    assert!(
        audits.0.lock().unwrap().is_empty(),
        "reading is not audited"
    );

    let applied = send(admin(), "POST", "sandbox", apply).await.unwrap();
    assert_eq!(applied.status(), StatusCode::OK);
    let body = axum::body::to_bytes(applied.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["created"][0]["peer_ref"], "203.0.113.7/32");
    assert_eq!(body["already_allowed"], 0);
    {
        let audits = audits.0.lock().unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].0, "NETWORK_POLICY_EGRESS_PROPOSAL_APPLIED");
        assert_eq!(audits[0].1["allowed"][0], "203.0.113.7/32 tcp/443");
        assert_eq!(audits[0].1["user_id"], 7);
    }

    // Everything already allowed: nothing written, nothing audited.
    let again = send(admin(), "POST", "sandbox", apply).await.unwrap();
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(audits.0.lock().unwrap().len(), 1);
}
