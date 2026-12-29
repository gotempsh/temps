// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A member's removal through the route as the server mounts it.

use super::*;
use axum::body::Body;
use axum::http::Request;
use temps_entities::project_services;
use tokio::sync::Notify;
use tower::ServiceExt;

/// An audit writer that says when it was reached and stores the entry only
/// once released.
#[derive(Default)]
struct GatedAudit {
    reached: Notify,
    release: Notify,
    stored: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for GatedAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        self.reached.notify_one();
        self.release.notified().await;
        self.stored.lock().unwrap().push(operation.operation_type());
        Ok(())
    }
}

fn app(db: Arc<sea_orm::DatabaseConnection>, audit: Arc<GatedAudit>) -> axum::Router {
    use crate::handlers::types::{test_support, AppState, StaticNotificationService};
    let manager = Arc::new(mock_service_manager_with_db(db.clone()));
    crate::handlers::configure_routes().with_state(Arc::new(AppState {
        external_service_manager: manager.clone(),
        audit_service: audit,
        query_service: Arc::new(crate::QueryService::new(manager.clone())),
        health_monitor: None,
        metrics_store: None,
        worker_metrics_status: None,
        db: db.clone(),
        api_key_service: Arc::new(temps_auth::ApiKeyService::new(db.clone())),
        config_service: None,
        telemetry: Arc::new(temps_core::NoopTelemetryReporter),
        project_access_checker: None,
        application_network_reconciler: None,
        data_import_service: test_support::data_import_service(manager, db),
        sensitive_action_authorizer: test_support::allow_sensitive_actions(),
        notification_service: Arc::new(StaticNotificationService {
            destinations: Some(0),
        }),
    }))
}

fn admin() -> temps_auth::AuthContext {
    let now = Utc::now();
    let user = temps_entities::users::Model {
        id: 42,
        name: "Operator".to_string(),
        email: "operator@example.com".to_string(),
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
    temps_auth::AuthContext::new_session(user, temps_auth::Role::Admin)
}

fn metadata() -> temps_core::RequestMetadata {
    temps_core::RequestMetadata {
        ip_address: "192.0.2.10".to_string(),
        user_agent: "console".to_string(),
        headers: axum::http::HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "http://localhost".to_string(),
        scheme: "http".to_string(),
        host: "localhost".to_string(),
        is_secure: false,
    }
}

/// The member is gone and its removal about to be recorded when the console
/// disconnects: the entry is still written.
#[tokio::test]
async fn a_removal_is_audited_after_the_console_disconnects() {
    let mut cluster = Cluster::on_a_worker_answering(|_| DONE).await;
    let gone = cluster.lose_the_members_node();
    let mock = MockDatabase::new(DatabaseBackend::Postgres)
        // Who may remove it: the service and the projects linked to it.
        .append_query_results([vec![cluster.service.clone()]])
        .append_query_results([Vec::<project_services::Model>::new()]);
    let written = MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let mock = cluster
        .reads_up_to_the_drop(&gone, mock)
        // Its own node, still gone: the container left there is recorded.
        .append_query_results([vec![gone.clone()]])
        .append_query_results([no_other_service()])
        .append_query_results([vec![orphaned_service_containers::Model {
            id: 5,
            node_id: 4,
            container_name: cluster.member.container_name.clone(),
            container_id: None,
            service_id: Some(7),
            attempts: 0,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }]])
        .append_exec_results(vec![written; 10]);
    let db = Arc::new(mock.into_connection());
    let audit = Arc::new(GatedAudit::default());
    let mut request = Request::builder()
        .method("DELETE")
        .uri("/external-services/7/members/8")
        .body(Body::empty())
        .expect("request");
    request.extensions_mut().insert(metadata());
    request.extensions_mut().insert(admin());

    let mut response = Box::pin(app(db.clone(), audit.clone()).oneshot(request));
    tokio::select! {
        response = &mut response => panic!("answered before its entry: {response:?}"),
        _ = audit.reached.notified() => {}
    }
    drop(response);
    audit.release.notify_one();

    // The request holds the database until it has ended.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while Arc::strong_count(&db) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the request ends");
    assert_eq!(
        *audit.stored.lock().unwrap(),
        ["EXTERNAL_SERVICE_CLUSTER_MEMBER_REMOVED"]
    );
    assert!(Arc::try_unwrap(db)
        .expect("database released")
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .any(|statement| statement.sql.starts_with("DELETE FROM \"service_members\"")));
}
