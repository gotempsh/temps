// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::externalsvc::{ClusterMemberResult, ClusterMemberSpec};
use crate::services::test_support::*;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, QueryOrder, Set};
use std::collections::BTreeSet;
use std::sync::Arc;
use temps_entities::{nodes, service_members, settings};

/// Regression for the FQDN-vs-container-name fix that determines every
/// local cluster's injected `POSTGRES_URL`: a cluster with any remote
/// member must use the `*.temps.local` FQDN (container names can't
/// cross a Docker-host boundary), while an all-local cluster must keep
/// the plain container name (the FQDN only resolves once the
/// experimental, off-by-default `cluster_dns.enabled` resolver wiring
/// is on, which broke every single-host cluster by default before this
/// fix).
/// The agent reports Docker's health with `{:?}` (`HEALTHY`), the local
/// inspect with `Display` (`healthy`); both must count as ready, and a
/// member without a health check is ready once it runs.
#[test]
fn member_container_ready_accepts_every_health_spelling() {
    assert!(member_container_ready(true, None));
    assert!(member_container_ready(true, Some("HEALTHY")));
    assert!(member_container_ready(true, Some("healthy")));
    assert!(member_container_ready(true, Some("\"HEALTHY\"")));
    assert!(member_container_ready(true, Some("NONE")));
    assert!(member_container_ready(true, Some("")));
}

#[test]
fn member_container_ready_waits_for_start_and_health() {
    assert!(!member_container_ready(false, None));
    assert!(!member_container_ready(false, Some("HEALTHY")));
    assert!(!member_container_ready(true, Some("STARTING")));
    assert!(!member_container_ready(true, Some("unhealthy")));
}

#[test]
fn resolve_member_hostname_prefers_fqdn_only_when_cluster_spans_hosts() {
    assert_eq!(
        ExternalServiceManager::resolve_member_hostname(
            true,
            "orders-1.orders.temps.local",
            "orders-postgres-1",
        ),
        "orders-1.orders.temps.local",
        "a cluster with any remote member must use the FQDN"
    );
    assert_eq!(
        ExternalServiceManager::resolve_member_hostname(
            false,
            "orders-1.orders.temps.local",
            "orders-postgres-1",
        ),
        "orders-postgres-1",
        "an all-local cluster must keep the plain container name"
    );
}

/// `add_cluster_member`'s monitor-reachability decision must be driven
/// by the actual topology of *this* add, not by a persisted string
/// (`monitor.hostname`) that only reflects the cluster's topology at
/// *creation* time and is never retroactively recomputed. In
/// particular: adding the cluster's first-ever remote member to a
/// previously all-local cluster must not hand that new member the
/// monitor's plain Docker container name (unreachable cross-host).
#[test]
fn monitor_reachability_for_add_derives_from_actual_add_topology() {
    assert_eq!(
        ExternalServiceManager::monitor_reachability_for_add(None, None),
        MonitorReachability::SameHost,
        "monitor and new member both local -> same Docker host"
    );
    assert_eq!(
        ExternalServiceManager::monitor_reachability_for_add(None, Some(7)),
        MonitorReachability::LocalControlPlane,
        "monitor local but the member being added is remote -> needs \
             the control plane's own private IP, not the monitor's \
             container name"
    );
    assert_eq!(
        ExternalServiceManager::monitor_reachability_for_add(Some(3), None),
        MonitorReachability::MonitorNode(3),
        "monitor itself is remote -> always its node's private address"
    );
    assert_eq!(
        ExternalServiceManager::monitor_reachability_for_add(Some(3), Some(7)),
        MonitorReachability::MonitorNode(3),
        "monitor remote and new member remote (possibly different \
             nodes) -> still the monitor's own node address"
    );
}

fn node_with_overlay(id: i32, status: Option<&str>, error: Option<&str>) -> nodes::Model {
    nodes::Model {
        overlay_status: status.map(str::to_owned),
        overlay_last_error: error.map(str::to_owned),
        ..nodes_test_model(id)
    }
}

/// ADR 056: a cluster that spans hosts is refused on a node whose
/// cross-node overlay is unavailable, naming it and its cause; a
/// single-host cluster and a node that never reported are not.
#[tokio::test]
async fn a_multi_host_cluster_is_refused_on_a_node_without_the_overlay() {
    let cause = "overlay subnet 10.202.0.0/24 overlaps Docker network 'shop_default'";
    let down = node_with_overlay(3, Some("unavailable"), Some(cause));

    let db = db_with_nodes(vec![down.clone()]);
    let err = ExternalServiceManager::resolve_member_placement(
        &db,
        1,
        &[member("monitor", None), member("replica", Some(3))],
    )
    .await
    .expect_err("a member across hosts needs the overlay");
    let message = err.to_string();
    assert!(message.contains("'worker-3'"), "{message}");
    assert!(message.contains("shop_default"), "{message}");

    // Every member on that one node: no cross-host traffic, allowed.
    let db = db_with_nodes(vec![down.clone()]);
    ExternalServiceManager::resolve_member_placement(
        &db,
        1,
        &[member("monitor", Some(3)), member("replica", Some(3))],
    )
    .await
    .expect("a single-host cluster does not need the overlay");

    // An older agent that never reported is not refused.
    let db = db_with_nodes(vec![node_with_overlay(4, None, None)]);
    ExternalServiceManager::resolve_member_placement(
        &db,
        1,
        &[member("monitor", None), member("replica", Some(4))],
    )
    .await
    .expect("an unreported overlay is not a refusal");

    // The add-member path applies the same rule.
    assert!(ExternalServiceManager::refuse_nodes_without_overlay(
        1,
        &[None, Some(3)],
        std::slice::from_ref(&down),
    )
    .is_err());
    assert!(ExternalServiceManager::refuse_nodes_without_overlay(
        1,
        &[None, Some(3)],
        &[node_with_overlay(3, Some("ready"), None)],
    )
    .is_ok());
}

fn db_with_nodes(rows: Vec<nodes::Model>) -> DatabaseConnection {
    sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results(vec![rows])
        .into_connection()
}

/// The node list surfaces the control plane as id 0, but it has no `nodes`
/// row — local placement is `None` everywhere else. Without collapsing it,
/// creating a cluster member there failed with
/// `Internal error: Node 0 not found`.
#[tokio::test]
async fn test_control_plane_node_id_resolves_to_local() {
    let db = db_with_nodes(vec![]);
    let resolved = ExternalServiceManager::resolve_member_placement(
        &db,
        1,
        &[member("monitor", Some(0)), member("replica", None)],
    )
    .await
    .expect("node 0 is the control plane, not an unknown node");

    assert_eq!(resolved.len(), 2);
    assert!(
        resolved.iter().all(|m| m.node_id.is_none()),
        "both members should be local: {:?}",
        resolved.iter().map(|m| m.node_id).collect::<Vec<_>>()
    );
    // Roles must survive normalization untouched.
    assert_eq!(resolved[0].role, "monitor");
    assert_eq!(resolved[1].role, "replica");
}

/// An id that has no row must be rejected as a validation error *before*
/// any container is created — it used to surface as an internal error
/// partway through building the cluster.
#[tokio::test]
async fn test_unknown_node_id_is_a_validation_error() {
    let db = db_with_nodes(vec![]);
    let err =
        ExternalServiceManager::resolve_member_placement(&db, 7, &[member("replica", Some(42))])
            .await
            .expect_err("node 42 does not exist");

    match err {
        ExternalServiceError::ParameterValidationFailed { service_id, reason } => {
            assert_eq!(service_id, 7);
            assert!(reason.contains("42"), "must name the bad id: {reason}");
        }
        other => panic!("expected ParameterValidationFailed, got {other:?}"),
    }
}

/// A real worker id passes through so remote placement still works.
#[tokio::test]
async fn test_known_node_id_is_preserved() {
    let db = db_with_nodes(vec![nodes_test_model(3)]);

    let resolved =
        ExternalServiceManager::resolve_member_placement(&db, 1, &[member("replica", Some(3))])
            .await
            .expect("node 3 exists");

    assert_eq!(resolved[0].node_id, Some(3));
}

fn cluster_member_result(ordinal: i32, role: &str) -> ClusterMemberResult {
    ClusterMemberResult {
        ordinal,
        role: role.to_string(),
        container_id: String::new(),
        container_name: format!("cluster-member-{ordinal}"),
        port: None,
        status: "pending".to_string(),
    }
}

fn paired(
    service_id: i32,
    results: &[ClusterMemberResult],
    specs: &[ClusterMemberSpec],
) -> Vec<(ClusterMemberResult, ClusterMemberSpec)> {
    pair_by_ordinal(service_id, results.to_vec(), specs).expect("a result for every spec")
}

/// The engine lists the primary before the replicas: each member still gets
/// the node and address asked for at its place in the request.
#[tokio::test]
async fn an_engines_order_does_not_move_a_member_to_another_node() {
    use crate::externalsvc::ExternalService;

    let specs: Vec<ClusterMemberSpec> = [("monitor", 3), ("replica", 4), ("primary", 5)]
        .into_iter()
        .zip(0..)
        .map(|((role, node), ordinal)| ClusterMemberSpec {
            role: role.to_string(),
            node_id: Some(node),
            ordinal,
            hostname: Some(format!("host-{node}")),
        })
        .collect();
    let results = PostgresClusterService::new("orders".to_string())
        .init_cluster(
            ServiceConfig {
                name: "orders".to_string(),
                service_type: ServiceType::Postgres,
                version: None,
                parameters: serde_json::json!({}),
            },
            specs.clone(),
        )
        .await
        .expect("a plan for the cluster");

    let planned: Vec<(String, Option<i32>, String)> = pair_by_ordinal(7, results, &specs)
        .expect("a result for every spec")
        .into_iter()
        .map(|(result, spec)| (result.container_name, spec.node_id, spec.role))
        .collect();

    assert_eq!(
        planned,
        [
            ("postgres-orders-monitor", 3, "monitor"),
            ("postgres-orders-1", 4, "replica"),
            ("postgres-orders-2", 5, "primary"),
        ]
        .map(|(name, node, role)| (name.to_string(), Some(node), role.to_string()))
    );
}

#[test]
fn a_plan_for_other_members_is_refused() {
    let spec = |ordinal| ClusterMemberSpec {
        role: "replica".to_string(),
        node_id: None,
        ordinal,
        hostname: None,
    };
    let result = |ordinal| cluster_member_result(ordinal, "replica");
    for results in [
        vec![result(0)],
        vec![result(0), result(2)],
        vec![result(0), result(0)],
        vec![result(0), result(1), result(2)],
    ] {
        let error = pair_by_ordinal(7, results, &[spec(0), spec(1)]).expect_err("no plan for them");
        assert!(
            matches!(
                &error,
                ExternalServiceError::InitializationFailed { id: 7, .. }
            ),
            "{error:?}"
        );
    }
}

/// An in-place restore keeps the previous member rows until the rebuild
/// writes the new ones, then swaps them in one transaction: the service is
/// never left without a member layout to restore again from.
#[tokio::test]
async fn test_a_restore_rebuild_replaces_the_previous_rows_in_the_same_transaction() {
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        // pg_advisory_xact_lock
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        // DELETE of the previous rows
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 2,
        }])
        // The containers its removed members left on lost nodes
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        // No project claimed a port, and no other cluster holds one.
        .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
        .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
        .append_query_results([
            vec![service_member_model(11, 0, "monitor")],
            vec![service_member_model(12, 1, "replica")],
        ])
        // The requested members are cleared
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    let results = [
        cluster_member_result(0, "monitor"),
        cluster_member_result(1, "replica"),
    ];
    let specs = [
        ClusterMemberSpec {
            role: "monitor".to_string(),
            node_id: None,
            ordinal: 0,
            hostname: None,
        },
        ClusterMemberSpec {
            role: "replica".to_string(),
            node_id: None,
            ordinal: 1,
            hostname: None,
        },
    ];

    precreate_cluster_members(&db, 7, &paired(7, &results, &specs), true)
        .await
        .expect("the replacement should commit");

    let log = db.into_transaction_log();
    assert_eq!(log.len(), 1, "delete and inserts must be one transaction");
    let statements = log[0].statements();
    let delete = statements
        .iter()
        .position(|statement| statement.sql.starts_with("DELETE FROM \"service_members\""))
        .expect("the previous rows are deleted");
    assert!(
        format!("{:?}", statements[delete].values).contains("Int(Some(7))"),
        "only this service's rows are deleted: {:?}",
        statements[delete]
    );
    let first_insert = statements
        .iter()
        .position(|statement| statement.sql.starts_with("INSERT INTO \"service_members\""))
        .expect("members are inserted");
    assert!(
        delete < first_insert,
        "old rows go before the new ones are written"
    );
    // The monitor they were registered with is gone: only this service's
    // records are released from it, and none is deleted.
    let released: Vec<_> = statements
        .iter()
        .filter(|statement| statement.sql.contains("orphaned_service_containers"))
        .collect();
    assert_eq!(released.len(), 1, "{released:?}");
    assert_eq!(
        released[0].sql,
        "UPDATE \"orphaned_service_containers\" SET \"service_id\" = $1 \
         WHERE \"orphaned_service_containers\".\"service_id\" = $2"
    );
    assert_eq!(
        released[0].values.as_ref().expect("values").0,
        [sea_orm::Value::Int(None), sea_orm::Value::Int(Some(7))]
    );
}

#[tokio::test]
async fn test_precreated_cluster_topology_is_one_transaction() {
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        // pg_advisory_xact_lock
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        // No project claimed a port, and no other cluster holds one.
        .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
        .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
        .append_query_results([
            vec![service_member_model(1, 0, "monitor")],
            vec![service_member_model(2, 1, "replica")],
        ])
        // The requested members are cleared
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    let results = [
        cluster_member_result(0, "monitor"),
        cluster_member_result(1, "replica"),
    ];
    let specs = [
        ClusterMemberSpec {
            role: "monitor".to_string(),
            node_id: None,
            ordinal: 0,
            hostname: None,
        },
        ClusterMemberSpec {
            role: "replica".to_string(),
            node_id: None,
            ordinal: 1,
            hostname: None,
        },
    ];

    let (created, base_port) =
        precreate_cluster_members(&db, 7, &paired(7, &results, &specs), false)
            .await
            .expect("the full topology should commit");
    assert_eq!(created.len(), 2);
    assert_eq!(base_port, 6070, "service 7 keeps its historical block");

    let log = db.into_transaction_log();
    assert_eq!(
        log.len(),
        1,
        "the port reservation and all member inserts must commit as one transaction"
    );
    let statements = log[0].statements();
    let lock = statements
        .iter()
        .position(|statement| statement.sql.contains("pg_advisory_xact_lock"))
        .expect("block selection must be serialized by an advisory lock");
    let first_insert = statements
        .iter()
        .position(|statement| statement.sql.starts_with("INSERT INTO \"service_members\""))
        .expect("members are inserted");
    assert!(
        lock < first_insert,
        "the lock must be held before any row is written"
    );
    let inserts: Vec<String> = statements
        .iter()
        .filter(|statement| statement.sql.starts_with("INSERT INTO \"service_members\""))
        .map(|statement| format!("{:?}", statement.values))
        .collect();
    assert_eq!(inserts.len(), 2);
    // The reserved ports are written with the rows, before commit, so a
    // concurrent creation sees the block as taken.
    assert!(inserts[0].contains("Int(Some(6070))"), "{}", inserts[0]);
    assert!(inserts[1].contains("Int(Some(6071))"), "{}", inserts[1]);
    // With the rows there, the service does not keep what was asked for.
    let cleared: Vec<_> = statements
        .iter()
        .filter(|statement| statement.sql.contains("requested_members"))
        .collect();
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(
        cleared[0].values.as_ref().expect("values").0,
        [sea_orm::Value::Json(None), sea_orm::Value::Int(Some(7))]
    );
}

/// Regression: the port block was chosen without being reserved, and
/// ports were only saved after the members started, so two clusters
/// created at the same time could pick the same block and the second
/// failed binding it. Exercised against real PostgreSQL so the advisory
/// lock and row visibility are the real ones.
#[tokio::test]
async fn concurrent_cluster_creations_reserve_distinct_port_blocks() {
    use sea_orm::IntoActiveModel;
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            println!("Skipping port reservation test: {error}");
            return;
        }
        Err(error) => panic!("port reservation test database setup failed: {error}"),
    };
    let db = test_db.connection_arc();

    // Past the historical formula, both ids fall back to "first free
    // block" — exactly where two creations could collide.
    for id in [6001, 6002] {
        let mut service = encrypted_service_model(id, serde_json::json!({}));
        service.name = format!("ha-pg-{id}");
        service.slug = Some(format!("ha-pg-{id}"));
        service.topology = "cluster".to_string();
        let mut active = service.into_active_model();
        active.id = Set(id);
        active
            .insert(db.as_ref())
            .await
            .expect("insert cluster service");
    }

    let topology = |prefix: &str| {
        let results: Vec<ClusterMemberResult> = ["monitor", "replica", "replica"]
            .iter()
            .enumerate()
            .map(|(i, role)| ClusterMemberResult {
                ordinal: i as i32,
                role: role.to_string(),
                container_id: String::new(),
                container_name: format!("{prefix}-{i}"),
                port: None,
                status: "pending".to_string(),
            })
            .collect();
        let specs: Vec<ClusterMemberSpec> = results
            .iter()
            .map(|r| ClusterMemberSpec {
                role: r.role.clone(),
                node_id: None,
                ordinal: r.ordinal,
                hostname: None,
            })
            .collect();
        (results, specs)
    };
    let (results_a, specs_a) = topology("postgres-ha-pg-6001");
    let (results_b, specs_b) = topology("postgres-ha-pg-6002");

    let members_a = paired(6001, &results_a, &specs_a);
    let members_b = paired(6002, &results_b, &specs_b);
    let (a, b) = tokio::join!(
        precreate_cluster_members(db.as_ref(), 6001, &members_a, false),
        precreate_cluster_members(db.as_ref(), 6002, &members_b, false),
    );
    let (_, base_a) = a.expect("first creation reserves a block");
    let (_, base_b) = b.expect("second creation reserves a block");

    assert_ne!(base_a, base_b, "concurrent clusters must not share a block");
    assert!(
        base_a.abs_diff(base_b) >= CLUSTER_PORT_BLOCK_SIZE,
        "blocks {base_a} and {base_b} overlap"
    );
    let stored: Vec<Option<i32>> = service_members::Entity::find()
        .order_by_asc(service_members::Column::Port)
        .all(db.as_ref())
        .await
        .expect("read members")
        .into_iter()
        .map(|m| m.port)
        .collect();
    assert_eq!(stored.len(), 6);
    assert!(
        stored.iter().all(Option::is_some),
        "ports are reserved with the rows: {stored:?}"
    );
    let unique: BTreeSet<Option<i32>> = stored.iter().copied().collect();
    assert_eq!(unique.len(), 6, "no two members share a port: {stored:?}");
}

/// A member list that does not start with the monitor would give a data
/// member the monitor's port; refuse before writing anything.
#[tokio::test]
async fn precreate_refuses_members_sharing_a_host_port() {
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        // No project claimed a port, and no other cluster holds one.
        .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
        .append_query_results([Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new()])
        .append_query_results([vec![service_member_model(1, 0, "replica")]])
        .into_connection();
    let results = [
        cluster_member_result(0, "replica"),
        cluster_member_result(1, "monitor"),
    ];
    let specs = [
        ClusterMemberSpec {
            role: "replica".to_string(),
            node_id: None,
            ordinal: 0,
            hostname: None,
        },
        ClusterMemberSpec {
            role: "monitor".to_string(),
            node_id: None,
            ordinal: 1,
            hostname: None,
        },
    ];

    let err = precreate_cluster_members(&db, 7, &paired(7, &results, &specs), false)
        .await
        .expect_err("two members cannot share port 6070");
    assert!(
        matches!(&err, ExternalServiceError::ClusterPortsUnavailable { service_id: 7, reason } if reason.contains("6070")),
        "{err:?}"
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_initialize_cluster_not_found() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let result = manager
        .initialize_cluster(
            99999,
            &[ClusterMemberRequest {
                role: "primary".to_string(),
                node_id: None,
            }],
        )
        .await;

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        ExternalServiceError::ServiceNotFound { id: 99999 }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_initialize_cluster_unsupported_type() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    // S3 does not support cluster topology
    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-s3-cluster",
        "s3",
        "cluster",
        "creating",
    )
    .await;

    let result = manager
        .initialize_cluster(
            service_id,
            &[ClusterMemberRequest {
                role: "primary".to_string(),
                node_id: None,
            }],
        )
        .await;

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        ExternalServiceError::InitializationFailed { .. }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_initialize_cluster_invalid_role() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-pg-bad-role",
        "postgres",
        "cluster",
        "creating",
    )
    .await;

    let result = manager
        .initialize_cluster(
            service_id,
            &[ClusterMemberRequest {
                role: "invalid_role".to_string(),
                node_id: None,
            }],
        )
        .await;

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. }),
        "Expected ParameterValidationFailed, got: {:?}",
        err
    );
}

fn multi_node_settings_row(private_address: Option<&str>) -> settings::Model {
    settings::Model {
        id: 1,
        data: serde_json::json!({ "multi_node": { "private_address": private_address } }),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn network_config_row(wireguard_enabled: bool) -> temps_entities::network_config::Model {
    temps_entities::network_config::Model {
        id: 1,
        compute_pool_cidr: "172.20.0.0/16".to_string(),
        subnet_prefix_len: 24,
        transport: "vxlan".to_string(),
        vxlan_vni: 4242,
        vxlan_port: 4789,
        underlay_mtu: 1500,
        control_plane_compute_cidr: None,
        control_plane_underlay_address: None,
        control_plane_overlay_ready: false,
        control_plane_setup_generation: 0,
        wireguard_enabled,
        wireguard_cidr: "10.201.0.0/16".to_string(),
        wireguard_port: 51820,
        control_plane_wg_public_key: None,
        control_plane_wg_endpoint: None,
        node_api_port: None,
        mesh_hub_node_id: None,
        mesh_hub_control_plane: false,
        compute_pool_confirmed_at: None,
        docker_network_name: "temps0".into(),
        updated_at: Utc::now(),
    }
}

#[tokio::test]
async fn control_plane_member_address_reads_operator_private_address() {
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![multi_node_settings_row(Some("10.52.0.10"))]])
            .append_query_results([vec![network_config_row(false)]])
            .into_connection(),
    ));

    let ip = manager
        .control_plane_member_address("ha-pg")
        .await
        .expect("a configured private address must be used");
    assert_eq!(ip, "10.52.0.10".parse::<std::net::IpAddr>().unwrap());
}

#[tokio::test]
async fn control_plane_member_address_falls_back_to_mesh_address() {
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![multi_node_settings_row(None)]])
            .append_query_results([vec![network_config_row(true)]])
            .into_connection(),
    ));

    let ip = manager
        .control_plane_member_address("ha-pg")
        .await
        .expect("the control plane's mesh address is reachable from workers");
    assert_eq!(ip, "10.201.0.1".parse::<std::net::IpAddr>().unwrap());
}

#[tokio::test]
async fn control_plane_member_address_unconfigured_is_a_typed_error() {
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<settings::Model>::new()])
            .append_query_results([vec![network_config_row(false)]])
            .into_connection(),
    ));

    let err = manager
        .control_plane_member_address("ha-pg")
        .await
        .expect_err("an unconfigured control plane must not guess an address");
    match &err {
        ExternalServiceError::ControlPlaneAddressRequired { name, reason } => {
            assert_eq!(name, "ha-pg");
            assert!(
                reason.contains("no control-plane private address"),
                "{reason}"
            );
        }
        other => panic!("expected ControlPlaneAddressRequired, got {other:?}"),
    }
    let message = err.to_string();
    assert!(message.contains("Cluster 'ha-pg'"), "{message}");
    assert!(message.contains("--private-address"), "{message}");
}

#[test]
fn only_mixed_placement_spans_control_plane_and_workers() {
    let member = |node_id: Option<i32>| ClusterMemberRequest {
        role: "replica".to_string(),
        node_id,
    };
    type M = ExternalServiceManager;

    assert!(!M::cluster_spans_control_plane_and_workers(&[
        member(None),
        member(None),
        member(None)
    ]));
    assert!(!M::cluster_spans_control_plane_and_workers(&[
        member(Some(3)),
        member(Some(4)),
        member(Some(5))
    ]));
    // The console's default: monitor on the control plane, one data
    // member per worker.
    assert!(M::cluster_spans_control_plane_and_workers(&[
        member(None),
        member(Some(3)),
        member(Some(4))
    ]));
    // The node list's control-plane pseudo-node is the control plane.
    assert!(!M::cluster_spans_control_plane_and_workers(&[
        member(Some(M::CONTROL_PLANE_NODE_ID)),
        member(None)
    ]));
    assert!(M::cluster_spans_control_plane_and_workers(&[
        member(Some(M::CONTROL_PLANE_NODE_ID)),
        member(Some(3))
    ]));
}

/// A `--profile control-plane` server has no Docker handle, and an HA
/// PostgreSQL cluster whose members are all on workers needs none: the
/// cluster service only builds member specs. Building it used to require a
/// local Docker handle, so every cluster creation on such a server failed
/// with "This process has no local Docker daemon" before placement was known.
#[test]
fn a_control_plane_server_builds_a_postgres_cluster_service_without_docker() {
    let manager = control_plane_manager();
    assert!(
        manager.require_docker().is_err(),
        "the control-plane manager must have no Docker handle"
    );

    let cluster = manager
        .create_cluster_service_instance("pg-ha".to_string(), ServiceType::Postgres)
        .expect("building the Postgres cluster service needs no local Docker")
        .expect("Postgres supports the cluster topology");
    assert_eq!(
        cluster.valid_cluster_roles(),
        vec!["monitor", "primary", "replica"]
    );
}

/// `initialize_cluster` on a control-plane server gets past building the
/// cluster service and reaches member validation, instead of failing on the
/// missing local Docker handle.
#[tokio::test]
async fn initialize_cluster_on_a_control_plane_server_does_not_require_docker() {
    let service = external_services::Model {
        name: "pg-ha".to_string(),
        topology: "cluster".to_string(),
        status: "creating".to_string(),
        ..encrypted_service_model(41, serde_json::json!({ "database": "app" }))
    };
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results(vec![vec![service]])
        .into_connection();
    let manager = control_plane_manager_with_db(Arc::new(db));

    let err = manager
        .initialize_cluster(41, &[member("arbiter", Some(3))])
        .await
        .expect_err("an unknown role is refused");
    assert!(
        matches!(
            err,
            ExternalServiceError::ParameterValidationFailed { service_id: 41, .. }
        ),
        "expected the role to be validated, got: {err:?}"
    );
}

fn overlay_node(id: i32, overlay: Option<&str>, resolver: Option<bool>) -> nodes::Model {
    nodes::Model {
        dns_resolver_running: resolver,
        ..node_with_overlay(id, overlay, None)
    }
}

/// Creating a cluster and adding a member to one both go through this.
/// Regression: a cluster with its monitor on the control plane and data
/// nodes on workers published the monitor's port on the control plane's
/// mesh address even though its members dialled its overlay name. After a
/// reboot that address did not exist yet when Docker started the monitor,
/// so the container could not bind its port and stayed exited.
#[test]
fn control_plane_members_publish_on_a_host_address_only_without_overlay_names() {
    // Across the control plane and workers, by overlay names: loopback only.
    assert!(!control_plane_members_publish_on_host_address(true, true));
    // Across them by host addresses: workers dial the control plane's address.
    assert!(control_plane_members_publish_on_host_address(true, false));
    // On one side only: nothing on another host dials them.
    assert!(!control_plane_members_publish_on_host_address(false, false));
    assert!(!control_plane_members_publish_on_host_address(false, true));
}

#[test]
fn cluster_member_fqdn_puts_the_monitor_at_ordinal_zero() {
    assert_eq!(
        cluster_member_fqdn("orders-db", 0),
        "orders-db-0.orders-db.temps.local"
    );
    assert_eq!(
        cluster_member_fqdn("orders-db", 2),
        "orders-db-2.orders-db.temps.local"
    );
}

/// Regression for a cluster whose monitor ran on the control plane and whose
/// data members ran on two workers: the members were handed host addresses,
/// which a container cannot reach across the mesh, and never registered.
/// With every host's overlay and resolver up they use their overlay names.
#[test]
fn a_cluster_across_hosts_uses_overlay_names_when_every_host_can() {
    let workers = [
        overlay_node(1, Some("ready"), Some(true)),
        overlay_node(2, Some("ready"), Some(true)),
    ];
    assert_eq!(
        addressing_for(&[None, Some(1), Some(2)], &workers, true, true),
        MemberAddressing::OverlayNames
    );
    // All on workers: the control plane's state does not matter.
    assert_eq!(
        addressing_for(&[Some(1), Some(2)], &workers, false, false),
        MemberAddressing::OverlayNames
    );
}

#[test]
fn a_single_host_cluster_keeps_its_local_addressing() {
    assert_eq!(
        addressing_for(&[None, None, None], &[], false, false),
        MemberAddressing::SingleHost
    );
    assert_eq!(
        addressing_for(&[Some(3), Some(3)], &[], false, false),
        MemberAddressing::SingleHost
    );
}

#[test]
fn host_addresses_are_the_fallback_and_say_which_host_lacks_what() {
    let workers = [
        overlay_node(1, Some("ready"), Some(true)),
        overlay_node(2, None, Some(false)),
    ];
    let MemberAddressing::HostAddresses { reason } =
        addressing_for(&[None, Some(1), Some(2)], &workers, false, true)
    else {
        panic!("a host without its overlay must not get overlay names");
    };
    assert!(
        reason.contains("control plane's overlay is not ready"),
        "{reason}"
    );
    assert!(
        reason.contains(
            "node 'worker-2' has not reported its overlay ready (status: never reported)"
        ),
        "{reason}"
    );
    assert!(
        reason.contains("node 'worker-2' has not reported its DNS resolver running"),
        "{reason}"
    );
    assert!(!reason.contains("worker-1"), "{reason}");

    let MemberAddressing::HostAddresses { reason } =
        addressing_for(&[None, Some(9)], &[], true, false)
    else {
        panic!("an unknown node must not get overlay names");
    };
    assert!(
        reason.contains("cluster DNS resolver is not running"),
        "{reason}"
    );
    assert!(reason.contains("node 9 has no record"), "{reason}");
}

/// `member_addressing` reads the workers and the control plane's overlay
/// state, and the control plane's resolver from its DNS slot.
#[tokio::test]
async fn member_addressing_reads_nodes_overlay_state_and_the_resolver() {
    let network = temps_entities::network_config::Model {
        control_plane_overlay_ready: true,
        ..network_config_row(true)
    };
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([vec![overlay_node(1, Some("ready"), Some(true))]])
        .append_query_results([vec![network.clone()]])
        .append_query_results([vec![overlay_node(1, Some("ready"), Some(true))]])
        .append_query_results([vec![network]])
        .into_connection();
    let slot: temps_dns::OverlayDnsSlot = Arc::new(std::sync::RwLock::new(None));
    let manager = mock_service_manager_with_db(Arc::new(db)).with_cluster_dns_slot(slot.clone());

    // No resolver published yet: host addresses, naming why.
    let addressing = manager
        .member_addressing(&[None, Some(1)])
        .await
        .expect("addressing");
    assert!(
        matches!(&addressing, MemberAddressing::HostAddresses { reason } if reason.contains("DNS resolver")),
        "{addressing:?}"
    );

    *slot.write().expect("slot") = Some("172.20.255.1".parse().expect("ip"));
    assert_eq!(
        manager
            .member_addressing(&[None, Some(1)])
            .await
            .expect("addressing"),
        MemberAddressing::OverlayNames
    );

    // A single host needs no query at all (the mock has none left).
    assert_eq!(
        manager
            .member_addressing(&[None, None])
            .await
            .expect("addressing"),
        MemberAddressing::SingleHost
    );
}

/// [`select_member_addressing`] for hosts in the given overlay state.
fn addressing_for(
    placements: &[Option<i32>],
    nodes: &[nodes::Model],
    control_plane_overlay_ready: bool,
    control_plane_resolver_running: bool,
) -> MemberAddressing {
    select_member_addressing(
        placements,
        overlay_readiness_of(
            placements,
            nodes,
            control_plane_overlay_ready,
            control_plane_resolver_running,
        ),
    )
}
