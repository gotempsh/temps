// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The audit trail of host policy changes (ADR-135 §9), through the heartbeat
//! route: what is written, when it counts as recorded, and that both events
//! really become `audit_logs` rows.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, IntoActiveModel, QueryOrder};
use temps_core::{AuditError, AuditLogger, AuditOperation, AuditResult};
use temps_entities::{audit_logs, nodes};
use temps_host_policy::{ComposePins, HostCapability, HostPolicy, LocalHostPolicy};
use tower::ServiceExt;

use super::audit::{CONTROL_PLANE_HOST_POLICY_CHANGED, NODE_HOST_POLICY_CHANGED};
use super::nodes::{configure_routes, NodeAppState, RegistrationRateLimiter};
use super::wireguard_mesh::admin_test_support::{
    config_service, encryption_service, mock_db, node,
};
use crate::services::host_policy_overview::HostPolicyOverviewService;
use crate::services::NodeService;

const TOKEN: &str = "worker-token";

/// Fails the first `failures` writes, then passes the rest to `inner`.
struct FlakyAudit<A> {
    failures: usize,
    calls: AtomicUsize,
    inner: A,
}

impl<A> FlakyAudit<A> {
    fn new(failures: usize, inner: A) -> Arc<Self> {
        Arc::new(Self {
            failures,
            calls: AtomicUsize::new(0),
            inner,
        })
    }
}

#[async_trait::async_trait]
impl<A: AuditLogger> AuditLogger for FlakyAudit<A> {
    async fn create_audit_log(&self, operation: &dyn AuditOperation) -> AuditResult<()> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < self.failures {
            return Err(AuditError::write(
                operation.operation_type(),
                "the audit table is unavailable",
            ));
        }
        self.inner.create_audit_log(operation).await
    }
}

struct Accepting;

#[async_trait::async_trait]
impl AuditLogger for Accepting {
    async fn create_audit_log(&self, _operation: &dyn AuditOperation) -> AuditResult<()> {
        Ok(())
    }
}

/// One heartbeat of node 1 that advertises `denied`.
async fn heartbeat(
    db: Arc<DatabaseConnection>,
    audit_service: Arc<dyn AuditLogger>,
    node_id: i32,
    denied: &[&str],
) -> StatusCode {
    let state = Arc::new(NodeAppState {
        node_service: Arc::new(NodeService::new(db.clone())),
        db: db.clone(),
        config_service: config_service(temps_config::AppSettings::default()),
        encryption_service: encryption_service(),
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        rate_limiter: Arc::new(RegistrationRateLimiter::new()),
        plane_identity_rate_limiter: Arc::new(RegistrationRateLimiter::new()),
        enrollment_token_service: Arc::new(temps_config::EnrollmentTokenService::new(db)),
        alarm_service: None,
        audit_service,
        metrics_store: None,
        service_address_follower: None,
    });
    let peer: std::net::SocketAddr = "192.0.2.10:9999".parse().unwrap();
    let body = serde_json::json!({ "capacity": {
        "host_policy": { "denied_capabilities": denied, "pinned_compose_checks": [] }
    }});
    configure_routes()
        .layer(axum::extract::connect_info::MockConnectInfo(peer))
        .with_state(state)
        .oneshot(
            Request::post(format!("/internal/nodes/{node_id}/heartbeat"))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

/// The statements one heartbeat with a changed policy leaves behind, for an
/// audit log that fails `failures` times.
async fn statements_after_a_change(failures: usize) -> String {
    let stored = node(1, "worker-1", TOKEN);
    let db = Arc::new(
        mock_db()
            // The token check, the heartbeat's read and its write.
            .append_query_results((0..3).map(|_| vec![stored.clone()]))
            // The policy stored as being recorded, then as recorded.
            .append_exec_results((0..2).map(|_| sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }))
            .into_connection(),
    );
    let audit = FlakyAudit::new(failures, Accepting);
    assert_eq!(
        heartbeat(db.clone(), audit.clone(), 1, &["container_exec"]).await,
        StatusCode::OK
    );
    assert_eq!(audit.calls.load(Ordering::SeqCst), 1);
    let db = Arc::try_unwrap(db).expect("the request is over");
    format!("{:?}", db.into_transaction_log())
}

#[tokio::test]
async fn a_policy_change_counts_as_recorded_only_once_its_audit_row_is_written() {
    let recorded = statements_after_a_change(0).await;
    assert!(
        recorded.contains("jsonb_build_object($1::text, $2::jsonb)"),
        "{recorded}"
    );
    // Stored as being recorded before the row, as recorded after it.
    let recording = recorded
        .find("host_policy_recording")
        .expect("stored as being recorded");
    let marked = recorded
        .find("host_policy_recorded")
        .expect("marked as recorded");
    assert!(recording < marked, "{recorded}");

    // The heartbeat still succeeds, but the change stays unrecorded.
    let failed = statements_after_a_change(1).await;
    assert!(failed.contains("host_policy_recording"), "{failed}");
    assert!(!failed.contains("host_policy_recorded"), "{failed}");
}

/// On a real schema with the real audit service: `audit_logs.user_id`
/// references `users`, so an event with an invented actor would be refused by
/// the foreign key, which a recording logger cannot show.
#[tokio::test]
async fn host_policy_changes_become_audit_rows_without_a_user_and_survive_a_failed_write() {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        // A configured database that does not work is a failure, not a skip.
        Err(error) if std::env::var_os("TEMPS_TEST_DATABASE_URL").is_some() => {
            panic!("test database setup failed: {error}")
        }
        Err(error) => {
            println!("Skipping host policy audit rows test: no test database: {error}");
            return;
        }
    };
    let db = test_db.connection_arc();
    let geoip = Arc::new(temps_geo::GeoIpService::Mock(
        temps_geo::MockGeoIpService::new(),
    ));
    let real = || {
        temps_audit::AuditService::new(
            db.clone(),
            Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip.clone())),
        )
    };
    let mut worker = node(1, "worker-1", TOKEN).into_active_model();
    worker.id = sea_orm::ActiveValue::NotSet;
    let node_id = worker.reset_all().insert(db.as_ref()).await.unwrap().id;
    let rows = || async {
        audit_logs::Entity::find()
            .order_by_asc(audit_logs::Column::Id)
            .all(db.as_ref())
            .await
            .unwrap()
    };

    // The audit write fails: the policy is stored, the event is not.
    let flaky = FlakyAudit::new(1, real());
    assert_eq!(
        heartbeat(db.clone(), flaky.clone(), node_id, &["container_exec"]).await,
        StatusCode::OK
    );
    assert!(rows().await.is_empty());
    let stored = nodes::Entity::find_by_id(node_id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.capacity["host_policy"]["denied_capabilities"],
        serde_json::json!(["container_exec"])
    );

    // An identical heartbeat recovers it, and the one after adds nothing.
    for _ in 0..2 {
        assert_eq!(
            heartbeat(db.clone(), flaky.clone(), node_id, &["container_exec"]).await,
            StatusCode::OK
        );
    }
    let written = rows().await;
    assert_eq!(written.len(), 1, "{written:?}");
    assert_eq!(written[0].operation_type, NODE_HOST_POLICY_CHANGED);
    assert_eq!(written[0].user_id, None);
    let data: serde_json::Value = serde_json::from_str(&written[0].data).unwrap();
    assert_eq!(data["node_id"], node_id);
    assert_eq!(
        data["added_capabilities"],
        serde_json::json!(["container_exec"])
    );

    // The overview selects the host policy out of each capacity in SQL.
    let overview = HostPolicyOverviewService::new(
        db.clone(),
        LocalHostPolicy::unrestricted(),
        Arc::new(real()),
    )
    .overview()
    .await
    .unwrap();
    assert_eq!(overview.nodes.len(), 1);
    assert!(overview.nodes[0].reported);
    assert_eq!(
        overview.nodes[0].policy.denied_capabilities,
        ["container_exec"]
    );

    // Regression: the row above was stored, and marking it as recorded
    // failed. The node then goes back to denying nothing, which is what the
    // record still says. The audit log ends with the denial, so lifting it
    // is recorded, once.
    let mut unmarked = nodes::Entity::find_by_id(node_id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let recorded = unmarked.capacity["host_policy_recorded"].clone();
    assert_eq!(
        recorded["denied_capabilities"],
        serde_json::json!(["container_exec"])
    );
    assert!(unmarked.capacity.get("host_policy_recording").is_none());
    let mut capacity = unmarked.capacity.clone();
    capacity
        .as_object_mut()
        .unwrap()
        .remove("host_policy_recorded");
    capacity["host_policy_recording"] = recorded;
    unmarked.capacity = capacity.clone();
    let mut unmarked = unmarked.into_active_model();
    unmarked.capacity = sea_orm::ActiveValue::Set(capacity);
    unmarked.update(db.as_ref()).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            heartbeat(db.clone(), flaky.clone(), node_id, &[]).await,
            StatusCode::OK
        );
    }
    let written = rows().await;
    assert_eq!(written.len(), 2, "{written:?}");
    let data: serde_json::Value = serde_json::from_str(&written[1].data).unwrap();
    assert_eq!(
        data["removed_capabilities"],
        serde_json::json!(["container_exec"])
    );
    let settled = nodes::Entity::find_by_id(node_id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(settled.capacity.get("host_policy_recording").is_none());
    assert_eq!(
        settled.capacity["host_policy_recorded"]["denied_capabilities"],
        serde_json::json!([])
    );

    // The control plane's own event, twice: once written, once unchanged.
    let policy = LocalHostPolicy::control_plane(Arc::new(HostPolicy::from_denials(
        [HostCapability::SelfUpdate],
        ComposePins::default(),
    )));
    let service = HostPolicyOverviewService::new(db.clone(), policy, Arc::new(real()));
    assert!(!service
        .record_control_plane_policy()
        .await
        .unwrap()
        .is_empty());
    assert!(service
        .record_control_plane_policy()
        .await
        .unwrap()
        .is_empty());
    let written = rows().await;
    assert_eq!(written.len(), 3, "{written:?}");
    assert_eq!(written[2].operation_type, CONTROL_PLANE_HOST_POLICY_CHANGED);
    assert_eq!(written[2].user_id, None);
}
