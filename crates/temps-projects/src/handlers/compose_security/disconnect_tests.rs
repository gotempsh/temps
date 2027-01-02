// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The policy is saved before its audit record is written. Through the routes
//! as the server mounts them, a console that disconnects in between does not
//! leave a changed policy without the record, which is also what raises the
//! "Compose security policy changed" notification.

use super::*;
use axum::{body::Body, http::Request};
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
use std::collections::BTreeMap;
use temps_auth::{AuthContext, Role};
use tower::ServiceExt;

/// An audit writer that says when it was reached and stores the record only
/// once released.
#[derive(Default)]
pub(in crate::handlers) struct GatedAudit {
    pub reached: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
    pub stored: std::sync::Mutex<Vec<String>>,
    pub wrote: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl AuditLogger for GatedAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.reached.notify_one();
        self.release.notified().await;
        self.stored
            .lock()
            .expect("not poisoned")
            .push(operation.operation_type());
        self.wrote.notify_one();
        Ok(())
    }
}

pub(in crate::handlers) struct LetsThrough;

#[async_trait::async_trait]
impl temps_core::SensitiveActionAuthorizer for LetsThrough {
    async fn authorize(
        &self,
        _action: &temps_core::SensitiveAction,
        _principal: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        Ok(temps_core::SensitiveActionDecision::Allow)
    }
}

/// A gate that asks nobody, as while approvals are off.
pub(in crate::handlers) fn open_gate() -> temps_auth::ApprovalGate {
    temps_auth::ApprovalGate::new(
        Arc::new(LetsThrough),
        Arc::new(temps_core::NoChangeApprovals),
        Arc::new(temps_core::NoopAuditLogger),
    )
}

pub(in crate::handlers) fn admin() -> AuthContext {
    AuthContext::new_persisted_session(
        temps_entities::users::Model {
            id: 3,
            name: "Test admin".into(),
            email: "admin@example.test".into(),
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
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        },
        Role::Admin,
        42,
    )
}

pub(in crate::handlers) fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "198.51.100.7".to_string(),
        user_agent: "compose-security-test".to_string(),
        headers: Default::default(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://temps.example.test".to_string(),
        scheme: "https".to_string(),
        host: "temps.example.test".to_string(),
        is_secure: true,
    }
}

/// A Compose project without a saved policy that accepts one change.
fn saving_db() -> MockDatabase {
    let saved = MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([[BTreeMap::from([
            ("id", Value::from(7)),
            ("preset", Value::from("docker-compose")),
        ])]])
        .append_query_results([Vec::<temps_entities::compose_security_policies::Model>::new()])
        .append_exec_results([saved.clone(), saved])
        .append_query_results([Vec::<
            temps_entities::compose_security_legacy_migrations::Model,
        >::new()])
}

#[tokio::test]
async fn a_changed_policy_is_audited_after_the_console_disconnects() {
    let audit = Arc::new(GatedAudit::default());
    let app = configure_compose_security_routes().with_state(Arc::new(ComposeSecurityAppState {
        compose_security_service: Arc::new(ComposeSecurityService::new(
            Arc::new(saving_db().into_connection()),
            temps_host_policy::LocalHostPolicy::unrestricted(),
        )),
        audit_service: audit.clone(),
        approval_gate: open_gate(),
        project_access_checker: None,
    }));
    let mut request = Request::builder()
        .method("PUT")
        .uri("/projects/7/compose-security")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "policy": {"disabled_checks": ["extends"]},
                "expected_policy": {"disabled_checks": []},
                "acknowledge_risks": true,
            })
            .to_string(),
        ))
        .expect("request");
    request.extensions_mut().insert(metadata());
    request.extensions_mut().insert(admin());

    let mut response = Box::pin(app.oneshot(request));
    tokio::select! {
        response = &mut response => panic!("answered before its record: {response:?}"),
        _ = audit.reached.notified() => {}
    }
    drop(response);
    audit.release.notify_one();

    tokio::time::timeout(std::time::Duration::from_secs(5), audit.wrote.notified())
        .await
        .expect("the record is stored although the console left");
    assert_eq!(
        *audit.stored.lock().expect("not poisoned"),
        ["project.compose_security.updated"]
    );
}
