// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a backup request answers when the service's worker does not let its
//! backup tools be checked.

use super::*;
use crate::handlers::test_support::{test_state, RecordingAuditLogger};
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{DatabaseBackend, MockDatabase};
use tower::ServiceExt;

/// A worker that turned the tool check down answers a backup request with
/// the refusal itself, naming the service, never a 500.
#[test]
fn a_refused_worker_check_keeps_its_status() {
    use temps_providers::ExternalServiceError as E;
    let denied = || E::HostPolicyDenied {
        source: temps_host_policy::HostPolicyDenied {
            capability: temps_host_policy::HostCapability::ContainerExec,
            node: "worker-3".to_string(),
        },
    };
    let outdated = || E::ServiceOperationUnsupported {
        node: "worker-3".to_string(),
        operation: "check_backup_tools",
    };
    for (source, status) in [
        (denied as fn() -> E, StatusCode::FORBIDDEN),
        (outdated, StatusCode::CONFLICT),
    ] {
        let engine = Problem::from(ResolveEngineError::WorkerCheckFailed {
            service_id: 7,
            service_type: "postgres".to_string(),
            node_id: 3,
            engine: "postgres_walg",
            source: Box::new(source()),
        });
        let check = Problem::from(BackupError::ServiceOperationRefused {
            service_id: 7,
            source: Box::new(source()),
        });
        for problem in [engine, check] {
            assert_eq!(problem.status_code, status);
            assert_eq!(problem.body["service_id"], 7);
            let detail = problem.body["detail"].as_str().unwrap_or_default();
            assert!(detail.contains("worker-3"), "{detail}");
        }
    }
}

/// A worker that gave no answer is a "try again", without the address its
/// error names: which kind of backup to take is still unknown.
#[test]
fn an_unanswered_worker_check_asks_for_a_retry_without_the_agents_address() {
    let problem = Problem::from(ResolveEngineError::WorkerCheckFailed {
        service_id: 7,
        service_type: "postgres".to_string(),
        node_id: 3,
        engine: "postgres_walg",
        source: Box::new(temps_providers::ExternalServiceError::InternalError {
            reason: "Could not reach http://10.0.0.9:3100".to_string(),
        }),
    });
    assert_eq!(problem.status_code, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem.body["service_id"], 7);
    assert_eq!(problem.body["node_id"], 3);
    let detail = problem.body["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("Nothing was started"), "{detail}");
    assert!(!detail.contains("10.0.0.9"), "{detail}");
}

/// An agent that no longer accepts this server's token, or has no such
/// container, answers the same however often it is asked: not a "try again".
#[test]
fn a_rejected_worker_check_is_not_a_retry() {
    for (status, says) in [(401, "token"), (404, "no container")] {
        let problem = Problem::from(ResolveEngineError::WorkerCheckFailed {
            service_id: 7,
            service_type: "postgres".to_string(),
            node_id: 3,
            engine: "postgres_walg",
            source: Box::new(
                temps_providers::ExternalServiceError::ServiceOperationRejected {
                    node: "worker-3".to_string(),
                    operation: "check_backup_tools",
                    status,
                    detail: "http://10.0.0.9:3100: refused".to_string(),
                },
            ),
        });
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "NODE_REJECTED_BACKUP_CHECK");
        assert_eq!(problem.body["service_id"], 7);
        assert_eq!(problem.body["node_id"], 3);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains(says), "{detail}");
        assert!(detail.contains("nothing was started"), "{detail}");
        assert!(!detail.contains("10.0.0.9"), "{detail}");
    }
}

/// Through the router: a backup of a Redis or a MongoDB whose worker cannot be
/// asked is turned down when it is requested, and by the preflight that asks
/// what it would do. It is not accepted to fail later, and nothing is written.
#[tokio::test(start_paused = true)]
async fn a_redis_or_mongodb_backup_is_not_accepted_without_its_workers_answer() {
    for service_type in ["redis", "mongodb"] {
        for (method, path) in [("GET", "run-preflight"), ("POST", "run")] {
            let mut service =
                crate::engines::dispatch::tests::make_service(service_type, "standalone");
            service.node_id = Some(3);
            let mut mock =
                MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![service]]);
            if method == "POST" {
                mock = mock.append_query_results([vec![s3_source()]]);
            }
            // Every try to reach the worker fails on its row.
            for _ in 0..3 {
                mock = mock.append_query_errors([sea_orm::DbErr::Custom(
                    "no row for the node".to_string(),
                )]);
            }
            let db = Arc::new(mock.into_connection());
            let audit = Arc::new(RecordingAuditLogger::default());
            let app = configure_routes().with_state(test_state(db.clone(), audit.clone(), None));
            let response = app
                .oneshot(request(
                    method,
                    &format!("/backups/external-services/42/{path}"),
                ))
                .await
                .expect("router answers");
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{service_type} {path}"
            );
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .expect("body");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON body");
            assert_eq!(body["node_id"], 3, "{body}");
            assert!(audit.operations.lock().expect("audit mutex").is_empty());
            let log = Arc::try_unwrap(db)
                .expect("database released")
                .into_transaction_log();
            assert!(
                log.iter()
                    .flat_map(|transaction| transaction.statements())
                    .all(|statement| statement.sql.starts_with("SELECT")),
                "{log:?}"
            );
        }
    }
}

fn s3_source() -> temps_entities::s3_sources::Model {
    let now = chrono::Utc::now();
    temps_entities::s3_sources::Model {
        id: 1,
        name: "backups".to_string(),
        bucket_name: "backups".to_string(),
        bucket_path: "/".to_string(),
        access_key_id: String::new(),
        secret_key: String::new(),
        session_token: None,
        credentials_expire_at: None,
        region: "us-east-1".to_string(),
        endpoint: None,
        force_path_style: Some(true),
        is_default: true,
        managed_by_cloud: false,
        lifecycle_reconcile_failed_at: None,
        lifecycle_reconcile_generation: 0,
        worker_credentials: "scoped".to_string(),
        created_at: now,
        updated_at: now,
        backing_service_id: None,
    }
}

fn request(method: &str, path: &str) -> Request<Body> {
    let now = chrono::Utc::now();
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"s3_source_id":1}"#))
        .expect("request builds");
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "203.0.113.10".to_string(),
        user_agent: "backup-run-route-test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    });
    request
        .extensions_mut()
        .insert(temps_auth::AuthContext::new_persisted_session(
            temps_entities::users::Model {
                id: 1,
                name: "Backup admin".to_string(),
                email: "backup-admin@example.com".to_string(),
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
            temps_auth::Role::Admin,
            99,
        ));
    request
}
