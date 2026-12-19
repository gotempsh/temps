// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests of the node health check and its failover.

use super::*;

#[test]
fn a_mac_worker_offline_alarm_is_a_warning_that_says_it_is_asleep() {
    let (severity, title, message) = offline_alarm_text("laptop", 7, true, Some(300));
    assert_eq!(severity, AlarmSeverity::Warning);
    assert_eq!(title, "Mac worker 'laptop' is asleep or offline");
    assert!(message.contains("(id 7)"), "{message}");
    assert!(message.contains("reconnects on its own"), "{message}");
}

#[test]
fn a_linux_worker_offline_alarm_stays_critical() {
    let (severity, title, message) = offline_alarm_text("worker-1", 3, false, None);
    assert_eq!(severity, AlarmSeverity::Critical);
    assert_eq!(title, "Worker node 'worker-1' is offline");
    assert!(message.contains("Node 'worker-1' (id 3)"), "{message}");
}
use sea_orm::{DatabaseBackend, MockDatabase};

fn pass(complete: bool) -> FailoverPass {
    FailoverPass {
        complete,
        ..FailoverPass::default()
    }
}

pub(super) fn make_node(
    id: i32,
    name: &str,
    status: &str,
    heartbeat_age_secs: i64,
) -> nodes::Model {
    nodes::Model {
        architecture: None,
        id,
        name: name.to_string(),
        token_hash: "hash".to_string(),
        token_encrypted: None,
        address: format!("https://10.100.0.{}:3100", id),
        private_address: format!("10.100.0.{}", id),
        public_endpoint: None,
        wg_public_key: None,
        role: "worker".to_string(),
        status: status.to_string(),
        labels: serde_json::json!({}),
        capacity: serde_json::json!({}),
        last_heartbeat: Some(chrono::Utc::now() - chrono::Duration::seconds(heartbeat_age_secs)),
        edge_public_key: None,
        compute_cidr: None,
        underlay_address: None,
        mesh_wg_public_key: None,
        mesh_wg_endpoint: None,
        mesh_wg_address: None,
        failover_at: None,
        drain_requested_at: None,
        dns_resolver_running: None,
        dns_resolver_tasks_alive: None,
        dns_resolver_last_sync_at: None,
        dns_resolver_consecutive_failures: 0,
        dns_resolver_last_error: None,
        dns_resolver_record_count: None,
        deployments_without_resolver: None,
        build_limits: None,
        public_ingress_enabled: false,
        public_ingress_running: None,
        public_ingress_last_error: None,
        public_ingress_certificate_count: None,
        public_ingress_route_count: None,
        public_ingress_unsupported_route_count: None,
        public_ingress_unsupported_reasons: serde_json::json!([]),
        public_ingress_lease_secs: None,
        occupied_ranges: None,
        overlay_status: None,
        overlay_last_error: None,
        overlay_ready_cidr: None,
        overlay_remediation: None,
        overlay_network_name: None,
        reported_labels: None,
        overlay_vxlan_vni: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

/// A watch that started long before any heartbeat in these tests, so
/// only the heartbeat ages decide.
fn long_ago() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::days(1)
}

/// #1384: right after the control plane starts, a heartbeat recorded
/// before its outage says nothing about the node. No node is marked
/// offline, and the node table is not even read.
#[tokio::test]
async fn test_no_node_is_marked_offline_from_heartbeats_older_than_the_watch() {
    let db = std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let node_service = NodeService::new(db.clone());

    let marked = check_node_health(&node_service, db.as_ref(), chrono::Utc::now()).await;
    assert!(marked.is_empty());

    // 89s into the watch: still inside the threshold.
    let started = chrono::Utc::now() - chrono::Duration::seconds(89);
    assert!(check_node_health(&node_service, db.as_ref(), started)
        .await
        .is_empty());
    drop(node_service);
    let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    assert!(db.into_transaction_log().is_empty());
}

/// #1384: three hours of control-plane outage must not count toward the
/// failover grace period. Nothing is due until the grace period has
/// passed since the control plane started watching again.
#[tokio::test]
async fn test_no_node_is_due_for_failover_before_the_grace_period_since_the_watch() {
    let db = std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let node_service = NodeService::new(db.clone());

    for watching_for in [0, 60, 299] {
        let since = chrono::Utc::now() - chrono::Duration::seconds(watching_for);
        let due = node_service
            .list_due_for_failover(300, since)
            .await
            .expect("no query, no error");
        assert!(due.is_empty(), "watching for {watching_for}s");
    }
    drop(node_service);
    let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    assert!(db.into_transaction_log().is_empty());
}

#[test]
fn test_heartbeat_watch_restarts_after_an_interrupted_tick_loop() {
    let start = chrono::Utc::now();
    let mut watch = HeartbeatWatch::start(start);
    assert_eq!(watch.tick(start), start);
    let regular = start + chrono::Duration::seconds(60);
    assert_eq!(watch.tick(regular), start);
    let still_regular = regular + chrono::Duration::seconds(MAX_HEALTH_TICK_GAP_SECS);
    assert_eq!(watch.tick(still_regular), start);
    // The process stalled (or the runtime was paused) for longer: the
    // control plane was not watching, so the watch restarts.
    let resumed = still_regular + chrono::Duration::seconds(MAX_HEALTH_TICK_GAP_SECS + 1);
    assert_eq!(watch.tick(resumed), resumed);
    assert_eq!(watch.tick(resumed + chrono::Duration::seconds(60)), resumed);
}

#[test]
fn test_failed_over_replicas_are_grouped_per_deployment() {
    let replica = |row: i32, node: i32, deployment: i32, current: i32| FailedOverReplica {
        container_row_id: row,
        node_id: node,
        deployment_id: deployment,
        project_id: 1,
        environment_id: 2,
        current_deployment_id: Some(current),
    };
    let replicas = vec![
        replica(10, 1, 2, 2),
        replica(11, 2, 2, 2),
        replica(12, 1, 3, 9),
    ];
    let groups = group_by_deployment(&replicas);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].0.deployment_id, 2);
    assert!(groups[0].0.is_current());
    assert_eq!(
        groups[0]
            .1
            .iter()
            .map(|r| r.container_row_id)
            .collect::<Vec<_>>(),
        [10, 11]
    );
    assert_eq!(groups[1].0.deployment_id, 3);
    assert!(
        !groups[1].0.is_current(),
        "superseded: settle only, no redeploy"
    );
}

#[test]
fn test_heartbeat_threshold_is_reasonable() {
    // Heartbeat threshold should be greater than the heartbeat interval (30s)
    // but not so long that stale nodes linger
    const { assert!(HEARTBEAT_STALE_THRESHOLD_SECS > 30) };
    const { assert!(HEARTBEAT_STALE_THRESHOLD_SECS <= 300) };
}

#[tokio::test]
async fn test_check_node_health_no_stale_nodes() {
    // No stale nodes — query returns empty
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<nodes::Model>::new()])
        .into_connection();
    let node_service = NodeService::new(std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
    ));

    let marked = check_node_health(&node_service, &db, long_ago()).await;
    assert!(marked.is_empty());
}

#[tokio::test]
async fn test_check_node_health_marks_stale_nodes() {
    // Two stale nodes returned by query
    let stale_node_1 = make_node(1, "worker-1", "active", 120);
    let stale_node_2 = make_node(2, "worker-2", "active", 200);

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![stale_node_1, stale_node_2]])
        .into_connection();

    // NodeService needs its own mock db for mark_offline calls:
    // - get_by_id for node 1, update for node 1
    // - get_by_id for node 2, update for node 2
    let node_1_for_service = make_node(1, "worker-1", "active", 120);
    let node_1_updated = make_node(1, "worker-1", "offline", 120);
    let node_2_for_service = make_node(2, "worker-2", "active", 200);
    let node_2_updated = make_node(2, "worker-2", "offline", 200);

    let service_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![node_1_for_service]])
        .append_query_results(vec![vec![node_1_updated]])
        .append_query_results(vec![vec![node_2_for_service]])
        .append_query_results(vec![vec![node_2_updated]])
        .into_connection();
    let node_service = NodeService::new(std::sync::Arc::new(service_db));

    let marked = check_node_health(&node_service, &db, long_ago()).await;
    assert_eq!(marked.len(), 2);
    assert!(marked.contains(&1));
    assert!(marked.contains(&2));
}

/// A dead node mustn't look like it's working through maintenance.
#[tokio::test]
async fn test_check_node_health_marks_a_stale_draining_node_offline() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![make_node(3, "worker-3", "draining", 120)]])
        .into_connection();
    let service_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![make_node(3, "worker-3", "draining", 120)]])
        .append_query_results(vec![vec![make_node(3, "worker-3", "offline", 120)]])
        .into_connection();
    let node_service = NodeService::new(std::sync::Arc::new(service_db));

    assert_eq!(
        check_node_health(&node_service, &db, long_ago()).await,
        vec![3]
    );

    let log = db.into_transaction_log();
    let statement = &log.first().expect("the stale-node lookup").statements()[0];
    assert!(
        statement.sql.contains(r#""status" IN"#),
        "{}",
        statement.sql
    );
    let values = format!("{:?}", statement.values);
    assert!(values.contains("draining"), "{values}");
    assert!(values.contains("active"), "{values}");
}

#[tokio::test]
async fn test_check_node_health_returns_offline_ids() {
    let stale_node = make_node(5, "worker-5", "active", 200);

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![stale_node]])
        .into_connection();

    let node_for_service = make_node(5, "worker-5", "active", 200);
    let node_updated = make_node(5, "worker-5", "offline", 200);

    let service_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![node_for_service]])
        .append_query_results(vec![vec![node_updated]])
        .into_connection();
    let node_service = NodeService::new(std::sync::Arc::new(service_db));

    let marked = check_node_health(&node_service, &db, long_ago()).await;
    assert_eq!(marked, vec![5]);
}

// ── Failover grace period ────────────────────────────────────────────

#[test]
fn test_effective_failover_grace_never_below_offline_threshold() {
    // A node must be offline before it can be failed over.
    assert_eq!(
        effective_failover_after_secs(10),
        HEARTBEAT_STALE_THRESHOLD_SECS
    );
    assert_eq!(effective_failover_after_secs(300), 300);
    assert_eq!(effective_failover_after_secs(u64::MAX), i64::MAX);
}

#[test]
fn test_offline_alert_states_what_happens_next() {
    let with_grace = offline_next_step(Some(300));
    assert!(with_grace.contains("300s"), "{with_grace}");
    assert!(with_grace.contains("stay where they are"), "{with_grace}");

    let disabled = offline_next_step(None);
    assert!(disabled.contains("disabled"), "{disabled}");
    assert!(disabled.contains("node_failover_after_secs"), "{disabled}");
}

#[tokio::test]
async fn test_list_due_for_failover_filters_offline_unfailed_past_grace() {
    let due = make_node(7, "worker-7", "offline", 400);
    let db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![due]])
            .into_connection(),
    );
    let node_service = NodeService::new(db.clone());

    let nodes = node_service
        .list_due_for_failover(300, long_ago())
        .await
        .expect("query should succeed");
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].id, 7);
    drop(node_service);

    // The grace gate lives in SQL: only offline nodes, never one already
    // failed over, and only once the last heartbeat is older than the cutoff.
    let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    let log = db.into_transaction_log();
    let query = log.last().expect("the lookup must issue a statement");
    let statement = &query.statements()[0];
    let sql = &statement.sql;
    assert!(sql.contains(r#""failover_at" IS NULL"#), "{sql}");
    assert!(sql.contains(r#""last_heartbeat" <"#), "{sql}");
    assert!(sql.contains(r#""status" ="#), "{sql}");
    let values = format!("{:?}", statement.values);
    assert!(values.contains("offline"), "{values}");
}

/// A failed or interrupted pass must leave the node retryable: no write at
/// all, so `failover_at` stays NULL and the next tick picks it up again.
#[tokio::test]
async fn test_incomplete_failover_leaves_node_unstamped_for_retry() {
    let node = make_node(7, "worker-7", "offline", 400);
    let db = std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
    let node_service = NodeService::new(db.clone());

    let recorded = record_failover_outcome(&node, &pass(false), 300, &node_service, None).await;
    assert!(!recorded);
    drop(node_service);

    let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    assert!(
        db.into_transaction_log().is_empty(),
        "an incomplete failover must not touch the node row"
    );
}

#[tokio::test]
async fn test_complete_failover_stamps_failover_at_for_the_observed_outage() {
    let node = make_node(7, "worker-7", "offline", 400);
    let db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let node_service = NodeService::new(db.clone());

    let recorded = record_failover_outcome(&node, &pass(true), 300, &node_service, None).await;
    assert!(recorded);
    drop(node_service);

    let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    let log = db.into_transaction_log();
    let update = log.last().expect("stamping must issue an UPDATE");
    let sql = &update.statements()[0].sql;
    assert!(sql.contains(r#""failover_at" ="#), "{sql}");
    // The stamp is tied to the outage the pass ran for: still offline,
    // still unstamped, same last heartbeat.
    assert!(sql.contains(r#""status" ="#), "{sql}");
    assert!(sql.contains(r#""failover_at" IS NULL"#), "{sql}");
    assert!(sql.contains(r#""last_heartbeat" ="#), "{sql}");
}

/// A heartbeat that lands while the pass is running flips the node back to
/// active, so the conditional stamp matches no row. The node must NOT be
/// reported as failed over: a stale `failover_at` on an active node would
/// suppress failover for its next outage.
#[tokio::test]
async fn test_node_recovered_during_failover_pass_is_not_stamped() {
    let node = make_node(7, "worker-7", "offline", 400);
    let db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results(vec![sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection(),
    );
    let node_service = NodeService::new(db);

    let recorded = record_failover_outcome(&node, &pass(true), 300, &node_service, None).await;
    assert!(!recorded);
}

/// If the work was queued but the stamp cannot be written, report the node
/// as not failed over so the (idempotent) pass repeats next tick.
#[tokio::test]
async fn test_failover_stamp_write_failure_is_retried() {
    let node = make_node(7, "worker-7", "offline", 400);
    let db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_errors(vec![sea_orm::DbErr::Custom("connection lost".into())])
            .into_connection(),
    );
    let node_service = NodeService::new(db);

    let recorded = record_failover_outcome(&node, &pass(true), 300, &node_service, None).await;
    assert!(!recorded);
}

/// Every new outage starts unfailed-over: going offline clears whatever
/// marker an earlier outage left, so it can never exclude this one.
#[tokio::test]
async fn test_mark_offline_clears_stale_failover_marker() {
    let mut node = make_node(7, "worker-7", "active", 120);
    node.failover_at = Some(chrono::Utc::now());
    let mut offline = node.clone();
    offline.status = "offline".to_string();
    offline.failover_at = None;
    let db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![node]])
            .append_query_results(vec![vec![offline]])
            .into_connection(),
    );
    let node_service = NodeService::new(db.clone());

    node_service
        .mark_offline(7)
        .await
        .expect("mark_offline should succeed");
    drop(node_service);

    let db = std::sync::Arc::try_unwrap(db).unwrap_or_else(|_| panic!("db still has owners"));
    let log = db.into_transaction_log();
    let sql = &log.last().expect("an UPDATE").statements()[0].sql;
    assert!(sql.contains(r#""status" ="#), "{sql}");
    assert!(sql.contains(r#""failover_at" ="#), "{sql}");
}

// ── Failover pass: which environments are redeployed ─────────────────

/// A failover pass's view of the cluster, recording what it changes.
#[derive(Default)]
struct FakeTargets {
    affected: Vec<AffectedDeployment>,
    placements: Vec<RecoveryPlacement>,
    nodes: Vec<nodes::Model>,
    placements_fail: bool,
    redeployed: std::sync::Mutex<Vec<i32>>,
    retired: std::sync::Mutex<Vec<i32>>,
    /// `restore_capacity` finds the deployment built from source, with no
    /// recorded image: it is rebuilt.
    source_built: bool,
    /// `restore_capacity` finds nothing to rebuild the deployment from.
    unrebuildable: bool,
    /// Like [`Self::unrebuildable`], for these environments only.
    unrebuildable_environments: Vec<i32>,
    /// `restore_capacity` cannot queue the redeploy.
    restore_fails: bool,
    restored: std::sync::Mutex<Vec<i32>>,
    /// The live replicas `replica_nodes` reports: `(deployment, node)`.
    replicas: Vec<(i32, Option<i32>)>,
    /// `replica_nodes` cannot be read.
    replica_nodes_fail: bool,
}

#[async_trait::async_trait]
impl FailoverTargets for FakeTargets {
    async fn affected_deployments(
        &self,
        _node_id: i32,
    ) -> Result<Vec<AffectedDeployment>, NodeError> {
        Ok(self.affected.clone())
    }
    async fn retire_containers(
        &self,
        _node_id: i32,
        deployment_id: i32,
        _reason: RetireReason,
    ) -> Result<usize, NodeError> {
        self.retired.lock().expect("lock").push(deployment_id);
        Ok(1)
    }
    async fn redeploy(
        &self,
        _project_id: i32,
        environment_id: i32,
        _deployment_id: i32,
    ) -> Result<(), DeploymentError> {
        self.redeployed.lock().expect("lock").push(environment_id);
        Ok(())
    }
    async fn recovery_placements(
        &self,
        environment_ids: &[i32],
    ) -> Result<Vec<RecoveryPlacement>, DeploymentError> {
        if self.placements_fail {
            return Err(DeploymentError::DatabaseError {
                reason: "connection lost".to_string(),
            });
        }
        Ok(self
            .placements
            .iter()
            .filter(|placement| environment_ids.contains(&placement.environment_id))
            .cloned()
            .collect())
    }
    async fn nodes(&self) -> Result<Vec<nodes::Model>, NodeError> {
        Ok(self.nodes.clone())
    }
    async fn replica_nodes(&self, deployment_id: i32) -> Result<Vec<Option<i32>>, NodeError> {
        if self.replica_nodes_fail {
            return Err(NodeError::Database(sea_orm::DbErr::Custom(
                "connection lost".to_string(),
            )));
        }
        Ok(self
            .replicas
            .iter()
            .filter(|(deployment, _)| *deployment == deployment_id)
            .map(|(_, node)| *node)
            .collect())
    }
    async fn restore_capacity(
        &self,
        _project_id: i32,
        environment_id: i32,
        _deployment_id: i32,
    ) -> Result<CapacityRestore, DeploymentError> {
        if self.restore_fails {
            return Err(DeploymentError::QueueError("queue unavailable".to_string()));
        }
        if self.unrebuildable || self.unrebuildable_environments.contains(&environment_id) {
            return Ok(CapacityRestore::Impossible {
                reason: "it records no Git repository, image reference or uploaded source bundle"
                    .to_string(),
            });
        }
        self.restored.lock().expect("lock").push(environment_id);
        Ok(if self.source_built {
            CapacityRestore::Rebuilt
        } else {
            CapacityRestore::FromImage
        })
    }
}

/// The only replica of environment `environment_id`, on the failed node.
fn sole_replica(environment_id: i32, deployment_id: i32) -> AffectedDeployment {
    AffectedDeployment {
        project_id: 3,
        environment_id,
        deployment_id,
        is_current: true,
        containers_on_node: 1,
        total_active_containers: 1,
        drain_decision: None,
        image_platforms_unknown: None,
    }
}

fn recovery_placement(environment_id: i32, name: &str, pin: Option<Vec<i32>>) -> RecoveryPlacement {
    RecoveryPlacement {
        project_id: 3,
        project_slug: "shop".to_string(),
        environment_id,
        environment_name: name.to_string(),
        target_nodes: pin,
        target_labels: None,
    }
}

/// Node 2 went offline. `production` is pinned to it; `staging` is not
/// pinned; `api` has another replica elsewhere.
fn two_environments_on_a_dead_node() -> FakeTargets {
    FakeTargets {
        affected: vec![
            sole_replica(7, 41),
            sole_replica(8, 51),
            AffectedDeployment {
                containers_on_node: 1,
                total_active_containers: 2,
                ..sole_replica(9, 61)
            },
        ],
        placements: vec![
            recovery_placement(7, "production", Some(vec![2])),
            recovery_placement(8, "staging", None),
        ],
        nodes: vec![
            make_node(2, "worker-2", "offline", 600),
            make_node(3, "worker-3", "active", 5),
        ],
        // `api` runs one replica on the failed node and one on worker-3.
        replicas: vec![(61, Some(2)), (61, Some(3))],
        ..FakeTargets::default()
    }
}

#[tokio::test]
async fn a_pinned_environment_whose_node_is_offline_is_not_redeployed() {
    let targets = two_environments_on_a_dead_node();
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;

    assert!(pass.complete, "an environment that can't move is handled");
    assert_eq!(
        *targets.redeployed.lock().expect("lock"),
        vec![8],
        "no doomed redeploy for the pinned environment; the unpinned one still moves"
    );
    assert_eq!(*targets.retired.lock().expect("lock"), vec![61]);
    assert_eq!(pass.blocked.len(), 1);
    assert_eq!(pass.blocked[0].placement.environment_id, 7);
    assert_eq!(pass.blocked[0].deployment_id, 41);
    assert_eq!(pass.blocked[0].pinned[0].name, "worker-2");
    assert_eq!(
        pass.summary,
        FailoverSummary {
            redeployed: vec!["shop/staging".to_string()],
            blocked: vec!["shop/production".to_string()],
            restored: vec!["project 3/environment 9".to_string()],
            under_replicated: Vec::new(),
        }
    );
}

/// An environment pinned to two nodes, one replica on each, both offline:
/// the first node's pass sees a replica left on the other and would queue
/// a re-creation that can only fail. It is reported as blocked instead,
/// once, and the second node's pass does not report it again.
#[tokio::test]
async fn a_pinned_environment_whose_other_replica_is_also_offline_is_blocked_once() {
    let targets = FakeTargets {
        affected: vec![AffectedDeployment {
            containers_on_node: 1,
            total_active_containers: 2,
            ..sole_replica(9, 61)
        }],
        placements: vec![recovery_placement(9, "api", Some(vec![2, 4]))],
        nodes: vec![
            make_node(2, "worker-2", "offline", 600),
            make_node(4, "worker-4", "offline", 600),
            make_node(3, "worker-3", "active", 5),
        ],
        ..FakeTargets::default()
    };
    let mut handled = HashSet::new();
    let mut pass = failover_node(2, &targets, &mut handled, chrono::Utc::now()).await;

    assert!(pass.complete);
    assert!(targets.restored.lock().expect("lock").is_empty());
    assert_eq!(pass.blocked.len(), 1);
    assert_eq!(pass.summary.blocked, vec!["shop/api".to_string()]);
    assert!(
        targets.retired.lock().expect("lock").is_empty(),
        "retired once its alarm is raised"
    );
    assert_eq!(pass.retire_after_alarm, vec![61]);
    retire_after_blocked_alarms(2, &mut pass, true, &targets, &mut handled).await;
    assert!(pass.complete);
    assert_eq!(*targets.retired.lock().expect("lock"), vec![61]);

    let second = FakeTargets {
        affected: vec![sole_replica(9, 61)],
        ..targets
    };
    let pass = failover_node(4, &second, &mut handled, chrono::Utc::now()).await;
    assert!(pass.blocked.is_empty(), "reported once per environment");
}

/// When the alarm of a blocked environment cannot be raised, its replicas
/// stay in routing and the pass stays incomplete, so the next pass still
/// finds the deployment and reports it again; the other offline node's
/// pass in the same tick reports it too, instead of skipping it as handled.
#[tokio::test]
async fn a_blocked_environment_is_reported_again_until_its_alarm_is_raised() {
    let targets = FakeTargets {
        affected: vec![AffectedDeployment {
            containers_on_node: 1,
            total_active_containers: 2,
            ..sole_replica(9, 61)
        }],
        placements: vec![recovery_placement(9, "api", Some(vec![2, 4]))],
        nodes: vec![
            make_node(2, "worker-2", "offline", 600),
            make_node(4, "worker-4", "offline", 600),
            make_node(3, "worker-3", "active", 5),
        ],
        ..FakeTargets::default()
    };
    let mut handled = HashSet::new();
    let mut pass = failover_node(2, &targets, &mut handled, chrono::Utc::now()).await;
    assert_eq!(pass.blocked.len(), 1);

    retire_after_blocked_alarms(2, &mut pass, false, &targets, &mut handled).await;
    assert!(!pass.complete, "the node stays unstamped");
    assert!(
        targets.retired.lock().expect("lock").is_empty(),
        "the replicas stay, so the next pass still sees the deployment"
    );

    let second = FakeTargets {
        affected: vec![sole_replica(9, 61)],
        ..targets
    };
    let pass = failover_node(4, &second, &mut handled, chrono::Utc::now()).await;
    assert_eq!(pass.blocked.len(), 1, "reported again by the other node");
}

#[tokio::test]
async fn a_pinned_environment_with_a_healthy_pinned_node_is_redeployed() {
    let mut targets = two_environments_on_a_dead_node();
    targets.placements[0].target_nodes = Some(vec![2, 3]);
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;

    assert!(pass.blocked.is_empty());
    assert_eq!(*targets.redeployed.lock().expect("lock"), vec![7, 8]);
}

#[tokio::test]
async fn without_placements_failover_redeploys_as_before() {
    let mut targets = two_environments_on_a_dead_node();
    targets.placements_fail = true;
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;

    assert!(pass.complete);
    assert!(pass.blocked.is_empty());
    assert_eq!(*targets.redeployed.lock().expect("lock"), vec![7, 8]);
    assert_eq!(
        pass.summary.redeployed,
        vec![
            "project 3/environment 7".to_string(),
            "project 3/environment 8".to_string()
        ],
        "named by ID when the names could not be read"
    );
}

#[tokio::test]
async fn an_environment_already_handled_this_tick_is_not_alarmed_twice() {
    let targets = two_environments_on_a_dead_node();
    let mut handled = HashSet::from([(3, 7)]);
    let pass = failover_node(2, &targets, &mut handled, chrono::Utc::now()).await;
    assert!(pass.blocked.is_empty());
    assert_eq!(*targets.redeployed.lock().expect("lock"), vec![8]);
}

/// The reported failure: a node with one replica of every app died, and the
/// apps kept serving from the other nodes with one replica fewer for as
/// long as the node stayed down. Failover re-creates the lost replica on a
/// healthy node.
#[tokio::test]
async fn a_lost_replica_of_an_environment_still_serving_is_re_created_elsewhere() {
    let targets = two_environments_on_a_dead_node();
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;

    assert!(pass.complete);
    assert_eq!(*targets.retired.lock().expect("lock"), vec![61]);
    assert_eq!(*targets.restored.lock().expect("lock"), vec![9]);
    assert_eq!(
        pass.summary.restored,
        vec!["project 3/environment 9".to_string()]
    );
    // Once per environment per pass, even if a second due node hosted it.
    let mut handled = HashSet::from([(3, 9)]);
    let targets = two_environments_on_a_dead_node();
    failover_node(2, &targets, &mut handled, chrono::Utc::now()).await;
    assert!(targets.restored.lock().expect("lock").is_empty());
}

/// A deployment with no recorded image is rebuilt to re-create its lost
/// replicas, rather than left one replica short while the node is down.
#[tokio::test]
async fn a_source_built_deployment_is_rebuilt_to_re_create_its_lost_replicas() {
    let mut targets = two_environments_on_a_dead_node();
    targets.source_built = true;
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;
    assert!(pass.complete);
    assert_eq!(*targets.restored.lock().expect("lock"), vec![9]);
    assert_eq!(
        pass.summary.restored,
        vec!["project 3/environment 9".to_string()]
    );
}

#[tokio::test]
async fn a_deployment_with_nothing_to_rebuild_from_keeps_serving_as_it_is() {
    let mut targets = two_environments_on_a_dead_node();
    targets.unrebuildable = true;
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;
    assert!(
        pass.complete,
        "nothing to retry: there is nothing to rebuild from"
    );
    assert!(pass.summary.restored.is_empty());
    assert_eq!(
        pass.summary.under_replicated,
        vec!["project 3/environment 9".to_string()],
        "the failover alarm names it as below its replica count"
    );
    assert_eq!(pass.under_replicated.len(), 1);
    assert_eq!(pass.under_replicated[0].deployment_id, 61);
    assert_eq!(pass.under_replicated[0].lost, 1);
    assert_eq!(
        pass.under_replicated[0].serving,
        ReplicaServing::Serving { replicas: 1 },
        "its replica on worker-3, which is online, keeps serving"
    );
    // Its own alarm is raised before its replicas here are retired, so a
    // failed alarm leaves the deployment for the next pass to report.
    assert!(targets.retired.lock().expect("lock").is_empty());
    assert_eq!(pass.retire_after_alarm, vec![61]);
}

/// Of two environments that kept serving from another node, one can be
/// re-created and one cannot: the failover alarm lists exactly the one left
/// below its replica count as such, and the other as being restored.
#[tokio::test]
async fn the_failover_alarm_lists_exactly_the_environments_still_below_their_replica_count() {
    let mut targets = two_environments_on_a_dead_node();
    targets.affected.push(AffectedDeployment {
        containers_on_node: 1,
        total_active_containers: 2,
        ..sole_replica(10, 71)
    });
    targets.replicas.extend([(71, Some(2)), (71, Some(3))]);
    targets.unrebuildable_environments = vec![9];
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;
    assert!(pass.complete);

    let (title, message) = failover_alarm_text(2, "worker-2", 300, true, &pass.summary);
    assert_eq!(
        pass.summary.under_replicated,
        vec!["project 3/environment 9".to_string()]
    );
    // The list ends the sentence: environment 9 alone, nothing after it.
    assert!(
        message
            .contains("Deploy them again to restore the replica count: project 3/environment 9."),
        "{message}"
    );
    assert!(
        message.contains("project 3/environment 10."),
        "the restored environment is reported as restored: {message}"
    );
    assert!(title.contains("could not be redeployed"), "{title}");
}

/// A deployment that cannot be rebuilt runs one replica on node A and one
/// on node B, and both are down. When A fails over, B's replica is still in
/// routing (B has not failed over yet), but it serves nothing: the alarm
/// says the deployment is not serving rather than that it keeps serving.
#[tokio::test]
async fn a_deployment_whose_other_replica_is_on_a_dead_node_is_reported_as_not_serving() {
    let mut targets = two_environments_on_a_dead_node();
    targets.unrebuildable = true;
    // Its other replica is on worker-4, silent too but not failed over yet.
    targets.nodes.push(make_node(4, "worker-4", "active", 600));
    targets.replicas = vec![(61, Some(2)), (61, Some(4))];
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;

    assert!(pass.complete);
    assert_eq!(pass.under_replicated.len(), 1);
    assert_eq!(pass.under_replicated[0].serving, ReplicaServing::NotServing);
    let (ok, sql) = raised_short(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::alarms::Model>::new()])
            .append_query_results([vec![inserted(9)]]),
        &pass.under_replicated,
    )
    .await;
    assert!(ok);
    assert!(
        sql.contains("project 3/environment 9 is not serving after node 'worker-2' failed"),
        "{sql}"
    );
    assert!(sql.contains("It is NOT serving"), "{sql}");
    assert!(!sql.contains("still serving from"), "{sql}");
}

/// When where the other replicas run cannot be read, the alarm is still
/// raised, saying it could not check, rather than claiming either way.
#[tokio::test]
async fn a_deployment_whose_replicas_cannot_be_read_is_reported_as_unchecked() {
    let mut targets = two_environments_on_a_dead_node();
    targets.unrebuildable = true;
    targets.replica_nodes_fail = true;
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;
    assert!(pass.complete);
    assert_eq!(pass.under_replicated[0].serving, ReplicaServing::Unchecked);
}

/// A later pass finds a deployment only through its replicas still in
/// routing on the node. When the re-creation cannot be queued, they are
/// not retired, so the next pass sees the deployment and queues it then.
#[tokio::test]
async fn a_failed_re_creation_is_retried_on_the_next_pass() {
    let mut targets = two_environments_on_a_dead_node();
    targets.restore_fails = true;
    let mut handled = HashSet::new();
    let pass = failover_node(2, &targets, &mut handled, chrono::Utc::now()).await;
    assert!(
        !pass.complete,
        "the node stays unstamped so the next tick retries"
    );
    assert!(!handled.contains(&(3, 9)));
    assert!(
        !targets.retired.lock().expect("lock").contains(&61),
        "its replicas stay where the next pass finds them"
    );

    targets.restore_fails = false;
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;
    assert!(pass.complete);
    assert_eq!(*targets.restored.lock().expect("lock"), vec![9]);
    assert!(targets.retired.lock().expect("lock").contains(&61));
}

/// Alarm service over `mock`, and what it wrote once dropped.
async fn raised(mock: MockDatabase, blocked: &[BlockedRecovery]) -> (bool, String) {
    let db = std::sync::Arc::new(mock.into_connection());
    let alarms = std::sync::Arc::new(AlarmService::new(
        db.clone(),
        std::sync::Arc::new(NoNotifications),
        std::sync::Arc::new(NoQueue),
    ));
    let node = make_node(2, "worker-2", "offline", 600);
    let ok = raise_blocked_recovery_alarms(&node, blocked, Some(&alarms)).await;
    drop(alarms);
    let log = std::sync::Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    (ok, format!("{log:?}"))
}

fn inserted(id: i32) -> temps_entities::alarms::Model {
    let mut alarm = cpu_alarm(id, 2);
    alarm.alarm_type = "node_failover".to_string();
    alarm
}

#[tokio::test]
async fn the_pinned_environment_gets_its_own_alarm() {
    let targets = two_environments_on_a_dead_node();
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;
    let (ok, sql) = raised(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::alarms::Model>::new()])
            .append_query_results([vec![inserted(9)]]),
        &pass.blocked,
    )
    .await;
    assert!(ok);
    assert!(sql.contains("INSERT INTO"), "{sql}");
    assert!(
        sql.contains("shop/production can't fail over: pinned to node 'worker-2'"),
        "{sql}"
    );
    assert!(
        sql.contains("/projects/shop/environments?environment=7&view=settings"),
        "{sql}"
    );
}

#[tokio::test]
async fn an_alarm_that_could_not_be_raised_leaves_the_pass_to_retry() {
    let targets = two_environments_on_a_dead_node();
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;
    let (ok, _) = raised(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".into())]),
        &pass.blocked,
    )
    .await;
    assert!(!ok);
}

/// Like [`raised`], for the alarms of environments left below their replica
/// count.
async fn raised_short(mock: MockDatabase, short: &[UnderReplicated]) -> (bool, String) {
    let db = std::sync::Arc::new(mock.into_connection());
    let alarms = std::sync::Arc::new(AlarmService::new(
        db.clone(),
        std::sync::Arc::new(NoNotifications),
        std::sync::Arc::new(NoQueue),
    ));
    let node = make_node(2, "worker-2", "offline", 600);
    let ok = raise_under_replicated_alarms(&node, short, Some(&alarms)).await;
    drop(alarms);
    let log = std::sync::Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    (ok, format!("{log:?}"))
}

/// An environment left below its replica count gets its own alarm, so a
/// cooldown on the node's failover alarm (raised by an earlier, incomplete
/// pass) cannot hide it; a failure to raise it leaves the pass to retry.
#[tokio::test]
async fn an_environment_left_short_is_alarmed_on_its_own_and_retried_when_that_fails() {
    let mut targets = two_environments_on_a_dead_node();
    targets.unrebuildable = true;
    let pass = failover_node(2, &targets, &mut HashSet::new(), chrono::Utc::now()).await;

    let (ok, sql) = raised_short(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::alarms::Model>::new()])
            .append_query_results([vec![inserted(9)]]),
        &pass.under_replicated,
    )
    .await;
    assert!(ok);
    assert!(sql.contains("INSERT INTO"), "{sql}");
    assert!(
        sql.contains("project 3/environment 9 is below its replica count"),
        "{sql}"
    );

    let (ok, _) = raised_short(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".into())]),
        &pass.under_replicated,
    )
    .await;
    assert!(!ok);
}

// ── Resource-alert threshold evaluation (resource_breaches) ──────────

fn limits(cpu: Option<f64>, memory: Option<f64>, disk: Option<f64>) -> ResourceThresholds {
    ResourceThresholds { cpu, memory, disk }
}

fn cpu_at(percent: f64) -> serde_json::Value {
    serde_json::json!({ "cpu_percent": percent })
}

fn closes_at(watch: &mut NodeResourceWatch, percent: f64) -> bool {
    let capacity = cpu_at(percent);
    let node = ResourceNode {
        id: 1,
        name: "worker",
        capacity: &capacity,
    };
    watch.closes(&node, "CPU", limits(Some(90.0), None, None))
}

#[test]
fn a_resource_alarm_closes_only_after_the_metric_stays_under_its_threshold() {
    let mut watch = NodeResourceWatch::default();
    for _ in 1..RESOURCE_CLEAR_TICKS {
        assert!(!closes_at(&mut watch, 40.0));
    }
    // Back over it: the count starts again.
    assert!(!closes_at(&mut watch, 95.0));
    for _ in 1..RESOURCE_CLEAR_TICKS {
        assert!(!closes_at(&mut watch, 90.0));
    }
    assert!(closes_at(&mut watch, 90.0));
    assert!(watch.clear_ticks.is_empty(), "a closed alarm is forgotten");
}

#[test]
fn a_missing_reading_starts_the_count_again() {
    let mut watch = NodeResourceWatch::default();
    for _ in 1..RESOURCE_CLEAR_TICKS {
        assert!(!closes_at(&mut watch, 40.0));
    }
    let capacity = serde_json::json!({});
    let silent = ResourceNode {
        id: 1,
        name: "worker",
        capacity: &capacity,
    };
    assert!(!watch.closes(&silent, "CPU", limits(Some(90.0), None, None)));
    for _ in 1..RESOURCE_CLEAR_TICKS {
        assert!(!closes_at(&mut watch, 40.0));
    }
    assert!(closes_at(&mut watch, 40.0));
}

struct NoNotifications;

#[async_trait::async_trait]
impl temps_core::notifications::NotificationService for NoNotifications {
    async fn send_notification(
        &self,
        _notification: temps_core::notifications::NotificationData,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn send_email(
        &self,
        _message: temps_core::notifications::EmailMessage,
    ) -> Result<(), temps_core::notifications::NotificationError> {
        Ok(())
    }
    async fn is_configured(&self) -> Result<bool, temps_core::notifications::NotificationError> {
        Ok(false)
    }
}

struct NoQueue;

#[async_trait::async_trait]
impl temps_core::JobQueue for NoQueue {
    async fn send(&self, _job: temps_core::Job) -> Result<(), temps_core::QueueError> {
        Ok(())
    }
    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        unimplemented!("not needed for these tests")
    }
}

fn cpu_alarm(id: i32, node_id: i32) -> temps_entities::alarms::Model {
    let now = chrono::Utc::now();
    temps_entities::alarms::Model {
        id,
        project_id: None,
        environment_id: None,
        deployment_id: None,
        container_id: None,
        service_id: None,
        alarm_type: "node_resource_pressure".to_string(),
        severity: "warning".to_string(),
        status: "firing".to_string(),
        title: "CPU usage is high".to_string(),
        message: None,
        metadata: Some(serde_json::json!({ "node_id": node_id, "metric": "CPU" })),
        fired_at: now,
        acknowledged_at: None,
        acknowledged_by: None,
        resolved_at: None,
        silenced_until: None,
        created_at: now,
        updated_at: now,
    }
}

/// The rows an `UPDATE ... RETURNING id` closes.
fn closed_ids(ids: &[i32]) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
    ids.iter()
        .map(|id| std::collections::BTreeMap::from([("id", sea_orm::Value::from(*id))]))
        .collect()
}

/// Evaluates `nodes` once against `open` alarms and returns the SQL.
async fn evaluated(
    mock: MockDatabase,
    watch: &mut NodeResourceWatch,
    capacity: serde_json::Value,
    thresholds: ResourceThresholds,
) -> String {
    let db = std::sync::Arc::new(mock.into_connection());
    let alarms = std::sync::Arc::new(AlarmService::new(
        db.clone(),
        std::sync::Arc::new(NoNotifications),
        std::sync::Arc::new(NoQueue),
    ));
    evaluate_node_resources(
        &alarms,
        watch,
        &[ResourceNode {
            id: 1,
            name: "worker",
            capacity: &capacity,
        }],
        |node_id| match node_id {
            9 => NodeStanding::Removed,
            2 => NodeStanding::Inactive,
            _ => NodeStanding::Elsewhere,
        },
        thresholds,
    )
    .await;
    drop(alarms);
    let log = std::sync::Arc::try_unwrap(db)
        .expect("service dropped its connection clone")
        .into_transaction_log();
    format!("{log:?}")
}

#[tokio::test]
async fn a_breach_with_an_open_alarm_raises_no_second_one() {
    let sql = evaluated(
        MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![cpu_alarm(5, 1)]]),
        &mut NodeResourceWatch::default(),
        cpu_at(97.0),
        limits(Some(90.0), None, None),
    )
    .await;
    assert!(!sql.contains("INSERT"), "{sql}");
    assert!(!sql.contains("UPDATE"), "still breached: {sql}");
}

#[tokio::test]
async fn every_duplicate_of_a_cleared_alarm_and_a_removed_nodes_alarm_close() {
    // Two alarms of one breach, as older builds raised them; one tick
    // short of closing, so both must count as one.
    let mut watch = NodeResourceWatch::default();
    watch
        .clear_ticks
        .insert((1, "CPU".to_string()), RESOURCE_CLEAR_TICKS - 1);
    let sql = evaluated(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![cpu_alarm(5, 1), cpu_alarm(6, 1), cpu_alarm(7, 9)]])
            .append_query_results([closed_ids(&[5, 6, 7])]),
        &mut watch,
        cpu_at(20.0),
        limits(Some(90.0), None, None),
    )
    .await;
    assert!(sql.contains("WHERE id IN (5, 6, 7)"), "{sql}");
}

#[tokio::test]
async fn an_alarm_whose_alert_is_turned_off_closes_though_its_node_is_not_active() {
    let sql = evaluated(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![cpu_alarm(5, 2)]])
            .append_query_results([closed_ids(&[5])]),
        &mut NodeResourceWatch::default(),
        cpu_at(20.0),
        limits(None, Some(90.0), Some(90.0)),
    )
    .await;
    assert!(sql.contains("WHERE id IN (5)"), "{sql}");
}

#[tokio::test]
async fn a_count_ends_with_its_alarm_and_while_its_node_is_not_active() {
    let mut watch = NodeResourceWatch::default();
    for node_id in [1, 2, 3] {
        watch
            .clear_ticks
            .insert((node_id, "CPU".to_string()), RESOURCE_CLEAR_TICKS - 1);
    }
    // Node 1's alarm was closed by hand, node 2 is not active, and node
    // 3 is for another check to judge.
    let sql = evaluated(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![cpu_alarm(5, 2), cpu_alarm(6, 3)]]),
        &mut watch,
        cpu_at(20.0),
        limits(Some(90.0), None, None),
    )
    .await;
    assert!(!sql.contains("UPDATE"), "{sql}");
    assert_eq!(
        watch.clear_ticks,
        HashMap::from([((3, "CPU".to_string()), RESOURCE_CLEAR_TICKS - 1)])
    );
}

#[tokio::test]
async fn an_alarm_of_a_node_that_is_not_active_stays_open() {
    let mut watch = NodeResourceWatch::default();
    for _ in 0..RESOURCE_CLEAR_TICKS {
        let sql = evaluated(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![cpu_alarm(5, 2)]]),
            &mut watch,
            cpu_at(20.0),
            limits(Some(90.0), None, None),
        )
        .await;
        assert!(!sql.contains("UPDATE"), "{sql}");
    }
}

#[test]
fn a_resource_alarm_closes_when_its_alert_is_turned_off_and_stays_without_a_reading() {
    let mut watch = NodeResourceWatch::default();
    let capacity = serde_json::json!({});
    let node = ResourceNode {
        id: 1,
        name: "worker",
        capacity: &capacity,
    };
    assert!(watch.closes(&node, "disk", limits(None, None, None)));
    for _ in 0..RESOURCE_CLEAR_TICKS * 2 {
        assert!(!watch.closes(&node, "disk", limits(None, None, Some(90.0))));
    }
}

#[test]
fn test_resource_breaches_cpu_above_and_below() {
    let cap = serde_json::json!({ "cpu_percent": 95.0 });
    let breaches = resource_breaches(&cap, limits(Some(90.0), None, None));
    assert_eq!(breaches.len(), 1);
    assert_eq!(breaches[0].0, "CPU");
    assert!((breaches[0].1 - 95.0).abs() < f64::EPSILON);

    // Below threshold → no breach. Exactly-at threshold is not a breach (>).
    assert!(resource_breaches(
        &serde_json::json!({"cpu_percent": 85.0}),
        limits(Some(90.0), None, None)
    )
    .is_empty());
    assert!(resource_breaches(
        &serde_json::json!({"cpu_percent": 90.0}),
        limits(Some(90.0), None, None)
    )
    .is_empty());
}

#[test]
fn test_resource_breaches_memory_and_disk_percentage() {
    // 9 GiB used of 10 GiB = 90% — just over an 85% threshold.
    let cap = serde_json::json!({
        "memory_used_bytes": 9_000_000_000.0,
        "memory_total_bytes": 10_000_000_000.0,
        "disk_used_bytes": 1_000_000_000.0,
        "disk_total_bytes": 10_000_000_000.0,
    });
    let breaches = resource_breaches(&cap, limits(None, Some(85.0), Some(85.0)));
    // memory 90% > 85% breaches; disk 10% does not.
    assert_eq!(breaches.len(), 1);
    assert_eq!(breaches[0].0, "memory");
    assert!((breaches[0].1 - 90.0).abs() < 1e-6);
}

#[test]
fn test_resource_breaches_disabled_and_missing_fields() {
    let cap = serde_json::json!({ "cpu_percent": 99.0 });
    // All thresholds None → nothing evaluated even though CPU is pegged.
    assert!(resource_breaches(&cap, limits(None, None, None)).is_empty());
    // Threshold set but the capacity field is absent → no breach, no panic.
    assert!(resource_breaches(
        &serde_json::json!({}),
        limits(Some(90.0), Some(90.0), Some(90.0))
    )
    .is_empty());
    // Zero total guards against divide-by-zero.
    let zero = serde_json::json!({"memory_used_bytes": 5.0, "memory_total_bytes": 0.0});
    assert!(resource_breaches(&zero, limits(None, Some(90.0), None)).is_empty());
}

#[test]
fn test_resource_breaches_all_three_metrics() {
    let cap = serde_json::json!({
        "cpu_percent": 99.0,
        "memory_used_bytes": 95.0, "memory_total_bytes": 100.0,
        "disk_used_bytes": 91.0, "disk_total_bytes": 100.0,
    });
    let breaches = resource_breaches(&cap, limits(Some(90.0), Some(90.0), Some(90.0)));
    assert_eq!(breaches.len(), 3);
    let metrics: Vec<&str> = breaches.iter().map(|b| b.0).collect();
    assert!(metrics.contains(&"CPU") && metrics.contains(&"memory") && metrics.contains(&"disk"));
}

/// Lost-service marking feeds the failover pass: when the node's managed
/// services cannot be marked lost, the pass is left incomplete (the node
/// stays unstamped and the next tick retries); when they can, a complete
/// pass stays complete.
#[tokio::test]
async fn a_failed_lost_service_marking_leaves_the_failover_pass_incomplete() {
    let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
        println!("Docker client configuration unavailable, skipping");
        return;
    };
    let docker = std::sync::Arc::new(docker);
    let manager = |db: MockDatabase| {
        let db = std::sync::Arc::new(db.into_connection());
        temps_providers::ExternalServiceManager::new(
            db.clone(),
            std::sync::Arc::new(temps_core::EncryptionService::new_from_password(
                "lost-node-failover-test",
            )),
            docker.clone(),
            std::sync::Arc::new(temps_providers::DnsRegistry::new(db)),
        )
    };
    let node = make_node(4, "worker-4", "offline", 600);

    // No result queued: the services lookup fails.
    let failing = manager(MockDatabase::new(DatabaseBackend::Postgres));
    let mut failed = pass(true);
    settle_failover_pass(
        &node,
        &mut failed,
        &FakeTargets::default(),
        &mut HashSet::new(),
        Some(&failing),
        None,
    )
    .await;
    assert!(
        !failed.complete,
        "a failed marking must leave the pass incomplete"
    );

    // Nothing serving on the node (still offline with the heartbeat the
    // failover saw; both guarded updates touch no row and nothing is lost):
    // the pass stays complete.
    let empty = manager(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![node.clone()]])
            .append_exec_results([
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                },
            ])
            .append_query_results([Vec::<temps_entities::external_services::Model>::new()])
            .append_query_results([Vec::<temps_entities::service_members::Model>::new()]),
    );
    let mut settled = pass(true);
    settle_failover_pass(
        &node,
        &mut settled,
        &FakeTargets::default(),
        &mut HashSet::new(),
        Some(&empty),
        None,
    )
    .await;
    assert!(settled.complete);

    // Without a service manager the pass is untouched.
    let mut untouched = pass(true);
    settle_failover_pass(
        &node,
        &mut untouched,
        &FakeTargets::default(),
        &mut HashSet::new(),
        None,
        None,
    )
    .await;
    assert!(untouched.complete);
}

/// Raise the alarm of one lost standalone service with no open lost-node
/// alarm, the cooldown query answering `in_cooldown` matching alarms, and an
/// insert answering when it gets that far. Returns whether the pass recorded
/// it and the statements it ran.
async fn raise_with_cooldown_count(in_cooldown: i64) -> (bool, Vec<String>) {
    let mut down = inserted(31);
    down.alarm_type = "external_service_down".to_string();
    down.service_id = Some(11);
    let db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            // No open lost-node alarm of either type.
            .append_query_results([Vec::<temps_entities::alarms::Model>::new()])
            .append_query_results([Vec::<temps_entities::alarms::Model>::new()])
            .append_query_results([[std::collections::BTreeMap::from([(
                "num_items",
                sea_orm::Value::BigInt(Some(in_cooldown)),
            )])]])
            .append_query_results([vec![down]])
            .into_connection(),
    );
    let alarms = std::sync::Arc::new(AlarmService::new(
        db.clone(),
        std::sync::Arc::new(NoNotifications),
        std::sync::Arc::new(NoQueue),
    ));
    let lost = [temps_providers::ServiceOnLostNode {
        service_id: 11,
        service_name: "orders-db".to_string(),
        service_type: "postgres".to_string(),
        member_container: None,
        member_is_monitor: false,
        project_id: Some(3),
    }];
    let recorded =
        lost_node_services::raise_lost_service_alarms(4, "worker-4", None, &lost, &alarms).await;
    drop(alarms);
    let statements = std::sync::Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log()
        .into_iter()
        .flat_map(|transaction| {
            transaction
                .statements()
                .iter()
                .map(|statement| statement.sql.clone())
                .collect::<Vec<_>>()
        })
        .collect();
    (recorded, statements)
}

/// CodeRabbit on #2287: a lost-node alarm suppressed by the cooldown or a
/// silence of another alarm of the same scope (an ordinary down alarm of
/// the service) was not recorded, so the pass is retried until it is. The
/// control shows the same lookups reach the cooldown query and insert when
/// nothing suppresses the alarm.
#[tokio::test]
async fn a_suppressed_lost_service_alarm_leaves_the_pass_to_retry() {
    let (recorded, statements) = raise_with_cooldown_count(1).await;
    assert!(!recorded, "a suppressed alarm was not recorded");
    assert_eq!(statements.len(), 3, "{statements:#?}");
    assert!(
        statements[2].starts_with("SELECT COUNT(*)") && statements[2].contains("fired_at"),
        "the third statement is the cooldown query: {statements:#?}"
    );
    assert!(
        !statements.iter().any(|sql| sql.contains("INSERT")),
        "nothing was inserted: {statements:#?}"
    );

    let (recorded, statements) = raise_with_cooldown_count(0).await;
    assert!(recorded, "an alarm out of cooldown is recorded");
    assert!(
        statements[2].starts_with("SELECT COUNT(*)"),
        "{statements:#?}"
    );
    assert!(
        statements
            .get(3)
            .is_some_and(|sql| sql.starts_with("INSERT INTO \"alarms\"")),
        "{statements:#?}"
    );
}

/// CodeRabbit on #2287: a node failed over before this process started
/// (by a version that did not mark its managed services) is not failed over
/// again, so its services are reconciled once at startup without moving
/// any workload; a failed read is retried.
#[tokio::test]
async fn nodes_failed_over_before_startup_have_their_services_marked() {
    let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
        println!("Docker client configuration unavailable, skipping");
        return;
    };
    let mut stamped = make_node(4, "worker-4", "offline", 600);
    stamped.failover_at = Some(chrono::Utc::now());
    let services_db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![stamped.clone()]])
            .append_exec_results([
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                },
            ])
            .append_query_results([Vec::<temps_entities::external_services::Model>::new()])
            .append_query_results([Vec::<temps_entities::service_members::Model>::new()])
            .into_connection(),
    );
    let manager = temps_providers::ExternalServiceManager::new(
        services_db.clone(),
        std::sync::Arc::new(temps_core::EncryptionService::new_from_password(
            "reconcile-test",
        )),
        std::sync::Arc::new(docker),
        std::sync::Arc::new(temps_providers::DnsRegistry::new(services_db.clone())),
    );
    let nodes_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![stamped]])
        .into_connection();
    assert!(
        lost_node_services::reconcile_failed_over_node_services(&nodes_db, &manager, None).await
    );
    let listed = format!("{:?}", nodes_db.into_transaction_log());
    assert!(
        listed.contains("failover_at") && listed.contains("IS NOT NULL"),
        "only failed-over nodes: {listed}"
    );
    // A stamped node drained since, without coming back, is reconciled too.
    for status in ["offline", "draining", "drained"] {
        assert!(listed.contains(status), "{status}: {listed}");
    }
    drop(manager);
    let marked = format!(
        "{:?}",
        std::sync::Arc::try_unwrap(services_db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log()
    );
    assert!(
        marked.contains("UPDATE \\\"external_services\\\""),
        "the node's services were marked: {marked}"
    );

    let failing = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
        .into_connection();
    let unused = temps_providers::ExternalServiceManager::new(
        std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
        std::sync::Arc::new(temps_core::EncryptionService::new_from_password(
            "reconcile-test",
        )),
        std::sync::Arc::new(bollard::Docker::connect_with_local_defaults().expect("checked above")),
        std::sync::Arc::new(temps_providers::DnsRegistry::new(std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ))),
    );
    assert!(
        !lost_node_services::reconcile_failed_over_node_services(&failing, &unused, None).await,
        "a failed read is retried next tick"
    );
}

/// CodeRabbit on #2287: a drained node that stops sending heartbeats is
/// never failed over, so each tick marks its managed services lost itself,
/// without moving any workload; a failed read is reported for a retry.
#[tokio::test]
async fn silent_drained_nodes_have_their_services_marked() {
    let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
        println!("Docker client configuration unavailable, skipping");
        return;
    };
    let silent = make_node(6, "worker-6", "drained", 600);
    let services_db = std::sync::Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![silent.clone()]])
            .append_exec_results([
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                },
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 0,
                },
            ])
            .append_query_results([Vec::<temps_entities::external_services::Model>::new()])
            .append_query_results([Vec::<temps_entities::service_members::Model>::new()])
            .into_connection(),
    );
    let manager = temps_providers::ExternalServiceManager::new(
        services_db.clone(),
        std::sync::Arc::new(temps_core::EncryptionService::new_from_password(
            "silent-drained-test",
        )),
        std::sync::Arc::new(docker),
        std::sync::Arc::new(temps_providers::DnsRegistry::new(services_db.clone())),
    );
    let watched_long_enough = chrono::Utc::now() - chrono::Duration::minutes(10);

    // Greptile on #2287: right after the control plane starts watching, a
    // healthy node's stored heartbeat can still be old, so nothing is read
    // or marked until the whole heartbeat window has been watched.
    let not_yet = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
    assert_eq!(
        lost_node_services::mark_services_on_silent_drained_nodes(
            &not_yet,
            &manager,
            None,
            chrono::Utc::now() - chrono::Duration::seconds(30),
        )
        .await,
        0
    );
    assert!(
        not_yet.into_transaction_log().is_empty(),
        "no node is judged silent within the observation window"
    );

    let nodes_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![silent]])
        .into_connection();
    assert_eq!(
        lost_node_services::mark_services_on_silent_drained_nodes(
            &nodes_db,
            &manager,
            None,
            watched_long_enough,
        )
        .await,
        0
    );
    let listed = format!("{:?}", nodes_db.into_transaction_log());
    for part in [
        "drained",
        "\\\"failover_at\\\" IS NULL",
        "\\\"last_heartbeat\\\" IS NULL",
        "\\\"last_heartbeat\\\" <",
    ] {
        assert!(listed.contains(part), "{part}: {listed}");
    }
    drop(manager);
    let marked = format!(
        "{:?}",
        std::sync::Arc::try_unwrap(services_db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log()
    );
    assert!(
        marked.contains("UPDATE \\\"external_services\\\""),
        "the node's services were marked: {marked}"
    );

    let failing = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
        .into_connection();
    let unused = temps_providers::ExternalServiceManager::new(
        std::sync::Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection()),
        std::sync::Arc::new(temps_core::EncryptionService::new_from_password(
            "silent-drained-test",
        )),
        std::sync::Arc::new(bollard::Docker::connect_with_local_defaults().expect("checked above")),
        std::sync::Arc::new(temps_providers::DnsRegistry::new(std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ))),
    );
    assert_eq!(
        lost_node_services::mark_services_on_silent_drained_nodes(
            &failing,
            &unused,
            None,
            watched_long_enough,
        )
        .await,
        1,
        "a failed read is retried next tick"
    );
}

/// Against Postgres: what closes the alarm that failover left an environment
/// below its replica count. Only a deployment that restores the replica count,
/// or an operator, closes it; the failed node coming back does not.
mod capacity_alarm_lifecycle {
    use super::*;
    use sea_orm::{ActiveModelTrait, Set};
    use temps_core::DeploymentSucceededJob;
    use temps_entities::deployment_config::DeploymentConfigSnapshot;
    use temps_entities::{alarms, deployment_containers, deployments, environments, projects};
    use temps_test_utils::TestDatabase;

    use crate::services::FailoverRecoveryAlarms;

    struct Fixture {
        _test_db: TestDatabase,
        db: std::sync::Arc<DatabaseConnection>,
        alarms: std::sync::Arc<AlarmService>,
        project_id: i32,
        environment_id: i32,
        node_id: i32,
        /// The deployment the node's failure left one replica short of two.
        short_id: i32,
        alarm_id: i32,
    }

    impl Fixture {
        /// A new deployment of the environment that asks for `replicas` and
        /// runs `running` of them.
        async fn deployment(
            &self,
            slug: &str,
            replicas: i32,
            running: usize,
        ) -> deployments::Model {
            let deployment = deployments::ActiveModel {
                project_id: Set(self.project_id),
                environment_id: Set(self.environment_id),
                slug: Set(slug.to_string()),
                state: Set("completed".to_string()),
                metadata: Set(Some(deployments::DeploymentMetadata::default())),
                deployment_config: Set(Some(DeploymentConfigSnapshot {
                    replicas,
                    ..Default::default()
                })),
                created_at: Set(chrono::Utc::now()),
                updated_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .unwrap();
            for replica in 0..running {
                self.replica(deployment.id, &format!("{slug}-{replica}"), None)
                    .await;
            }
            deployment
        }

        async fn replica(&self, deployment_id: i32, name: &str, node_id: Option<i32>) {
            deployment_containers::ActiveModel {
                deployment_id: Set(deployment_id),
                node_id: Set(node_id),
                container_id: Set(name.to_string()),
                container_name: Set(name.to_string()),
                container_port: Set(Some(8080)),
                status: Set(Some("running".to_string())),
                created_at: Set(chrono::Utc::now()),
                deployed_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .unwrap();
        }

        async fn serve(&self, deployment_id: i32) {
            environments::ActiveModel {
                id: Set(self.environment_id),
                current_deployment_id: Set(Some(deployment_id)),
                ..Default::default()
            }
            .update(self.db.as_ref())
            .await
            .unwrap();
        }

        async fn succeeded(&self, deployment_id: i32) {
            FailoverRecoveryAlarms::new(self.db.clone(), self.alarms.clone())
                .on_deployment_succeeded(&DeploymentSucceededJob {
                    deployment_id,
                    project_id: self.project_id,
                    environment_id: self.environment_id,
                    environment_name: "production".to_string(),
                    commit_sha: None,
                    url: None,
                    health_check_path: None,
                })
                .await
                .unwrap();
        }

        async fn status(&self) -> String {
            alarms::Entity::find_by_id(self.alarm_id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .expect("the alarm row")
                .status
        }
    }

    /// Node `worker-2` failed with one of the two replicas of the deployment
    /// the environment serves, which cannot be re-created; the failover
    /// raised the alarm that the environment is below its replica count.
    async fn fixture() -> Option<Fixture> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(e) => {
                println!("Postgres not available, skipping: {e}");
                return None;
            }
        };
        let db = test_db.connection_arc();
        let alarms = std::sync::Arc::new(AlarmService::new(
            db.clone(),
            std::sync::Arc::new(NoNotifications),
            std::sync::Arc::new(NoQueue),
        ));
        let project = projects::ActiveModel {
            name: Set("Capacity".to_string()),
            slug: Set("capacity".to_string()),
            repo_owner: Set("owner".to_string()),
            repo_name: Set("repo".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/".to_string()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".to_string()),
            slug: Set("production".to_string()),
            host: Set("app.example.com".to_string()),
            subdomain: Set("app.example.com".to_string()),
            upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let node = nodes::ActiveModel {
            name: Set("worker-2".to_string()),
            token_hash: Set("unused".to_string()),
            address: Set("https://127.0.0.1:1".to_string()),
            private_address: Set("127.0.0.1".to_string()),
            role: Set("worker".to_string()),
            status: Set("active".to_string()),
            labels: Set(serde_json::json!({})),
            capacity: Set(serde_json::json!({})),
            dns_resolver_consecutive_failures: Set(0),
            public_ingress_enabled: Set(false),
            public_ingress_unsupported_reasons: Set(serde_json::json!([])),
            created_at: Set(chrono::Utc::now()),
            updated_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap();
        let mut fixture = Fixture {
            _test_db: test_db,
            db,
            alarms,
            project_id: project.id,
            environment_id: environment.id,
            node_id: node.id,
            short_id: 0,
            alarm_id: 0,
        };
        fixture.short_id = fixture.deployment("short", 2, 1).await.id;
        fixture.serve(fixture.short_id).await;
        let short = UnderReplicated {
            project_id: project.id,
            environment_id: environment.id,
            deployment_id: fixture.short_id,
            lost: 1,
            reason: "it records no Git repository, image reference or uploaded source bundle"
                .to_string(),
            serving: ReplicaServing::Serving { replicas: 1 },
        };
        fixture.alarm_id = fixture
            .alarms
            .fire_alarm(under_replicated_alarm(&short, node.id, "worker-2"))
            .await
            .unwrap()
            .expect("the capacity alarm is raised");
        Some(fixture)
    }

    /// The failed node heartbeats again and its replica is back in routing.
    /// The node's recovery closes its own outage alarms, not this one: the
    /// replica count is restored only by a deployment.
    #[tokio::test]
    async fn a_recovered_node_back_in_routing_does_not_close_the_capacity_alarm() {
        let Some(fixture) = fixture().await else {
            return;
        };
        fixture
            .replica(fixture.short_id, "short-back", Some(fixture.node_id))
            .await;
        notify_node_recovered(fixture.node_id, "worker-2", &fixture.alarms).await;
        temps_nodes::services::node_health::close_recovered_node_alarms(
            fixture.db.as_ref(),
            &fixture.alarms,
        )
        .await;
        assert_eq!(fixture.status().await, "firing");
    }

    /// A redeploy succeeds, but by the time its success is read the
    /// environment was rolled back to the deployment still short of its
    /// replica count: the alarm stays open. So does a deployment that
    /// succeeded without all its replicas running.
    #[tokio::test]
    async fn a_redeploy_then_rollback_leaves_the_capacity_alarm_open_while_under_count() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let redeploy = fixture.deployment("redeploy", 2, 2).await;
        fixture.serve(redeploy.id).await;
        fixture.serve(fixture.short_id).await;
        fixture.succeeded(redeploy.id).await;
        assert_eq!(fixture.status().await, "firing", "rolled back while short");

        let partial = fixture.deployment("partial", 2, 1).await;
        fixture.serve(partial.id).await;
        fixture.succeeded(partial.id).await;
        assert_eq!(fixture.status().await, "firing", "one replica of two runs");
    }

    /// A deployment the environment serves with every replica it asked for
    /// restores the replica count: the alarm closes.
    #[tokio::test]
    async fn a_deployment_that_restores_the_replica_count_closes_the_capacity_alarm() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let redeploy = fixture.deployment("redeploy", 2, 2).await;
        fixture.serve(redeploy.id).await;
        fixture.succeeded(redeploy.id).await;
        assert_eq!(fixture.status().await, "resolved");
    }

    /// An operator who resolves it (`POST .../alarms/{id}/resolve`) closes it.
    #[tokio::test]
    async fn an_operator_resolve_closes_the_capacity_alarm() {
        let Some(fixture) = fixture().await else {
            return;
        };
        fixture
            .alarms
            .resolve_alarm(fixture.alarm_id, Some(fixture.project_id))
            .await
            .unwrap();
        assert_eq!(fixture.status().await, "resolved");
    }
}
