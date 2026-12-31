// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::types::AppState;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use std::sync::Arc;
use temps_authz::permission_guard;
use temps_authz::RequireAuth;
use tracing::error;
use utoipa::OpenApi;

use super::chain::{
    export_audit_logs, verify_audit_chain, AuditChainProblemKind, AuditChainProblemResponse,
    AuditChainStatus, AuditChainVerificationResponse,
};
use super::types::{AuditLogIpInfo, AuditLogResponse, AuditLogUserInfo, ListAuditLogsQuery};

#[derive(OpenApi)]
#[openapi(
    paths(
        list_audit_logs,
        get_audit_log,
        super::chain::verify_audit_chain,
        super::chain::export_audit_logs
    ),
    components(schemas(
        AuditLogResponse,
        ListAuditLogsQuery,
        AuditLogUserInfo,
        AuditLogIpInfo,
        AuditChainVerificationResponse,
        AuditChainStatus,
        AuditChainProblemKind,
        AuditChainProblemResponse
    )),
    info(
        title = "Audit API",
        description = "API endpoints for managing and retrieving audit logs. \
        Provides detailed tracking of system events, user actions, and security-relevant operations.",
        version = "1.0.0"
    )
)]
pub struct AuditApiDoc;

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/audit/logs", get(list_audit_logs))
        .route("/audit/logs/export", get(export_audit_logs))
        .route("/audit/logs/{id}", get(get_audit_log))
        .route("/audit/chain/verify", get(verify_audit_chain))
}

/// Most audit logs one request returns.
const MAX_AUDIT_LOG_LIMIT: i32 = 100;

/// List audit logs with optional filtering
#[utoipa::path(
    tag = "Audit Logs",
    get,
    path = "/audit/logs",
    params(ListAuditLogsQuery),
    responses(
        (status = 200, description = "List of audit logs", body = Vec<AuditLogResponse>),
        (status = 400, description = "limit is above the maximum of 100"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("api_key" = []))
)]
async fn list_audit_logs(
    State(app_state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<ListAuditLogsQuery>,
) -> Result<impl IntoResponse, temps_core::problemdetails::Problem> {
    permission_guard!(auth, AuditRead);
    // Refused rather than capped: this returns a bare array, so a client paging by
    // the limit it asked for would skip records and never know.
    if let Some(limit) = query.limit.filter(|limit| *limit > MAX_AUDIT_LOG_LIMIT) {
        return Err(temps_core::error_builder::bad_request()
            .title("Invalid Audit Log Limit")
            .detail(format!(
                "limit must be at most {MAX_AUDIT_LOG_LIMIT}, got {limit}; page with offset"
            ))
            .build());
    }
    let from_date = query.from.map(Into::into);
    let to_date = query.to.map(Into::into);

    let logs = app_state
        .audit_service
        .filter_audit_logs(crate::services::AuditLogFilter {
            action: query.operation_type.as_deref(),
            resource_id: query.resource_id.as_deref(),
            user_id: query.user_id,
            from: from_date,
            to: to_date,
            limit: query.limit.unwrap_or(20),
            offset: query.offset.unwrap_or(0),
        })
        .await?;
    let responses: Vec<AuditLogResponse> = logs.into_iter().map(Into::into).collect();
    Ok(Json(responses))
}

impl From<crate::services::AuditQueryError> for temps_core::problemdetails::Problem {
    fn from(error: crate::services::AuditQueryError) -> Self {
        match error {
            error @ crate::services::AuditQueryError::Read { .. } => {
                error!(error = %error, "Failed to list audit logs");
                temps_core::error_builder::ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .type_("https://temps.sh/probs/audit-error")
                    .title("Audit Log Error")
                    .detail("Could not list audit logs; see the server logs")
                    .build()
            }
        }
    }
}

/// Get a specific audit log entry by ID
#[utoipa::path(
    tag = "Audit Logs",
    get,
    path = "/audit/logs/{id}",
    responses(
        (status = 200, description = "Audit log details", body = AuditLogResponse),
        (status = 404, description = "Audit log not found"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error")
    ),
    security(("api_key" = []))
)]
async fn get_audit_log(
    State(app_state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, temps_core::problemdetails::Problem> {
    permission_guard!(auth, AuditRead);
    match app_state.audit_service.get_log_by_id(id).await {
        Ok(Some(log_details)) => Ok(Json(AuditLogResponse::from(log_details))),
        Ok(None) => Err(
            temps_core::error_builder::ErrorBuilder::new(StatusCode::NOT_FOUND)
                .type_("https://temps.sh/probs/not-found")
                .title("Audit Log Not Found")
                .detail("Audit log not found")
                .build(),
        ),
        Err(e) => {
            error!("Failed to get audit log: {}", e);
            Err(
                temps_core::error_builder::ErrorBuilder::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .type_("https://temps.sh/probs/audit-error")
                    .title("Audit Log Error")
                    .detail(format!("Failed to get audit log: {}", e))
                    .build(),
            )
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{get_audit_log, list_audit_logs};
    use crate::handlers::types::{AppState, ListAuditLogsQuery};
    use crate::services::AuditService;
    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Arc;
    use temps_authz::context::AuthContext;
    use temps_authz::permissions::{Permission, Role};
    use temps_authz::RequireAuth;
    use temps_entities::users;
    use temps_geo::{GeoIpService, IpAddressService, MockGeoIpService};

    /// A path without its leading slash isn't a path a client can call.
    #[test]
    fn every_documented_path_starts_with_a_slash() {
        use utoipa::OpenApi;
        let spec = super::AuditApiDoc::openapi();
        assert!(!spec.paths.paths.is_empty());
        for path in spec.paths.paths.keys() {
            assert!(path.starts_with('/'), "{path}");
        }
    }

    pub(crate) fn test_user() -> users::Model {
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

    fn app_state() -> Arc<AppState> {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let audit_service = Arc::new(AuditService::new(db.clone(), ip_service));
        state(db, audit_service)
    }

    fn state(
        db: Arc<sea_orm::DatabaseConnection>,
        audit_service: Arc<AuditService>,
    ) -> Arc<AppState> {
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password("fixture"));
        Arc::new(AppState {
            audit_service,
            chain_service: Arc::new(crate::chain::ChainService::new(db, encryption)),
        })
    }

    fn empty_query() -> ListAuditLogsQuery {
        ListAuditLogsQuery {
            operation_type: None,
            resource_id: None,
            user_id: None,
            from: None,
            to: None,
            limit: None,
            offset: None,
        }
    }

    /// Returns the Problem status if the handler rejected the request, or `None`
    /// if it passed the `AuditRead` guard (and proceeded to the service).
    async fn list_rejection_status(auth: AuthContext) -> Option<StatusCode> {
        list_audit_logs(State(app_state()), RequireAuth(auth), Query(empty_query()))
            .await
            .err()
            .map(|p| p.status_code)
    }

    async fn get_rejection_status(auth: AuthContext) -> Option<StatusCode> {
        get_audit_log(State(app_state()), RequireAuth(auth), Path(1))
            .await
            .err()
            .map(|p| p.status_code)
    }

    #[tokio::test]
    async fn resource_filter_returns_an_empty_success_and_contextual_problem() {
        use axum::response::IntoResponse;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([
                    // Vault audit attribution is complete.
                    vec![std::collections::BTreeMap::from([(
                        "ready".to_owned(),
                        sea_orm::Value::Bool(Some(true)),
                    )])],
                    Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
                ])
                .into_connection(),
        );
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let service = Arc::new(AuditService::new(
            db.clone(),
            Arc::new(IpAddressService::new(db.clone(), geoip)),
        ));
        let query = ListAuditLogsQuery {
            resource_id: Some("vault_fixture".into()),
            ..empty_query()
        };
        let response = list_audit_logs(
            State(state(db, service)),
            RequireAuth(AuthContext::new_session(test_user(), Role::Admin)),
            Query(query.clone()),
        )
        .await
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), b"[]");
        let problem = list_audit_logs(
            State(app_state()),
            RequireAuth(AuthContext::new_session(test_user(), Role::Admin)),
            Query(query),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(serde_json::to_string(&problem.body)
            .unwrap()
            .contains("Could not list audit logs; see the server logs"));
        assert!(!serde_json::to_string(&problem.body)
            .unwrap()
            .contains("vault_fixture"));
    }

    /// A command run on the server host has no user: the API lists and returns
    /// its record with `user` and `user_id` null and the actor in `data`.
    #[tokio::test]
    async fn a_host_command_record_is_served_without_a_user() {
        use axum::response::IntoResponse;
        use sea_orm::{ActiveModelTrait, Set};
        let test = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(test) => test,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = test.connection_arc();
        let actor = temps_core::host_actor::HostCommandActor::new("temps reset-admin-password");
        let now = chrono::Utc::now();
        let row = temps_entities::audit_logs::ActiveModel {
            user_id: Set(None),
            operation_type: Set("ADMIN_PASSWORD_RESET".to_string()),
            user_agent: Set(temps_core::host_actor::HOST_COMMAND_USER_AGENT.to_string()),
            ip_address_id: Set(None),
            audit_date: Set(now),
            created_at: Set(now),
            data: Set(serde_json::json!({ "actor": actor, "username": "Ada" }).to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();

        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
        let audit_service = Arc::new(AuditService::new(db.clone(), ip_service));
        let state = state(db, audit_service);
        let admin = || RequireAuth(AuthContext::new_session(test_user(), Role::Admin));
        let listed = list_audit_logs(State(state.clone()), admin(), Query(empty_query()))
            .await
            .unwrap()
            .into_response();
        let single = get_audit_log(State(state), admin(), Path(row.id))
            .await
            .unwrap()
            .into_response();
        for (response, list) in [(listed, true), (single, false)] {
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let record = if list { &body[0] } else { &body };
            assert_eq!(record["id"], row.id);
            assert!(record["user_id"].is_null(), "{record}");
            assert!(record["user"].is_null(), "{record}");
            assert!(record["ip_address"].is_null(), "{record}");
            assert_eq!(
                record["data"]["actor"],
                serde_json::json!({
                    "kind": "host_command",
                    "command": "temps reset-admin-password",
                })
            );
        }
    }

    /// The response is a bare array, so a capped limit would look like the end of
    /// the data, or make a client paging by its own limit skip records.
    #[tokio::test]
    async fn a_limit_above_the_maximum_is_refused_rather_than_capped() {
        let query = ListAuditLogsQuery {
            limit: Some(200),
            ..empty_query()
        };
        let problem = list_audit_logs(
            State(app_state()),
            RequireAuth(AuthContext::new_session(test_user(), Role::Admin)),
            Query(query),
        )
        .await
        .err()
        .expect("refused");
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        let body = serde_json::to_string(&problem.body).unwrap();
        assert!(body.contains("200"), "{body}");
        assert!(body.contains("100"), "{body}");
    }

    #[tokio::test]
    async fn audit_endpoints_forbidden_for_low_privilege_roles() {
        for role in [Role::User, Role::Reader] {
            assert_eq!(
                list_rejection_status(AuthContext::new_session(test_user(), role.clone())).await,
                Some(StatusCode::FORBIDDEN),
                "list_audit_logs must return 403 for {role:?}"
            );
            assert_eq!(
                get_rejection_status(AuthContext::new_session(test_user(), role.clone())).await,
                Some(StatusCode::FORBIDDEN),
                "get_audit_log must return 403 for {role:?}"
            );
        }
    }

    #[tokio::test]
    async fn audit_endpoints_pass_guard_for_administration_roles_and_scoped_key() {
        // Administration roles, plus a custom API key explicitly carrying
        // `audit:read`, must pass the permission guard. They then reach the
        // service (which fails on the empty mock DB) -- the point is only that
        // they are NOT rejected with 403.
        let principals: Vec<Box<dyn Fn() -> AuthContext>> = vec![
            Box::new(|| AuthContext::new_session(test_user(), Role::Admin)),
            Box::new(|| AuthContext::new_session(test_user(), Role::PlatformAdmin)),
            Box::new(|| {
                AuthContext::new_api_key(
                    test_user(),
                    None,
                    Some(vec![Permission::AuditRead]),
                    "audit-scoped-key".to_string(),
                    1,
                )
            }),
        ];

        for make_auth in principals {
            assert_ne!(
                list_rejection_status(make_auth()).await,
                Some(StatusCode::FORBIDDEN),
                "list_audit_logs must not 403 an audit:read principal"
            );
            assert_ne!(
                get_rejection_status(make_auth()).await,
                Some(StatusCode::FORBIDDEN),
                "get_audit_log must not 403 an audit:read principal"
            );
        }
    }
}
