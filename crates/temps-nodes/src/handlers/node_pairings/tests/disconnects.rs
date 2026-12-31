// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A pairing is stored before its audit record is written. Through the
//! routes as the server mounts them, a console that disconnects in between
//! does not leave a pairing without the record, which is also what raises
//! the "Worker node enrolled or paired" notification.

use super::*;
use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

/// An audit writer that says when it was reached and stores the record only
/// once released.
#[derive(Default)]
struct GatedAudit {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
    stored: std::sync::Mutex<Vec<String>>,
    wrote: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl temps_core::AuditLogger for GatedAudit {
    async fn create_audit_log(
        &self,
        operation: &dyn temps_core::audit::AuditOperation,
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

#[tokio::test]
async fn a_pairing_is_audited_after_the_console_disconnects() {
    let (db, tokens_db) = creation_dbs();
    let audit = Arc::new(GatedAudit::default());
    let pairings = NodePairingAdminState {
        pairing_service: Arc::new(NodePairingAdminService::new(
            Arc::new(db),
            config_service(settings_with_cluster_ca()),
            encryption_service(),
            Arc::new(temps_config::EnrollmentTokenService::new(Arc::new(
                tokens_db,
            ))),
        )),
        audit_service: audit.clone(),
        sensitive_action_authorizer: Arc::new(AllowSensitiveActions),
        plane_build: Arc::new(PlaneBuild::new(PLANE_VERSION)),
    };
    // The routes the server mounts, not a router of the test's own.
    let app = crate::handlers::nodes::configure_admin_routes()
        .layer(Extension(pairings))
        .with_state(node_admin_state(Arc::new(mock_db().into_connection())));
    let mut request = Request::builder()
        .method("POST")
        .uri("/nodes/pairings")
        .header("content-type", "application/json")
        .body(Body::from(create_body().to_string()))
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
        ["NODE_PAIRING_CREATED"]
    );
}
