// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for multinode deployment scheduling and reconciliation.
//!
//! These tests verify the complete flow:
//! 1. Node registration and heartbeat processing
//! 2. Replica scheduling across multiple nodes
//! 3. Container reconciliation after agent reconnect
//! 4. Failover when nodes go offline
//! 5. Drain operation with container migration
//!
//! Tests use MockDatabase and do NOT require Docker.

use sea_orm::{DatabaseBackend, MockDatabase};
use std::sync::Arc;
use temps_entities::{compose_placements, deployment_containers, deployments, environments, nodes};

use temps_deployments::services::node_scheduler::{NodeAssignment, NodeScheduler};
use temps_deployments::services::node_service::{HeartbeatRequest, NodeService};

fn make_node(id: i32, name: &str, status: &str, heartbeat_age_secs: i64) -> nodes::Model {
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
        capacity: serde_json::json!({
            "cpu_percent": 30.0,
            "memory_used_bytes": 2_000_000_000u64,
            "memory_total_bytes": 8_000_000_000u64,
        }),
        edge_public_key: None,
        compute_cidr: None,
        underlay_address: None,
        mesh_wg_public_key: None,
        mesh_wg_endpoint: None,
        mesh_wg_address: None,
        failover_at: None,
        drain_requested_at: None,
        last_heartbeat: Some(chrono::Utc::now() - chrono::Duration::seconds(heartbeat_age_secs)),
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

fn make_container(
    id: i32,
    deployment_id: i32,
    node_id: i32,
    container_id: &str,
) -> deployment_containers::Model {
    deployment_containers::Model {
        id,
        deployment_id,
        container_id: container_id.to_string(),
        container_name: format!("app-{}", id),
        container_port: Some(8080),
        health_state: "unknown".to_string(),
        health_checked_at: None,
        health_detail: None,
        host_port: Some(30000 + id),
        image_name: Some("myapp:latest".to_string()),
        status: Some("running".to_string()),
        service_name: None,
        created_at: chrono::Utc::now(),
        deployed_at: chrono::Utc::now(),
        ready_at: Some(chrono::Utc::now()),
        deleted_at: None,
        node_id: Some(node_id),
        exit_code: None,
        exit_reason: None,
        oom_killed: None,
        error_message: None,
        finished_at: None,
        started_at: None,
        cpu_limit_cores: None,
        port_bindings: None,
    }
}

fn make_deployment(id: i32, project_id: i32, environment_id: i32) -> deployments::Model {
    deployments::Model {
        id,
        project_id,
        environment_id,
        slug: format!("deploy-{}", id),
        state: "deployed".to_string(),
        metadata: None,
        deploying_at: None,
        ready_at: None,
        started_at: Some(chrono::Utc::now()),
        finished_at: Some(chrono::Utc::now()),
        context_vars: None,
        branch_ref: Some("main".to_string()),
        tag_ref: None,
        commit_sha: None,
        commit_message: None,
        commit_author: None,
        commit_json: None,
        cancelled_reason: None,
        static_dir_location: None,
        screenshot_location: None,
        image_name: None,
        deployment_config: None,
        promoted_from_deployment_id: None,
        upload_request_id: None,
        docker_socket_mounted: false,
        runs_as_root: false,
        image_user: None,
        resolved_image: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn make_environment(
    id: i32,
    project_id: i32,
    current_deployment_id: Option<i32>,
) -> environments::Model {
    environments::Model {
        id,
        name: format!("environment-{id}"),
        slug: format!("environment-{id}"),
        subdomain: format!("environment-{id}.example.com"),
        last_deployment: None,
        host: format!("environment-{id}.example.com"),
        upstreams: Default::default(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        project_id,
        current_deployment_id,
        branch: Some("main".to_string()),
        deleted_at: None,
        deployment_config: None,
        is_preview: false,
        protected: false,
        sleeping: false,
        attack_mode: None,
        shield_mode: None,
        shield_exempt_paths: Default::default(),
        force_https: None,
        last_activity_at: None,
        ingress_mode: Default::default(),
        egress_recording: false,
        credential_delivery: Default::default(),
        workload_mode: Default::default(),
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Scheduling Integration Tests
// ═══════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn test_schedule_replicas_across_multiple_nodes() {
    // 3 active worker nodes, schedule 3 replicas
    let nodes = vec![
        make_node(1, "worker-1", "active", 10),
        make_node(2, "worker-2", "active", 10),
        make_node(3, "worker-3", "active", 10),
    ];

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![nodes])
        .into_connection();

    let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))));
    let assignments = scheduler
        .schedule_replicas(3, None, None, false)
        .await
        .unwrap();

    assert_eq!(assignments.len(), 3);
    // With 3 workers + local, should have at least some remote assignments
    let has_remote = assignments
        .iter()
        .any(|a| matches!(a, NodeAssignment::Remote { .. }));
    assert!(
        has_remote,
        "Should assign at least some replicas to remote nodes"
    );
}

#[tokio::test]
async fn test_scheduling_excludes_offline_nodes() {
    // Only active nodes returned by list_active (offline filtered by query)
    let nodes = vec![
        make_node(1, "worker-1", "active", 10),
        make_node(3, "worker-3", "active", 10),
    ];

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![nodes])
        .into_connection();

    let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))));
    let assignments = scheduler
        .schedule_replicas(4, None, None, false)
        .await
        .unwrap();

    // Node 2 (offline) should never appear since list_active filters it
    for assignment in &assignments {
        if let NodeAssignment::Remote { node_id, .. } = assignment {
            assert_ne!(*node_id, 2, "Offline node should not receive assignments");
        }
    }
}

#[tokio::test]
async fn test_scheduling_with_label_selectors() {
    // Two nodes, only one matches label selector
    let mut gpu_node = make_node(1, "gpu-worker", "active", 10);
    gpu_node.labels = serde_json::json!({"gpu": "true", "region": "us"});

    let mut cpu_node = make_node(2, "cpu-worker", "active", 10);
    cpu_node.labels = serde_json::json!({"region": "us"});

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![gpu_node, cpu_node]])
        .into_connection();

    let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))));
    let labels = serde_json::json!({"gpu": "true"});
    let assignments = scheduler
        .schedule_replicas(2, Some(&labels), None, false)
        .await
        .unwrap();

    for assignment in &assignments {
        if let NodeAssignment::Remote { node_id, .. } = assignment {
            assert_eq!(*node_id, 1, "Only GPU node should match label selector");
        }
    }
}

#[tokio::test]
async fn test_scheduling_falls_back_to_local_when_no_workers() {
    // No worker nodes returned
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<nodes::Model>::new()])
        .into_connection();

    let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))));
    let assignments = scheduler
        .schedule_replicas(3, None, None, false)
        .await
        .unwrap();

    assert_eq!(assignments.len(), 3);
    for assignment in &assignments {
        assert!(
            matches!(assignment, NodeAssignment::Local),
            "Should fall back to local when no workers available"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Reconciliation Integration Tests
// ═══════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn test_reconcile_after_agent_crash_removes_ghost_records() {
    // DB has 3 containers but agent only has 2
    let c1 = make_container(1, 10, 5, "real-container-1");
    let c2 = make_container(2, 10, 5, "real-container-2");
    let c3 = make_container(3, 11, 5, "ghost-container-3");

    let mut c3_updated = c3.clone();
    c3_updated.status = Some("removed".to_string());
    c3_updated.deleted_at = Some(chrono::Utc::now());

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![c1, c2, c3]])
        .append_query_results(vec![vec![c3_updated]])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let actual = vec![
        "real-container-1".to_string(),
        "real-container-2".to_string(),
    ];

    let stale = service.reconcile_containers(5, &actual).await.unwrap();
    assert_eq!(stale, 1, "Should mark exactly 1 ghost container as deleted");
}

#[tokio::test]
async fn test_reconcile_agent_has_extra_containers_no_op() {
    // Agent reports containers not in DB — reconcile only cleans DB side
    let c1 = make_container(1, 10, 5, "known-container");

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![c1]])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let actual = vec![
        "known-container".to_string(),
        "extra-docker-container".to_string(),
    ];

    let stale = service.reconcile_containers(5, &actual).await.unwrap();
    assert_eq!(
        stale, 0,
        "Extra Docker containers should not cause DB changes"
    );
}

// ═══════════════════════════════════════════════════════════════════════
// Failover Integration Tests
// ═══════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn test_health_check_marks_stale_nodes_offline() {
    use temps_deployments::jobs::node_health_check::check_node_health;

    let stale_node = make_node(1, "worker-1", "active", 120);
    let mut offline_node = stale_node.clone();
    offline_node.status = "offline".to_string();

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![stale_node.clone()]])
        .into_connection();

    let service_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![stale_node]])
        .append_query_results(vec![vec![offline_node]])
        .into_connection();

    let node_service = NodeService::new(Arc::new(service_db));
    let marked = check_node_health(
        &node_service,
        &db,
        chrono::Utc::now() - chrono::Duration::days(1),
    )
    .await;

    assert_eq!(marked, vec![1], "Stale node should be marked offline");
}

#[tokio::test]
async fn test_health_check_ignores_fresh_nodes() {
    use temps_deployments::jobs::node_health_check::check_node_health;

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<nodes::Model>::new()])
        .into_connection();

    let service_db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
    let node_service = NodeService::new(Arc::new(service_db));

    let marked = check_node_health(
        &node_service,
        &db,
        chrono::Utc::now() - chrono::Duration::days(1),
    )
    .await;
    assert!(
        marked.is_empty(),
        "Fresh nodes should not be marked offline"
    );
}

// ═══════════════════════════════════════════════════════════════════════
// Drain Integration Tests
// ═══════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn test_drain_complete_transitions_status() {
    let draining = make_node(1, "worker-1", "draining", 10);

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![draining]])
        .append_query_results(vec![Vec::<deployment_containers::Model>::new()])
        .append_exec_results(vec![sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let complete = service.check_drain_complete(1).await.unwrap();
    assert!(
        complete,
        "Drain should be complete when no containers remain"
    );
}

#[tokio::test]
async fn test_drain_not_complete_with_remaining_containers() {
    let draining = make_node(1, "worker-1", "draining", 10);
    let container = make_container(1, 10, 1, "still-running");

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![draining]])
        .append_query_results(vec![vec![container]])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let complete = service.check_drain_complete(1).await.unwrap();
    assert!(
        !complete,
        "Drain should not be complete while containers remain"
    );
}

// ═══════════════════════════════════════════════════════════════════════
// Heartbeat Lifecycle Integration Tests
// ═══════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn test_heartbeat_reactivates_offline_node() {
    let offline = make_node(1, "worker-1", "offline", 100);
    let mut reactivated = offline.clone();
    reactivated.status = "active".to_string();

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![offline]])
        .append_query_results(vec![vec![reactivated]])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let result = service
        .heartbeat(
            1,
            HeartbeatRequest {
                deployments_without_resolver: None,
                architecture: None,
                capacity: serde_json::json!({"cpu_percent": 25}),
                labels: None,
                dns_resolver: None,
                docker_socket_projects: None,
                overlay: None,
                occupied_ranges: None,
                overlay_vxlan_vni: None,
                public_ingress: None,
            },
        )
        .await;

    assert!(result.is_ok(), "Heartbeat should reactivate offline node");
}

#[tokio::test]
async fn test_heartbeat_preserves_draining_status() {
    let draining = make_node(1, "worker-1", "draining", 10);
    let still_draining = draining.clone();

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![draining]])
        .append_query_results(vec![vec![still_draining]])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let result = service
        .heartbeat(
            1,
            HeartbeatRequest {
                deployments_without_resolver: None,
                architecture: None,
                capacity: serde_json::json!({"cpu_percent": 25}),
                labels: None,
                dns_resolver: None,
                docker_socket_projects: None,
                overlay: None,
                occupied_ranges: None,
                overlay_vxlan_vni: None,
                public_ingress: None,
            },
        )
        .await;

    assert!(
        result.is_ok(),
        "Heartbeat should succeed without changing draining status"
    );
}

// ═══════════════════════════════════════════════════════════════════════
// Affected Deployments Integration Tests
// ═══════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn test_affected_deployments_identifies_needs_redeploy() {
    // Deployment 10: all 2 replicas on node 5, and it's the environment's
    // current deployment → needs redeploy
    // Deployment 20: 1 of 3 replicas on node 5 → does NOT need redeploy
    let c1 = make_container(1, 10, 5, "c1");
    let c2 = make_container(2, 10, 5, "c2");
    let c3 = make_container(3, 20, 5, "c3");

    let d1 = make_deployment(10, 100, 200);
    let d2 = make_deployment(20, 100, 201);

    // Deployment 10 is the environment's canonical serving deployment.
    let e1 = make_environment(200, 100, Some(10));
    let e2 = make_environment(201, 100, Some(20));

    let c4 = make_container(4, 20, 6, "c4");
    let c5 = make_container(5, 20, 7, "c5");

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![c1.clone(), c2.clone(), c3.clone()]])
        .append_query_results(vec![vec![d1, d2]])
        // No Compose stack is pinned to node 5, so both may fail over.
        .append_query_results(vec![Vec::<compose_placements::Model>::new()])
        .append_query_results(vec![vec![e1, e2]])
        .append_query_results(vec![vec![c1, c2, c3, c4, c5]])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let affected = service.affected_deployments(5).await.unwrap();

    let dep10 = affected.iter().find(|d| d.deployment_id == 10).unwrap();
    assert!(
        dep10.needs_redeploy(),
        "All replicas on node 5 → needs redeploy"
    );

    let dep20 = affected.iter().find(|d| d.deployment_id == 20).unwrap();
    assert!(
        !dep20.needs_redeploy(),
        "Has replicas on other nodes → no redeploy"
    );
}

// ── Heterogeneous clusters (multi-architecture) ──────────────────────────

/// A worker that reports `linux/arm64` must have it recorded, so the
/// scheduler can tell later whether an image will run there. Before this,
/// the architecture was never known and an amd64 image was shipped to arm64
/// nodes, where the container died with `exec format error`.
#[tokio::test]
async fn test_heartbeat_records_reported_architecture() {
    let node = make_node(1, "worker-arm", "active", 5);
    let mut updated = node.clone();
    updated.architecture = Some("linux/arm64".to_string());

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![node]])
        .append_query_results(vec![vec![updated]])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let result = service
        .heartbeat(
            1,
            HeartbeatRequest {
                deployments_without_resolver: None,
                architecture: Some("linux/arm64".to_string()),
                capacity: serde_json::json!({"cpu_percent": 10}),
                labels: None,
                dns_resolver: None,
                docker_socket_projects: None,
                overlay: None,
                occupied_ranges: None,
                overlay_vxlan_vni: None,
                public_ingress: None,
            },
        )
        .await;

    assert!(
        result.is_ok(),
        "heartbeat carrying an architecture must succeed"
    );
}

/// An agent too old to report a platform must not erase one we already
/// learned — otherwise a mixed fleet would flip a known node back to
/// "unknown" on every beat from the older agent.
#[tokio::test]
async fn test_heartbeat_without_architecture_keeps_the_stored_one() {
    let mut node = make_node(1, "worker-arm", "active", 5);
    node.architecture = Some("linux/arm64".to_string());
    let unchanged = node.clone();

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![node]])
        .append_query_results(vec![vec![unchanged]])
        .into_connection();

    let service = NodeService::new(Arc::new(db));
    let result = service
        .heartbeat(
            1,
            HeartbeatRequest {
                deployments_without_resolver: None,
                architecture: None,
                capacity: serde_json::json!({"cpu_percent": 10}),
                labels: None,
                dns_resolver: None,
                docker_socket_projects: None,
                overlay: None,
                occupied_ranges: None,
                overlay_vxlan_vni: None,
                public_ingress: None,
            },
        )
        .await;

    assert!(result.is_ok());
}

/// End-to-end placement on a mixed fleet: an amd64-only image goes to the
/// amd64 worker and the control plane, never to the arm64 one.
#[tokio::test]
async fn test_mixed_fleet_places_amd64_image_only_on_amd64_nodes() {
    let mut arm = make_node(1, "worker-arm", "active", 5);
    arm.architecture = Some("linux/arm64".to_string());
    let mut amd = make_node(2, "worker-amd", "active", 5);
    amd.architecture = Some("linux/amd64".to_string());

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![arm, amd]])
        .into_connection();

    let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
        .with_local_platform("linux/amd64");

    let assignments = scheduler
        .schedule_replicas_excluding(6, None, None, false, &[], &["linux/amd64".to_string()])
        .await
        .unwrap()
        .assignments;

    assert_eq!(assignments.len(), 6);
    for assignment in &assignments {
        match assignment {
            NodeAssignment::Local => {}
            NodeAssignment::Remote {
                node_id, platform, ..
            } => {
                assert_eq!(*node_id, 2, "only the amd64 worker may host this image");
                assert_eq!(platform.as_deref(), Some("linux/amd64"));
            }
        }
    }
}

/// A cluster that spans two architectures must build both images, with the
/// control plane's own platform first (it keeps the unsuffixed tag).
#[tokio::test]
async fn test_mixed_fleet_requires_a_build_per_architecture() {
    let mut arm = make_node(1, "worker-arm", "active", 5);
    arm.architecture = Some("linux/arm64".to_string());
    let mut amd = make_node(2, "worker-amd", "active", 5);
    amd.architecture = Some("linux/amd64".to_string());

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![vec![arm, amd]])
        .into_connection();

    let scheduler = NodeScheduler::new(Arc::new(NodeService::new(Arc::new(db))))
        .with_local_platform("linux/amd64");

    let platforms = scheduler
        .required_build_platforms(None, None)
        .await
        .unwrap();
    assert_eq!(platforms, vec!["linux/amd64", "linux/arm64"]);
}
