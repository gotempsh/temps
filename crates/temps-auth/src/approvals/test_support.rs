// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Doubles shared by the approval gate and handler tests.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use temps_core::{
    AuditLogger, ChangeApprovalError, ChangeApprovals, ChangeRequestTicket, NewChangeRequest,
    RequestMetadata, SensitiveAction, SensitiveActionAuthorizationError, SensitiveActionAuthorizer,
    SensitiveActionDecision, SensitiveActionPrincipal,
};
use temps_entities::users;

use crate::context::AuthContext;
use crate::permissions::Role;

pub(crate) fn user(id: i32, mfa_enabled: bool) -> users::Model {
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

/// A browser session the server holds a row for.
pub(crate) fn session_of(user_id: i32, role: Role) -> AuthContext {
    AuthContext::new_persisted_session(user(user_id, true), role, 100 + user_id)
}

pub(crate) fn metadata() -> RequestMetadata {
    RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "temps-auth-test".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://temps.test".to_string(),
        scheme: "http".to_string(),
        host: "temps.test".to_string(),
        is_secure: false,
    }
}

/// An authorizer that answers what it was last told to, and remembers what
/// it was asked.
pub(crate) struct ScriptedAuthorizer {
    decision: Mutex<Result<SensitiveActionDecision, String>>,
    asked: Mutex<Vec<(String, SensitiveActionPrincipal)>>,
}

impl ScriptedAuthorizer {
    pub(crate) fn new(decision: SensitiveActionDecision) -> Arc<Self> {
        Arc::new(Self {
            decision: Mutex::new(Ok(decision)),
            asked: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn failing(reason: &str) -> Arc<Self> {
        Arc::new(Self {
            decision: Mutex::new(Err(reason.to_string())),
            asked: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn asked(&self) -> Vec<(String, SensitiveActionPrincipal)> {
        self.asked.lock().expect("authorizer lock").clone()
    }
}

#[async_trait]
impl SensitiveActionAuthorizer for ScriptedAuthorizer {
    async fn authorize(
        &self,
        action: &SensitiveAction,
        principal: &SensitiveActionPrincipal,
    ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
        self.asked
            .lock()
            .expect("authorizer lock")
            .push((action.as_str().to_string(), principal.clone()));
        self.decision
            .lock()
            .expect("authorizer lock")
            .clone()
            .map_err(|reason| SensitiveActionAuthorizationError {
                action: action.as_str(),
                reason,
            })
    }
}

/// Builds the error a failing [`MemoryApprovals`] answers with.
type FailWith = fn(&'static str) -> ChangeApprovalError;

/// Approval requests kept in memory, in the order they were asked for.
#[derive(Default)]
pub(crate) struct MemoryApprovals {
    recorded: Mutex<Vec<NewChangeRequest>>,
    fail_with: Mutex<Option<FailWith>>,
}

impl MemoryApprovals {
    pub(crate) fn failing(error: FailWith) -> Arc<Self> {
        Arc::new(Self {
            recorded: Mutex::new(Vec::new()),
            fail_with: Mutex::new(Some(error)),
        })
    }

    pub(crate) fn recorded(&self) -> Vec<NewChangeRequest> {
        self.recorded.lock().expect("approvals lock").clone()
    }
}

#[async_trait]
impl ChangeApprovals for MemoryApprovals {
    async fn request_approval(
        &self,
        request: NewChangeRequest,
    ) -> Result<ChangeRequestTicket, ChangeApprovalError> {
        if let Some(error) = *self.fail_with.lock().expect("approvals lock") {
            return Err(error(request.action));
        }
        let mut recorded = self.recorded.lock().expect("approvals lock");
        recorded.push(request.clone());
        Ok(ChangeRequestTicket {
            id: recorded.len() as i32,
            action: request.action.to_string(),
            summary: request.summary,
            expires_at: Utc::now() + Duration::hours(24),
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RecordedAudit {
    pub operation_type: String,
    pub user_id: Option<i32>,
    pub data: serde_json::Value,
}

#[derive(Default)]
pub(crate) struct RecordingAudit {
    events: Mutex<Vec<RecordedAudit>>,
}

impl RecordingAudit {
    pub(crate) fn events(&self) -> Vec<RecordedAudit> {
        self.events.lock().expect("audit lock").clone()
    }
}

#[async_trait]
impl AuditLogger for RecordingAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::audit::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        let data = serde_json::from_str(&operation.serialize()?)
            .expect("audit operation serializes to valid JSON");
        self.events.lock().expect("audit lock").push(RecordedAudit {
            operation_type: operation.operation_type(),
            user_id: operation.user_id(),
            data,
        });
        Ok(())
    }
}

/// Auth routes over a mock database, behind an approval gate that answers
/// `decision` and keeps what it holds in memory.
pub(crate) struct GatedRoutes {
    router: axum::Router,
    db: Arc<sea_orm::DatabaseConnection>,
    pub(crate) held: Arc<MemoryApprovals>,
    pub(crate) authorizer: Arc<ScriptedAuthorizer>,
    pub(crate) audit: Arc<RecordingAudit>,
}

impl GatedRoutes {
    pub(crate) fn new(
        routes: axum::Router<Arc<crate::state::AuthState>>,
        db: sea_orm::MockDatabase,
        decision: SensitiveActionDecision,
    ) -> Self {
        let db = Arc::new(db.into_connection());
        let held = Arc::new(MemoryApprovals::default());
        let authorizer = ScriptedAuthorizer::new(decision);
        let audit = Arc::new(RecordingAudit::default());
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "gated-routes-test",
        ));
        let state = crate::state::AuthState::new(
            db.clone(),
            audit.clone(),
            encryption.clone(),
            Arc::new(temps_core::CookieCrypto::from_bytes(&[9; 32])),
            crate::http_test_support::notifications(),
            Arc::new(temps_core::telemetry::NoopTelemetryReporter),
            crate::http_test_support::oidc_service(db.clone(), encryption),
        )
        .with_approval_gate(crate::ApprovalGate::new(
            authorizer.clone(),
            held.clone(),
            audit.clone(),
        ));
        Self {
            router: routes
                .with_state(Arc::new(state))
                .layer(axum::middleware::from_fn(
                    crate::http_test_support::insert_request_metadata,
                )),
            db,
            held,
            authorizer,
            audit,
        }
    }

    /// Send one request as `auth`, as the replay of `approved` when given.
    pub(crate) async fn send(
        &self,
        method: &str,
        uri: &str,
        auth: AuthContext,
        approved: Option<temps_core::ApprovedChange>,
        body: Option<serde_json::Value>,
    ) -> axum::response::Response {
        use tower::ServiceExt as _;
        let mut request = axum::http::Request::builder().method(method).uri(uri);
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let mut request = request
            .body(body.map_or_else(axum::body::Body::empty, |body| {
                axum::body::Body::from(body.to_string())
            }))
            .expect("a valid request");
        request.extensions_mut().insert(auth);
        if let Some(approved) = approved {
            request.extensions_mut().insert(approved);
        }
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers")
    }

    /// Every statement run so far, as text.
    pub(crate) fn statements(self) -> String {
        drop(self.router);
        Arc::try_unwrap(self.db)
            .expect("the router held the only other handle")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| format!("{} -- {:?}", statement.sql, statement.values))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The status and JSON body of `response`.
pub(crate) async fn read_json(
    response: axum::response::Response,
) -> (axum::http::StatusCode, serde_json::Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}
