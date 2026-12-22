// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Verifying the audit log's chain and exporting the log with it (ADR-139).

use super::types::AppState;
use crate::chain::{
    ChainError, ChainProblem, ChainProblemKind, ChainStatus, CopyCheck, CopyReference,
    VerificationPage, VerificationRequest,
};
use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderValue, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use temps_authz::{permission_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::{IntoParams, ToSchema};

/// How long a client should wait when every slot is taken.
const BUSY_RETRY_AFTER_SECS: u32 = 10;

#[derive(Debug, Clone, Deserialize, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
pub struct VerifyAuditChainQuery {
    /// `next_cursor` of the previous page. Leave out to start.
    pub cursor: Option<String>,
    /// Position of an entry in a copy kept elsewhere, to check that this log
    /// still has it. First page only, together with `copy_hash`.
    pub copy_seq: Option<i64>,
    /// `hash` of that entry in the copy.
    pub copy_hash: Option<String>,
}

/// One page of a verification of the audit log.
#[derive(Debug, Serialize, ToSchema)]
pub struct AuditChainVerificationResponse {
    pub status: AuditChainStatus,
    /// Pass as `cursor` to check the next page. `null` when everything was
    /// checked.
    pub next_cursor: Option<String>,
    /// Entries checked on this page, including `entries_expired`.
    pub entries_checked: u64,
    /// Entries whose rows were removed by retention, which is not a problem.
    pub entries_expired: u64,
    /// Problems found on this page.
    pub problem_count: u64,
    /// The first problem found on this page.
    pub first_problem: Option<AuditChainProblemResponse>,
    /// When the chain began.
    pub started_at: Option<DateTime<Utc>>,
    /// Rows written before the chain began. A change to one of them cannot be
    /// detected. Counted on the first page only.
    pub rows_before_chain: Option<i64>,
    /// Rows written and not covered by an entry yet, normally for less than a
    /// second.
    pub pending_rows: i64,
    /// When the oldest of them was written.
    pub oldest_pending_at: Option<DateTime<Utc>>,
    /// Position of the last entry.
    pub head_seq: Option<i64>,
    /// Hash of the last entry. Kept elsewhere, it proves later that nothing up
    /// to here was changed or removed.
    pub head_hash: Option<String>,
    /// Whether this log still has the entry given by `copy_seq`.
    pub copy: Option<AuditChainCopyCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuditChainStatus {
    /// Everything was checked and nothing is wrong.
    Intact,
    /// Something was edited, removed or added outside the audit service.
    Broken,
    /// Nothing is wrong on this page and there are more to check.
    Incomplete,
    /// No row is covered yet.
    NotStarted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuditChainCopyCheck {
    Match,
    Mismatch,
    /// The log ends before that entry, or the entry was removed.
    Missing,
    /// Retention removed that entry. Compare another one.
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuditChainProblemKind {
    RowAltered,
    RowMissing,
    RowUnlinked,
    EntryAltered,
    EntryMissing,
    HeadAltered,
    KeyUnusable,
    CopyMismatch,
    CopyEntryMissing,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AuditChainProblemResponse {
    pub kind: AuditChainProblemKind,
    /// Position in the chain, when the problem has one.
    pub seq: Option<i64>,
    /// ID of the audit row, when it is known.
    pub audit_log_id: Option<i32>,
    #[schema(example = "USER_CREATED")]
    pub operation_type: Option<String>,
    pub audit_date: Option<DateTime<Utc>>,
    pub detail: String,
}

impl From<ChainStatus> for AuditChainStatus {
    fn from(status: ChainStatus) -> Self {
        match status {
            ChainStatus::Intact => Self::Intact,
            ChainStatus::Broken => Self::Broken,
            ChainStatus::Incomplete => Self::Incomplete,
            ChainStatus::NotStarted => Self::NotStarted,
        }
    }
}

impl From<CopyCheck> for AuditChainCopyCheck {
    fn from(check: CopyCheck) -> Self {
        match check {
            CopyCheck::Match => Self::Match,
            CopyCheck::Mismatch => Self::Mismatch,
            CopyCheck::Missing => Self::Missing,
            CopyCheck::Expired => Self::Expired,
        }
    }
}

impl From<ChainProblemKind> for AuditChainProblemKind {
    fn from(kind: ChainProblemKind) -> Self {
        match kind {
            ChainProblemKind::RowAltered => Self::RowAltered,
            ChainProblemKind::RowMissing => Self::RowMissing,
            ChainProblemKind::RowUnlinked => Self::RowUnlinked,
            ChainProblemKind::EntryAltered => Self::EntryAltered,
            ChainProblemKind::EntryMissing => Self::EntryMissing,
            ChainProblemKind::HeadAltered => Self::HeadAltered,
            ChainProblemKind::KeyUnusable => Self::KeyUnusable,
            ChainProblemKind::CopyMismatch => Self::CopyMismatch,
            ChainProblemKind::CopyEntryMissing => Self::CopyEntryMissing,
        }
    }
}

impl From<ChainProblem> for AuditChainProblemResponse {
    fn from(problem: ChainProblem) -> Self {
        Self {
            kind: problem.kind.into(),
            seq: problem.seq,
            audit_log_id: problem.audit_log_id,
            operation_type: problem.operation_type,
            audit_date: problem.audit_date,
            detail: problem.detail,
        }
    }
}

impl From<VerificationPage> for AuditChainVerificationResponse {
    fn from(page: VerificationPage) -> Self {
        let (head_seq, head_hash) = page.head.map(|head| (head.seq, head.hash)).unzip();
        Self {
            status: page.status.into(),
            next_cursor: page.next_cursor,
            entries_checked: page.entries_checked,
            entries_expired: page.entries_expired,
            problem_count: page.problem_count,
            first_problem: page.first_problem.map(Into::into),
            started_at: page.started_at,
            rows_before_chain: page.rows_before_chain,
            pending_rows: page.pending.count,
            oldest_pending_at: page.pending.oldest,
            head_seq,
            head_hash,
            copy: page.copy.map(Into::into),
        }
    }
}

impl From<ChainError> for Problem {
    fn from(error: ChainError) -> Self {
        match &error {
            ChainError::InvalidCursor { .. } => temps_core::error_builder::bad_request()
                .title("Invalid Cursor")
                .detail(error.to_string())
                .build(),
            ChainError::InvalidCopy { .. } => temps_core::error_builder::bad_request()
                .title("Invalid Copy Reference")
                .detail(error.to_string())
                .build(),
            ChainError::Busy { .. } => temps_core::error_builder::too_many_requests()
                .detail(error.to_string())
                .value("retry_after_secs", BUSY_RETRY_AFTER_SECS)
                .build(),
            ChainError::Database { .. }
            | ChainError::StateMissing
            | ChainError::KeyMissing { .. }
            | ChainError::KeyUnusable { .. }
            | ChainError::KeyGeneration { .. }
            | ChainError::SequenceExhausted { .. }
            | ChainError::ExportLine { .. } => {
                error!(error = %error, "audit chain request failed");
                temps_core::error_builder::ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .type_("https://temps.sh/probs/audit-error")
                    .title("Audit Chain Error")
                    .detail("Could not read the audit chain; see the server logs")
                    .build()
            }
        }
    }
}

/// The audit log was exported. It holds every user's actions, addresses and
/// emails, so taking a copy is itself recorded.
#[derive(Debug, Clone, Serialize)]
struct AuditLogExportedAudit {
    context: AuditContext,
}

impl AuditOperation for AuditLogExportedAudit {
    fn operation_type(&self) -> String {
        "AUDIT_LOG_EXPORTED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        Some(self.context.user_id)
    }

    fn ip_address(&self) -> Option<String> {
        self.context.ip_address.clone()
    }

    fn user_agent(&self) -> &str {
        &self.context.user_agent
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// Check that audit log rows were not edited, removed or added
///
/// Checks one bounded page. While `next_cursor` is not `null`, call again with
/// it; the log is intact only if every page is.
#[utoipa::path(
    tag = "Audit Logs",
    get,
    path = "/audit/chain/verify",
    params(VerifyAuditChainQuery),
    responses(
        (status = 200, description = "Result of this page", body = AuditChainVerificationResponse),
        (status = 400, description = "Invalid cursor or copy reference"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 429, description = "Too many verifications are running"),
        (status = 500, description = "Internal server error")
    ),
    security(("api_key" = []))
)]
pub(super) async fn verify_audit_chain(
    State(app_state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<VerifyAuditChainQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, AuditRead);
    let copy = match (query.copy_seq, query.copy_hash) {
        (Some(seq), Some(hash)) => Some(CopyReference { seq, hash }),
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            return Err(ChainError::InvalidCopy {
                reason: "copy_seq and copy_hash go together".to_string(),
            }
            .into())
        }
    };
    let page = app_state
        .chain_service
        .verify(VerificationRequest {
            cursor: query.cursor,
            copy,
        })
        .await?;
    Ok(Json(AuditChainVerificationResponse::from(page)))
}

/// Export the whole audit log with its chain, as JSON Lines
///
/// The last line is a `trailer`. A file without one was cut short. Kept
/// elsewhere, the file shows later whether this log was changed or truncated.
#[utoipa::path(
    tag = "Audit Logs",
    get,
    path = "/audit/logs/export",
    responses(
        (status = 200, description = "The audit log, one JSON object per line", body = String, content_type = "application/x-ndjson"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 429, description = "Too many exports are running"),
        (status = 500, description = "Internal server error")
    ),
    security(("api_key" = []))
)]
pub(super) async fn export_audit_logs(
    State(app_state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, AuditRead);
    let lines = app_state.chain_service.clone().export().await?;
    let audit = AuditLogExportedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
    };
    if let Err(error) = app_state.audit_service.create_audit_log_typed(&audit).await {
        error!(error = %error, "failed to record that the audit log was exported");
    }

    let disposition = format!(
        "attachment; filename=\"audit-log-{}.jsonl\"",
        Utc::now().format("%Y%m%dT%H%M%SZ")
    );
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-ndjson"),
        ),
        (
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&disposition)
                .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
        ),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
    ];
    // The status is already sent when a later batch fails. The connection is
    // cut then, and the missing trailer marks the file as incomplete.
    let body = Body::from_stream(lines.map_err(|error| {
        error!(error = %error, "audit log export ended early");
        std::io::Error::other("the audit log export ended early")
    }));
    Ok((headers, body))
}

#[cfg(test)]
mod tests {
    use super::super::handlers::configure_routes;
    use super::*;
    use crate::chain::ChainService;
    use crate::services::AuditService;
    use axum::http::Request;
    use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, MockDatabase};
    use temps_authz::context::AuthContext;
    use temps_authz::permissions::{Permission, Role};
    use temps_core::EncryptionService;
    use temps_geo::{GeoIpService, IpAddressService, MockGeoIpService};
    use tower::ServiceExt;

    fn app(db: Arc<DatabaseConnection>) -> axum::Router {
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let chain_service = Arc::new(ChainService::new(
            db.clone(),
            Arc::new(EncryptionService::new_from_password("fixture")),
        ));
        let audit_service = Arc::new(
            AuditService::new(db.clone(), Arc::new(IpAddressService::new(db, geoip)))
                .with_chain_signal(chain_service.written_signal()),
        );
        configure_routes().with_state(Arc::new(AppState {
            audit_service,
            chain_service,
        }))
    }

    fn mock_app() -> axum::Router {
        app(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ))
    }

    fn admin() -> AuthContext {
        AuthContext::new_session(super::super::handlers::tests::test_user(), Role::Admin)
    }

    async fn get(
        app: &axum::Router,
        uri: &str,
        auth: Option<AuthContext>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        request.extensions_mut().insert(RequestMetadata {
            ip_address: "203.0.113.9".to_string(),
            user_agent: "fixture".to_string(),
            headers: Default::default(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://console.example.com".to_string(),
            scheme: "https".to_string(),
            host: "console.example.com".to_string(),
            is_secure: true,
        });
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    const PATHS: [&str; 2] = ["/audit/chain/verify", "/audit/logs/export"];

    #[tokio::test]
    async fn chain_endpoints_need_authentication_and_audit_read() {
        for path in PATHS {
            let (status, ..) = get(&mock_app(), path, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            for role in [Role::User, Role::Reader] {
                let auth = AuthContext::new_session(
                    super::super::handlers::tests::test_user(),
                    role.clone(),
                );
                let (status, ..) = get(&mock_app(), path, Some(auth)).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path} for {role:?}");
            }
            let other_key = AuthContext::new_api_key(
                super::super::handlers::tests::test_user(),
                None,
                Some(vec![Permission::ProjectsRead]),
                "projects-only".to_string(),
                1,
            );
            let (status, ..) = get(&mock_app(), path, Some(other_key)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
    }

    /// The database's words stay in the server log.
    #[tokio::test]
    async fn a_database_failure_is_a_problem_without_its_details() {
        for path in PATHS {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors(
                    (0..4).map(|_| sea_orm::DbErr::Custom("private detail".to_string())),
                )
                .into_connection();
            let (status, _, body) = get(&app(Arc::new(db)), path, Some(admin())).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
            assert!(body.contains("Audit Chain Error"), "{body}");
            assert!(!body.contains("private detail"), "{body}");
        }
    }

    #[tokio::test]
    async fn invalid_queries_are_bad_requests() {
        for query in [
            "cursor=nonsense",
            "copy_seq=1",
            "copy_hash=00",
            "copy_seq=1&copy_hash=00",
        ] {
            let uri = format!("/audit/chain/verify?{query}");
            let (status, _, body) = get(&mock_app(), &uri, Some(admin())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        }
        let problem = Problem::from(ChainError::Busy {
            activity: "exports",
            limit: 2,
        });
        assert_eq!(problem.status_code, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn an_administrator_verifies_and_exports_the_log() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping audit chain endpoints: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "INSERT INTO users(id,name,email) VALUES(1,'Test User','test@example.com'); \
             INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
             VALUES('fixture','FIXTURE','{}',now(),now())",
        )
        .await
        .unwrap();
        let app = app(db.clone());

        let (status, headers, body) = get(&app, "/audit/logs/export", Some(admin())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/x-ndjson");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        let disposition = headers[header::CONTENT_DISPOSITION].to_str().unwrap();
        assert!(disposition.starts_with("attachment; filename=\"audit-log-"));
        let last: serde_json::Value =
            serde_json::from_str(body.lines().next_back().unwrap()).unwrap();
        assert_eq!(last["type"], "trailer");
        assert_eq!(last["head_seq"], 1);
        // Taking a copy is itself recorded.
        let recorded = db
            .query_one(sea_orm::Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT user_id FROM audit_logs WHERE operation_type = 'AUDIT_LOG_EXPORTED'",
            ))
            .await
            .unwrap()
            .expect("the export was not recorded");
        assert_eq!(recorded.try_get::<i32>("", "user_id").unwrap(), 1);

        let uri = format!(
            "/audit/chain/verify?copy_seq=1&copy_hash={}",
            last["head_hash"].as_str().unwrap()
        );
        let (status, _, body) = get(&app, &uri, Some(admin())).await;
        assert_eq!(status, StatusCode::OK);
        let page: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(page["status"], "intact");
        assert_eq!(page["copy"], "match");
        assert_eq!(page["pending_rows"], 1);
        assert_eq!(page["rows_before_chain"], 0);
        assert_eq!(page["head_hash"], last["head_hash"]);

        db.execute_unprepared("UPDATE audit_logs SET data = '[]' WHERE operation_type = 'FIXTURE'")
            .await
            .unwrap();
        let (_, _, body) = get(&app, "/audit/chain/verify", Some(admin())).await;
        let page: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(page["status"], "broken");
        assert_eq!(page["first_problem"]["kind"], "row_altered");
        assert_eq!(page["first_problem"]["operation_type"], "FIXTURE");
        drop(app);
        drop(db);
        test.cleanup().await;
    }
}
