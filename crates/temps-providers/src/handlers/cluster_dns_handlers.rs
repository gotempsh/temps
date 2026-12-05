// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a service's container can resolve overlay addresses.
//!
//! ```text
//! GET /external-services/{id}/cluster-dns
//! ```
//!
//! Read-only: it inspects the container and changes nothing. A container
//! that cannot use cluster DNS is reported with the reason and what to do;
//! the operator decides when to recreate it.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use temps_auth::{permission_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use utoipa::OpenApi;

use super::handlers::external_service_problem;
use crate::handlers::types::AppState;
use crate::services::{ClusterDnsAction, ClusterDnsReadiness, ServiceClusterDnsStatus};

/// Whether a service's container can use cluster DNS
///
/// Reports whether the service's container resolves overlay addresses
/// (`*.temps.local`), which its backups use to reach an object store on
/// another node. A container created before cluster DNS was enabled on its
/// node keeps Docker's embedded DNS until it is recreated; a restart does
/// not change it. Read from `docker inspect`; nothing is changed.
#[utoipa::path(
    tag = "External Services",
    get,
    path = "/external-services/{id}/cluster-dns",
    params(("id" = i32, Path, description = "External service ID")),
    responses(
        (status = 200, description = "Whether the container resolves overlay addresses, and if not why and what to do", body = ServiceClusterDnsStatus),
        (status = 401, description = "Unauthorized", body = temps_core::problemdetails::ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = temps_core::problemdetails::ProblemDetails),
        (status = 404, description = "Service not found", body = temps_core::problemdetails::ProblemDetails),
        (status = 500, description = "The service or the settings could not be read", body = temps_core::problemdetails::ProblemDetails)
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_service_cluster_dns(
    RequireAuth(auth): RequireAuth,
    State(app_state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    super::metrics_handlers::assert_service_owned_by_caller(id, &auth, &app_state).await?;
    let status = app_state
        .external_service_manager
        .service_cluster_dns_status(id)
        .await
        .map_err(|error| {
            external_service_problem(
                &error,
                format!(
                    "Failed to read whether service {id}'s container can use cluster DNS: {error}"
                ),
            )
        })?;
    Ok(Json(status))
}

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/external-services/{id}/cluster-dns",
        get(get_service_cluster_dns),
    )
}

#[derive(OpenApi)]
#[openapi(
    paths(get_service_cluster_dns),
    components(schemas(ServiceClusterDnsStatus, ClusterDnsReadiness, ClusterDnsAction))
)]
pub struct ClusterDnsApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_auth::AuthContext;
    use temps_entities::{external_services, project_services, settings};
    use tower::ServiceExt;

    fn auth(role: temps_auth::Role) -> AuthContext {
        let now = chrono::Utc::now();
        let user = temps_entities::users::Model {
            id: 42,
            name: "Database Operator".to_string(),
            email: "operator@example.test".to_string(),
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
        };
        AuthContext::new_session(user, role)
    }

    fn service() -> external_services::Model {
        let mut model = crate::externalsvc::test_utils::create_mock_external_service(
            "orders".to_string(),
            "postgres",
            "18",
        );
        model.id = 7;
        model
    }

    fn state(db: MockDatabase) -> Arc<AppState> {
        let db = Arc::new(db.into_connection());
        let docker = Arc::new(temps_core::DockerHandle::disabled(
            "control-plane",
            "cluster DNS handler test",
        ));
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "cluster-dns-handler-test",
        ));
        let manager = Arc::new(crate::services::ExternalServiceManager::new_with_handle(
            db.clone(),
            encryption,
            docker,
            true,
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        ));
        Arc::new(AppState {
            external_service_manager: manager.clone(),
            data_import_service: crate::handlers::types::test_support::data_import_service(
                manager.clone(),
                db.clone(),
            ),
            sensitive_action_authorizer:
                crate::handlers::types::test_support::allow_sensitive_actions(),
            audit_service: Arc::new(temps_core::audit::NoopAuditLogger),
            query_service: Arc::new(crate::QueryService::new(manager)),
            health_monitor: None,
            metrics_store: None,
            worker_metrics_status: None,
            db: db.clone(),
            api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
            config_service: None,
            telemetry: Arc::new(temps_core::NoopTelemetryReporter),
            project_access_checker: None,
            application_network_reconciler: None,
            notification_service: Arc::new(crate::handlers::types::StaticNotificationService {
                destinations: Some(0),
            }),
        })
    }

    async fn body_json(
        result: Result<impl IntoResponse, Problem>,
    ) -> (StatusCode, serde_json::Value) {
        let response = match result {
            Ok(response) => response.into_response(),
            Err(problem) => problem.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body is readable");
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn the_route_requires_authentication() {
        let app =
            configure_routes().with_state(state(MockDatabase::new(DatabaseBackend::Postgres)));
        let request = axum::http::Request::builder()
            .method("GET")
            .uri("/external-services/7/cluster-dns")
            .body(Body::empty())
            .expect("request builds");
        let response = app.oneshot(request).await.expect("router answers");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_role_without_service_read_is_refused_before_any_lookup() {
        // No query results: a database access would be a 500.
        let (status, body) = body_json(
            get_service_cluster_dns(
                RequireAuth(auth(temps_auth::Role::MetricsIngest)),
                State(state(MockDatabase::new(DatabaseBackend::Postgres))),
                Path(7),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body["detail"].is_string(), "Problem Details body: {body}");
    }

    #[tokio::test]
    async fn with_cluster_dns_off_the_status_says_so_without_inspecting() {
        let svc = service();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // The ownership check: the service and its project links.
            .append_query_results([vec![svc.clone()]])
            .append_query_results([Vec::<project_services::Model>::new()])
            // The manager's own lookup, then the settings (none stored).
            .append_query_results([vec![svc]])
            .append_query_results([Vec::<settings::Model>::new()]);
        let (status, body) = body_json(
            get_service_cluster_dns(
                RequireAuth(auth(temps_auth::Role::Admin)),
                State(state(db)),
                Path(7),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["service_id"], 7);
        assert_eq!(body["service_name"], "orders");
        assert_eq!(body["node_id"], serde_json::Value::Null);
        assert_eq!(body["node_name"], "the control plane");
        assert_eq!(body["cluster_dns_enabled"], false);
        assert_eq!(body["cluster_dns_ready"], false);
        assert_eq!(body["state"], "disabled");
        assert_eq!(body["action"], serde_json::Value::Null);
        assert!(body["reason"].is_string());
        assert!(body["checked_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')));
    }

    #[tokio::test]
    async fn a_missing_service_is_a_404_problem() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<external_services::Model>::new()])
            .append_query_results([Vec::<project_services::Model>::new()])
            .append_query_results([Vec::<external_services::Model>::new()]);
        let (status, body) = body_json(
            get_service_cluster_dns(
                RequireAuth(auth(temps_auth::Role::Admin)),
                State(state(db)),
                Path(7),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body["detail"].is_string(), "Problem Details body: {body}");
    }

    #[test]
    fn the_typed_backup_refusal_is_a_409_naming_the_service_and_node() {
        let error = crate::services::ExternalServiceError::ClusterDnsUnavailable {
            service_id: 7,
            name: "orders".to_string(),
            endpoint: "http://archive.temps.local:9000".to_string(),
            reason: "Service orders on node worker-b was created before cluster DNS was enabled \
                     there"
                .to_string(),
        };
        let problem = external_service_problem(&error, "unused".to_string());
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let detail = serde_json::to_string(&problem.body).expect("problem serializes");
        assert!(detail.contains("Service 7 ('orders')"), "{detail}");
        assert!(detail.contains("on node worker-b"), "{detail}");
        assert!(
            detail.contains("http://archive.temps.local:9000"),
            "{detail}"
        );
    }
}
