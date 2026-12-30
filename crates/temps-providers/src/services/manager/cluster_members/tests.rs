// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::externalsvc::ClusterMemberSpec;
use crate::services::test_support::*;
use bollard::Docker;
#[cfg(feature = "docker-tests")]
use chrono::Utc;
#[cfg(feature = "docker-tests")]
use sea_orm::{ActiveModelTrait, DatabaseConnection};
use std::collections::HashMap;
use std::sync::Arc;
use temps_core::EncryptionService;
use temps_entities::nodes;
#[cfg(feature = "docker-tests")]
use temps_entities::service_members;

/// #1385: a replica removed while its provisioning task was still
/// running was deleted from the database, and the task then created its
/// container anyway -- untracked, crash-looping, and surviving even the
/// cluster's deletion. Removal is refused while the member is still
/// `creating`, before anything is deleted. (A control plane restart moves
/// an abandoned `creating` row to `failed`, so this cannot block forever.)
#[tokio::test]
async fn removing_a_member_that_is_still_provisioning_is_refused() {
    for step in [
        member_provisioning_step::INSERTING_ROW,
        member_provisioning_step::PROVISIONING_CONTAINER,
    ] {
        let mut cluster = encrypted_service_model(7, serde_json::json!({}));
        cluster.topology = "cluster".to_string();
        let mut member = service_member_model(8, 3, "replica");
        member.status = "creating".to_string();
        member.provisioning_step = Some(step.to_string());
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![cluster]])
                .append_query_results([vec![member]])
                .into_connection(),
        );
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let manager = ExternalServiceManager::new(
            db.clone(),
            Arc::new(EncryptionService::new_from_password(
                "service-parameter-reveal-test",
            )),
            Arc::new(docker),
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        );

        let error = manager
            .remove_cluster_member(7, 8)
            .await
            .expect_err("a provisioning member must not be removed");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ClusterMemberProvisioning {
                    service_id: 7,
                    container_name,
                    status,
                    ..
                } if container_name == "cluster-member-3" && status.contains(step)
            ),
            "{step}: {error:?}"
        );
        assert!(
            error.to_string().contains("still being provisioned"),
            "{error}"
        );
        drop(manager);
        let db = Arc::try_unwrap(db).expect("manager released the database");
        assert_eq!(
            db.into_transaction_log().len(),
            2,
            "{step}: only the service and member lookups may run"
        );
    }
}

fn local_member_plan(container_name: &str) -> AddMemberPlan {
    AddMemberPlan {
        service_id: 7,
        spec: ClusterMemberSpec {
            role: "replica".to_string(),
            node_id: None,
            ordinal: 3,
            hostname: None,
        },
        container_name: container_name.to_string(),
        member_fqdn: "orders-3.orders.temps.local".to_string(),
        member_port: 6073,
        member_params: crate::externalsvc::postgres_cluster::ClusterMemberCreateParams {
            container_name: container_name.to_string(),
            image: "temps-test-image-never-pulled:missing".to_string(),
            environment: HashMap::new(),
            command: None,
            container_port: 6073,
            volume_path: "/var/lib/postgres".to_string(),
            resource_limits: Default::default(),
        },
        control_plane_address: None,
        use_overlay_names: false,
    }
}

/// How a member is added follows how the cluster's members registered, not
/// the hosts they happen to be on now.
#[test]
fn a_member_is_added_the_way_the_cluster_registered() {
    let member = |role: &str, node_id: Option<i32>, overlay: bool| {
        let mut model = service_member_model(1, 7, role);
        model.node_id = node_id;
        model.compute_ip = overlay.then(|| "10.202.255.2".to_string());
        model
    };
    let one_host = [
        member("monitor", None, true),
        member("replica", None, true),
        member("replica", None, true),
    ];
    let across_hosts = [
        member("monitor", None, true),
        member("replica", Some(3), true),
        member("replica", Some(4), true),
    ];
    let overlay = MemberAddressing::OverlayNames;
    let single = MemberAddressing::SingleHost;
    let not_ready = MemberAddressing::HostAddresses {
        reason: "node 'worker-2' has no cluster DNS resolver running".to_string(),
    };
    let names = |hosts: &[&str]| hosts.iter().map(|h| h.to_string()).collect::<Vec<_>>();
    let by_overlay = names(&[
        "orders-db-1.orders-db.temps.local",
        "orders-db-2.orders-db.temps.local",
    ]);
    let by_container = names(&["postgres-orders-db-1", "postgres-orders-db-2"]);

    // Registered by overlay names: kept even once every member is back on
    // one host (its only worker member was removed).
    assert_eq!(
        add_uses_overlay_names(&single, &overlay, &one_host, Some(&by_overlay)),
        Ok(true)
    );
    // ...and refused, with the reason, when the new member's host cannot.
    let refused = add_uses_overlay_names(&not_ready, &not_ready, &across_hosts, Some(&by_overlay))
        .expect_err("a member that cannot resolve the overlay names");
    assert!(
        refused.contains("no cluster DNS resolver running"),
        "{refused}"
    );
    // Back on one host, that host must still serve the overlay names.
    let refused = add_uses_overlay_names(&single, &not_ready, &one_host, Some(&by_overlay))
        .expect_err("a single host without its resolver");
    assert!(
        refused.contains("no cluster DNS resolver running"),
        "{refused}"
    );
    let refused = add_uses_overlay_names(&single, &single, &one_host, Some(&by_overlay))
        .expect_err("overlay readiness unknown");
    assert!(refused.contains("overlay names"), "{refused}");

    // Registered under container names (created on one host): host
    // addressing, with its reachability check, even across hosts now.
    assert_eq!(
        add_uses_overlay_names(&overlay, &overlay, &across_hosts, Some(&by_container)),
        Ok(false)
    );

    // The monitor did not answer: judged from the members.
    assert_eq!(
        add_uses_overlay_names(&overlay, &overlay, &across_hosts, None),
        Ok(true)
    );
    assert_eq!(
        add_uses_overlay_names(&single, &overlay, &one_host, None),
        Ok(false)
    );
    assert_eq!(
        add_uses_overlay_names(&not_ready, &not_ready, &across_hosts, None),
        Ok(false)
    );
    let mut monitor_off_overlay = across_hosts.clone();
    monitor_off_overlay[0].compute_ip = None;
    assert_eq!(
        add_uses_overlay_names(&overlay, &overlay, &monitor_off_overlay, Some(&[])),
        Ok(false)
    );
}

/// #1385: the provisioning task claims each irreversible step on the
/// member row. When the row is gone (its cluster was deleted), it stops
/// before creating anything -- no image pull, no volume, no container --
/// and writes nothing else.
#[tokio::test]
async fn provisioning_a_deleted_member_creates_nothing() {
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 0,
            }])
            .into_connection(),
    );
    let Some(manager) = mock_manager(db.clone()) else {
        println!("Docker client configuration unavailable, skipping");
        return;
    };

    manager
        .clone()
        .complete_add_cluster_member(8, local_member_plan("temps-test-unused-member"))
        .await;

    drop(manager);
    let db = Arc::try_unwrap(db).expect("manager released the database");
    let log = db.into_transaction_log();
    assert_eq!(log.len(), 1, "only the step claim may run: {log:?}");
    assert!(
        format!("{log:?}").contains(member_provisioning_step::PROVISIONING_CONTAINER),
        "{log:?}"
    );
}

/// Create member 3 on a worker that cannot remove its data volume, its row deleted
/// meanwhile. The database can record the container if `recordable`. What the
/// worker was asked for, and what the database was sent.
async fn create_a_member_deleted_meanwhile(recordable: bool) -> (Vec<String>, Vec<String>) {
    use crate::services::test_worker::TestWorker;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    let worker = TestWorker::answering(|path| {
        if path == "/agent/services" {
            (
                "200 OK",
                r#"{"success":true,"data":{"container_id":"01d0","container_name":"postgres-orders-3","host_port":6073},"error":null}"#,
            )
        } else {
            (
                "200 OK",
                r#"{"success":true,"data":{"outcome":"removed","volumes_left":"in use"},"error":null}"#,
            )
        }
    })
    .await;
    let wrote = |rows_affected| MockExecResult {
        last_insert_id: 0,
        rows_affected,
    };
    let none = || Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new();
    let recorded = temps_entities::orphaned_service_containers::Model {
        id: 5,
        node_id: 3,
        container_name: "postgres-orders-3".to_string(),
        container_id: Some("01d0".to_string()),
        service_id: None,
        attempts: 0,
        last_error: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let mock = MockDatabase::new(DatabaseBackend::Postgres)
        // The step is claimed; the row is gone once the container runs; the
        // record is updated.
        .append_exec_results([wrote(1), wrote(0), wrote(1)])
        .append_query_results([vec![worker.node.clone()]])
        .append_query_results([vec![worker.settings.clone()]])
        // The addresses in use on the node.
        .append_query_results([none()]);
    let mock = if recordable {
        mock.append_query_results([vec![recorded]])
    } else {
        mock.append_query_errors((0..3).map(|_| sea_orm::DbErr::Custom("gone away".to_string())))
    };
    let db = Arc::new(
        mock.append_query_results([vec![worker.node.clone()]])
            .append_query_results([vec![worker.settings.clone()]])
            .into_connection(),
    );
    let mut plan = local_member_plan("postgres-orders-3");
    plan.spec.node_id = Some(3);
    let manager = Arc::new(mock_service_manager_with_db(db.clone()));
    manager.clone().complete_add_cluster_member(8, plan).await;
    drop(manager);
    let sent = Arc::try_unwrap(db)
        .expect("manager released the database")
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(ToString::to_string)
        .collect();
    (worker.asked(), sent)
}

/// The same on a worker: no row holds the container's name, so it is recorded
/// before it is removed. The volume that is left keeps the record, and the name,
/// until it is cleared.
#[tokio::test]
async fn a_volume_left_of_a_member_deleted_while_it_was_created_is_recorded() {
    let (asked, sent) = create_a_member_deleted_meanwhile(true).await;
    assert_eq!(
        asked,
        [
            "/agent/services",
            "/agent/services/postgres-orders-3/containers/01d0"
        ]
    );
    let recorded = sent
        .iter()
        .position(|sql| sql.starts_with(r#"INSERT INTO "orphaned_service_containers""#))
        .expect("a record");
    assert!(sent[recorded].contains("'postgres-orders-3'"), "{sent:?}");
    assert!(sent[recorded].contains("'01d0'"), "{sent:?}");
    let last = sent.last().expect("statements");
    assert!(
        last.starts_with(r#"UPDATE "orphaned_service_containers""#),
        "{sent:?}"
    );
    assert!(
        last.contains(temps_service_protocol::removal::GONE_CONTAINER_ID),
        "{sent:?}"
    );
}

/// While its container cannot be recorded it is left: it keeps the name from
/// another member, which would mount its volume.
#[tokio::test]
async fn a_container_without_a_row_stays_until_it_is_recorded() {
    let (asked, sent) = create_a_member_deleted_meanwhile(false).await;
    assert_eq!(asked, ["/agent/services"]);
    let tries = sent
        .iter()
        .filter(|sql| sql.starts_with(r#"INSERT INTO "orphaned_service_containers""#));
    assert_eq!(tries.count(), 3, "{sent:?}");
}

/// #1385: a container that provisioning created after its member was
/// deleted is removed together with its data volume, instead of being
/// left running (`unless-stopped`) and crash-looping. Skips without
/// Docker.
#[tokio::test]
async fn a_container_created_for_a_deleted_member_is_removed_with_its_volume() {
    const IMAGE: &str = "redis:7-alpine";
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let Some(manager) = mock_manager(db) else {
        println!("Docker client configuration unavailable, skipping");
        return;
    };
    let Some(docker) = manager.docker.get() else {
        println!("Docker not available, skipping");
        return;
    };
    if docker.ping().await.is_err() || docker.inspect_image(IMAGE).await.is_err() {
        println!("Docker or {IMAGE} not available, skipping");
        return;
    }
    let name = format!(
        "temps-test-orphan-member-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let volume = format!("{name}_data");
    docker
        .create_volume(bollard::models::VolumeCreateRequest {
            name: Some(volume.clone()),
            ..Default::default()
        })
        .await
        .expect("create test volume");
    docker
        .create_container(
            Some(
                bollard::query_parameters::CreateContainerOptionsBuilder::new()
                    .name(&name)
                    .build(),
            ),
            bollard::models::ContainerCreateBody {
                image: Some(IMAGE.to_string()),
                host_config: Some(bollard::models::HostConfig {
                    binds: Some(vec![format!("{volume}:/data")]),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("create test container");

    manager
        .discard_member_container(&local_member_plan(&name), None)
        .await;

    let container_left = docker
        .inspect_container(
            &name,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .is_ok();
    let volume_left = docker.inspect_volume(&volume).await.is_ok();
    // Clean up whatever the code under test left behind.
    let _ = docker
        .remove_container(
            &name,
            Some(bollard::query_parameters::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await;
    let _ = docker
        .remove_volume(
            &volume,
            None::<bollard::query_parameters::RemoveVolumeOptions>,
        )
        .await;
    assert!(!container_left, "the orphaned container must be removed");
    assert!(
        !volume_left,
        "the orphaned container's volume must be removed"
    );
}

/// Regression for `remove_cluster_member`'s delete-protection gate
/// (routed through `member_is_live_primary` -> `standing_of`): a 2-node
/// cluster's survivor lands in `wait_primary` after failover (no third node
/// left to attach as a standby) and stays there indefinitely -- it is
/// genuinely the writable primary, not a transient state. A future refactor
/// back to a hand-rolled `"primary" | "single"` match (which previously let
/// an operator delete the cluster's only writable node) fails here.
#[test]
fn standing_blocks_deletion_of_a_wait_primary_member() {
    use super::super::lost_members::standing_of;

    let report = |members| ClusterHealthReport {
        configured_standbys: 0,
        down_members: Vec::new(),
        data_members: Vec::new(),
        primary_app_access: None,
        primary_refusal: None,
        checked_at: chrono::Utc::now(),
        monitor_response_ms: 5,
        monitor_error: None,
        members,
    };
    let member = |name: &str| {
        let mut member = cluster_member(2, "replica", "running");
        member.container_name = name.to_string();
        member
    };

    let health = report(vec![cluster_member_health("orders-2", "wait_primary")]);
    assert!(
        standing_of(&member("orders-2"), false, &health).live_primary,
        "a member reported as wait_primary must be treated as the live primary"
    );
    assert!(ExternalServiceManager::primary_member_from_health(
        &health,
        &["orders-2".to_string()]
    ));

    // Sanity: an unambiguous non-primary state must not be blocked,
    // and a name absent from the health report must never match.
    let secondary_health = report(vec![cluster_member_health("orders-3", "secondary")]);
    assert!(!standing_of(&member("orders-3"), false, &secondary_health).live_primary);
    assert!(!standing_of(&member("orders-does-not-exist"), false, &health).live_primary);
    assert!(!ExternalServiceManager::primary_member_from_health(
        &secondary_health,
        &["orders-3".to_string()]
    ));
    assert!(!ExternalServiceManager::primary_member_from_health(
        &health,
        &["orders-does-not-exist".to_string()]
    ));
}

/// F-ha-6: after a node with the primary was lost, the monitor promoted the
/// standby, but the dead node's row still reads `primary`. The removal gate
/// follows the monitor: the dead former primary is removable, the promoted
/// node is not. Removing it also frees its node for removal.
#[test]
fn primary_member_from_health_allows_removing_a_failed_over_former_primary() {
    let mut dead = cluster_member_health("orders-1", "primary");
    dead.health = 0;
    dead.seconds_since_report = 600;
    dead.goal_state = "demoted".to_string();
    let report = health_report(vec![
        dead,
        cluster_member_health("orders-2", "wait_primary"),
    ]);

    assert!(
        !ExternalServiceManager::primary_member_from_health(&report, &["orders-1".to_string()]),
        "a former primary the monitor replaced must be removable"
    );
    assert!(
        ExternalServiceManager::primary_member_from_health(&report, &["orders-2".to_string()]),
        "the promoted node is the primary"
    );
}

/// The safety side: while the monitor reports a member as primary and its
/// node is reachable (a fresh row), or no other node is a trustworthy
/// primary, the member stays protected.
#[test]
fn primary_member_from_health_keeps_a_reachable_or_sole_primary_protected() {
    let reachable = health_report(vec![
        cluster_member_health("orders-1", "primary"),
        cluster_member_health("orders-2", "secondary"),
    ]);
    assert!(ExternalServiceManager::primary_member_from_health(
        &reachable,
        &["orders-1".to_string()]
    ));

    let mut dead = cluster_member_health("orders-1", "primary");
    dead.health = 0;
    dead.seconds_since_report = 600;
    let outage = health_report(vec![dead, cluster_member_health("orders-2", "secondary")]);
    assert!(
        ExternalServiceManager::primary_member_from_health(&outage, &["orders-1".to_string()]),
        "with no promoted replacement the last primary must not be removable"
    );
}

#[tokio::test]
async fn stored_member_endpoint_resolves_local_and_remote_members() {
    let remote_node = nodes::Model {
        id: 17,
        name: "worker-17".to_owned(),
        token_hash: "hash".to_owned(),
        token_encrypted: None,
        address: "https://worker-17:3100".to_owned(),
        private_address: "10.100.0.17".to_owned(),
        public_endpoint: None,
        wg_public_key: None,
        role: "worker".to_owned(),
        status: "active".to_owned(),
        labels: serde_json::json!({}),
        capacity: serde_json::json!({}),
        last_heartbeat: None,
        edge_public_key: None,
        compute_cidr: None,
        architecture: None,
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
    };
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![remote_node]])
            .into_connection(),
    ));

    let local = service_member_info(1, "cluster-node-1", "node", "running");
    assert_eq!(
        manager
            .stored_member_endpoint(41, &local)
            .await
            .expect("local persisted member should resolve"),
        (LOCAL_CLUSTER_HOST.to_owned(), 5432)
    );

    let mut remote = service_member_info(2, "cluster-node-2", "node", "running");
    remote.node_id = Some(17);
    remote.port = Some(6432);
    assert_eq!(
        manager
            .stored_member_endpoint(41, &remote)
            .await
            .expect("remote persisted member should resolve through its stored node"),
        ("10.100.0.17".to_owned(), 6432)
    );
}

#[tokio::test]
async fn stored_member_endpoint_rejects_missing_and_invalid_ports() {
    let manager = mock_service_manager(vec![]);
    let mut member = service_member_info(1, "cluster-node-1", "node", "running");

    member.port = None;
    let missing = manager
        .stored_member_endpoint(52, &member)
        .await
        .expect_err("member without a stored port must be rejected");
    assert!(matches!(
        missing,
        ExternalServiceError::ParameterValidationFailed { service_id: 52, .. }
    ));

    member.port = Some(70_000);
    let invalid = manager
        .stored_member_endpoint(52, &member)
        .await
        .expect_err("member with an invalid TCP port must be rejected");
    assert!(matches!(
        invalid,
        ExternalServiceError::ParameterValidationFailed { service_id: 52, .. }
    ));

    member.port = Some(0);
    let zero = manager
        .stored_member_endpoint(52, &member)
        .await
        .expect_err("TCP port zero must be rejected");
    assert!(matches!(
        zero,
        ExternalServiceError::ParameterValidationFailed { service_id: 52, .. }
    ));
}

#[tokio::test]
async fn stored_member_endpoint_reports_missing_node_with_context() {
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<nodes::Model>::new()])
            .into_connection(),
    ));
    let mut member = service_member_info(1, "cluster-node-1", "node", "running");
    member.node_id = Some(404);

    let error = manager
        .stored_member_endpoint(63, &member)
        .await
        .expect_err("missing persisted node must be reported");
    assert!(matches!(
        error,
        ExternalServiceError::InternalError { ref reason }
            if reason.contains("cluster-node-1")
                && reason.contains("service 63")
                && reason.contains("node 404")
    ));
}

#[tokio::test]
async fn stored_member_endpoint_preserves_database_failure_context() {
    let manager = mock_service_manager_with_db(Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_owned())])
            .into_connection(),
    ));
    let mut member = service_member_info(1, "cluster-node-1", "node", "running");
    member.node_id = Some(17);

    let error = manager
        .stored_member_endpoint(74, &member)
        .await
        .expect_err("database failure must retain endpoint lookup context");
    assert!(matches!(
        error,
        ExternalServiceError::DatabaseError { ref reason }
            if reason.contains("node 17")
                && reason.contains("cluster-node-1")
                && reason.contains("service 74")
                && reason.contains("connection lost")
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_add_cluster_member_not_found() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let result = manager.add_cluster_member(99999, "replica", None).await;

    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        ExternalServiceError::ServiceNotFound { id: 99999 }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_add_cluster_member_rejects_standalone() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-add-standalone",
        "postgres",
        "standalone",
        "running",
    )
    .await;

    let result = manager
        .add_cluster_member(service_id, "replica", None)
        .await;

    assert!(matches!(
        result.unwrap_err(),
        ExternalServiceError::ParameterValidationFailed { .. }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_add_cluster_member_rejects_non_running_status() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-add-failed",
        "postgres",
        "cluster",
        "failed",
    )
    .await;

    let result = manager
        .add_cluster_member(service_id, "replica", None)
        .await;

    assert!(matches!(
        result.unwrap_err(),
        ExternalServiceError::ParameterValidationFailed { .. }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_add_cluster_member_rejects_monitor_role() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-add-monitor",
        "postgres",
        "cluster",
        "running",
    )
    .await;

    let result = manager
        .add_cluster_member(service_id, "monitor", None)
        .await;

    let err = result.unwrap_err();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. }),
        "monitor must be rejected at runtime: {:?}",
        err
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_add_cluster_member_rejects_primary_role() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-add-primary",
        "postgres",
        "cluster",
        "running",
    )
    .await;

    let result = manager
        .add_cluster_member(service_id, "primary", None)
        .await;

    let err = result.unwrap_err();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. }),
        "primary is elected, must be rejected at runtime: {:?}",
        err
    );
}

// ── remove_cluster_member validation ───────────────────────────────

#[cfg(feature = "docker-tests")]
async fn insert_test_member(
    db: &DatabaseConnection,
    service_id: i32,
    role: &str,
    ordinal: i32,
    container_name: &str,
) -> i32 {
    use sea_orm::ActiveValue::Set;
    let model = service_members::ActiveModel {
        service_id: Set(service_id),
        node_id: Set(None),
        role: Set(role.to_string()),
        container_id: Set(None),
        container_name: Set(container_name.to_string()),
        hostname: Set(None),
        port: Set(None),
        status: Set("running".to_string()),
        ordinal: Set(ordinal),
        config: Set(None),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    model.insert(db).await.unwrap().id
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_remove_cluster_member_rejects_standalone() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-rm-standalone",
        "postgres",
        "standalone",
        "running",
    )
    .await;

    let err = manager
        .remove_cluster_member(service_id, 12345)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExternalServiceError::ParameterValidationFailed { .. }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_remove_cluster_member_not_found() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-rm-missing",
        "postgres",
        "cluster",
        "running",
    )
    .await;

    // No service_members rows — member 99999 doesn't exist.
    let err = manager
        .remove_cluster_member(service_id, 99999)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExternalServiceError::ClusterMemberNotFound {
            member_id: 99999,
            ..
        }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_remove_cluster_member_rejects_monitor() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-rm-monitor",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    let monitor_id = insert_test_member(
        manager.db.as_ref(),
        service_id,
        "monitor",
        0,
        "postgres-test-rm-monitor-monitor",
    )
    .await;
    // Quorum-satisfying data nodes so the monitor branch is the one we trip.
    insert_test_member(
        manager.db.as_ref(),
        service_id,
        "primary",
        1,
        "postgres-test-rm-monitor-1",
    )
    .await;
    insert_test_member(
        manager.db.as_ref(),
        service_id,
        "replica",
        2,
        "postgres-test-rm-monitor-2",
    )
    .await;
    insert_test_member(
        manager.db.as_ref(),
        service_id,
        "replica",
        3,
        "postgres-test-rm-monitor-3",
    )
    .await;

    let err = manager
        .remove_cluster_member(service_id, monitor_id)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. })
            && msg.contains("monitor"),
        "monitor must be rejected: {}",
        msg
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_remove_cluster_member_rejects_primary() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-rm-primary",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    insert_test_member(
        manager.db.as_ref(),
        service_id,
        "monitor",
        0,
        "postgres-test-rm-primary-monitor",
    )
    .await;
    let primary_id = insert_test_member(
        manager.db.as_ref(),
        service_id,
        "primary",
        1,
        "postgres-test-rm-primary-1",
    )
    .await;
    insert_test_member(
        manager.db.as_ref(),
        service_id,
        "replica",
        2,
        "postgres-test-rm-primary-2",
    )
    .await;
    insert_test_member(
        manager.db.as_ref(),
        service_id,
        "replica",
        3,
        "postgres-test-rm-primary-3",
    )
    .await;

    let err = manager
        .remove_cluster_member(service_id, primary_id)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. })
            && msg.contains("primary"),
        "primary must be rejected: {}",
        msg
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_remove_cluster_member_rejects_quorum_drop() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-rm-quorum",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    insert_test_member(
        manager.db.as_ref(),
        service_id,
        "monitor",
        0,
        "postgres-test-rm-quorum-monitor",
    )
    .await;
    insert_test_member(
        manager.db.as_ref(),
        service_id,
        "primary",
        1,
        "postgres-test-rm-quorum-1",
    )
    .await;
    // Only 2 data members total; removing one drops below quorum.
    let replica_id = insert_test_member(
        manager.db.as_ref(),
        service_id,
        "replica",
        2,
        "postgres-test-rm-quorum-2",
    )
    .await;

    // No monitor runs here, and without one the removal is refused before
    // the quorum is judged.
    let err = manager
        .remove_cluster_member(service_id, replica_id)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ExternalServiceError::ClusterMemberRemovalNeedsMonitor { .. }
        ),
        "{err}"
    );

    let replica = service_members::Entity::find_by_id(replica_id)
        .one(manager.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let err = manager
        .hold_member_for_removal(service_id, &replica, &RemovalQuorum::replaced_by(None))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. })
            && msg.contains("quorum"),
        "quorum violation must be rejected: {}",
        msg
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_remove_cluster_member_rejects_wrong_service() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_a = insert_test_service(
        manager.db.as_ref(),
        "test-rm-svc-a",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    let service_b = insert_test_service(
        manager.db.as_ref(),
        "test-rm-svc-b",
        "postgres",
        "cluster",
        "running",
    )
    .await;

    // Insert a member into service_b
    let stray_id = insert_test_member(
        manager.db.as_ref(),
        service_b,
        "replica",
        1,
        "postgres-test-rm-svc-b-1",
    )
    .await;

    // Try to remove it from service_a — must refuse.
    let err = manager
        .remove_cluster_member(service_a, stray_id)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. })
            && msg.contains("does not belong"),
        "cross-service removal must be rejected: {}",
        msg
    );
}

// ── promote_cluster_member validation ─────────────────────────────

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_promote_cluster_member_rejects_standalone() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-promote-standalone",
        "postgres",
        "standalone",
        "running",
    )
    .await;

    let err = manager
        .promote_cluster_member(service_id, 12345)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExternalServiceError::ParameterValidationFailed { .. }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_promote_cluster_member_rejects_non_postgres() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-promote-redis",
        "redis",
        "cluster",
        "running",
    )
    .await;

    let err = manager
        .promote_cluster_member(service_id, 12345)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExternalServiceError::ParameterValidationFailed { .. }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_promote_cluster_member_not_found() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-promote-missing",
        "postgres",
        "cluster",
        "running",
    )
    .await;

    let err = manager
        .promote_cluster_member(service_id, 99999)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExternalServiceError::ClusterMemberNotFound {
            member_id: 99999,
            ..
        }
    ));
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_promote_cluster_member_rejects_monitor() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-promote-monitor",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    let monitor_id = insert_test_member(
        manager.db.as_ref(),
        service_id,
        "monitor",
        0,
        "postgres-test-promote-monitor-monitor",
    )
    .await;

    let err = manager
        .promote_cluster_member(service_id, monitor_id)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. })
            && msg.contains("monitor"),
        "monitor must be rejected: {}",
        msg
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_promote_cluster_member_rejects_already_primary() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-promote-already",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    let primary_id = insert_test_member(
        manager.db.as_ref(),
        service_id,
        "primary",
        1,
        "postgres-test-promote-already-1",
    )
    .await;

    let err = manager
        .promote_cluster_member(service_id, primary_id)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. })
            && msg.contains("already the primary"),
        "already-primary must be rejected: {}",
        msg
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_promote_cluster_member_rejects_wrong_service() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_a = insert_test_service(
        manager.db.as_ref(),
        "test-promote-svc-a",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    let service_b = insert_test_service(
        manager.db.as_ref(),
        "test-promote-svc-b",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    let stray_id = insert_test_member(
        manager.db.as_ref(),
        service_b,
        "replica",
        1,
        "postgres-test-promote-svc-b-1",
    )
    .await;

    let err = manager
        .promote_cluster_member(service_a, stray_id)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. })
            && msg.contains("does not belong"),
        "cross-service promotion must be rejected: {}",
        msg
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_promote_cluster_member_rejects_not_running() {
    let (manager, _test_db) = setup_test_manager_or_skip!();

    let service_id = insert_test_service(
        manager.db.as_ref(),
        "test-promote-stopped",
        "postgres",
        "cluster",
        "running",
    )
    .await;
    // Insert a stopped replica.
    use sea_orm::ActiveValue::Set;
    let stopped = service_members::ActiveModel {
        service_id: Set(service_id),
        node_id: Set(None),
        role: Set("replica".to_string()),
        container_id: Set(None),
        container_name: Set("postgres-test-promote-stopped-1".to_string()),
        hostname: Set(None),
        port: Set(None),
        status: Set("stopped".to_string()),
        ordinal: Set(1),
        config: Set(None),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    let stopped_id = stopped.insert(manager.db.as_ref()).await.unwrap().id;

    let err = manager
        .promote_cluster_member(service_id, stopped_id)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, ExternalServiceError::ParameterValidationFailed { .. })
            && msg.contains("not running"),
        "stopped member must be rejected: {}",
        msg
    );
}

// ── a busy member container ───────────────────────────────────────

fn busy(detail: &str) -> ExternalServiceError {
    ExternalServiceError::NodeBusy {
        node: "worker-1".to_string(),
        route: "/agent/services/operation".to_string(),
        detail: detail.to_string(),
    }
}

/// Regression: a switchover failed with a 500 when another operation owned
/// the member's container for a moment. A busy node ran nothing, so the
/// exec is tried again after a short wait and succeeds once it is free.
#[tokio::test(start_paused = true)]
async fn a_member_exec_waits_out_a_busy_container() {
    let tries = std::sync::atomic::AtomicU32::new(0);
    let started = tokio::time::Instant::now();
    let outcome = retry_node_busy(&MEMBER_EXEC_BUSY_BACKOFF, || async {
        if tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
            Err(busy("another operation already owns that container"))
        } else {
            Ok("promoted")
        }
    })
    .await;
    assert_eq!(
        outcome.expect("succeeds once the container is free"),
        "promoted"
    );
    assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(started.elapsed(), std::time::Duration::from_millis(1500));
}

/// A container that stays busy is reported as busy, typed, after the
/// bounded waits; any other failure is returned at once, never retried.
#[tokio::test(start_paused = true)]
async fn a_member_exec_gives_up_busy_and_never_retries_other_errors() {
    let tries = std::sync::atomic::AtomicU32::new(0);
    let started = tokio::time::Instant::now();
    let outcome: Result<(), _> = retry_node_busy(&MEMBER_EXEC_BUSY_BACKOFF, || async {
        tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(busy("all exec operation slots are busy"))
    })
    .await;
    match outcome {
        Err(ExternalServiceError::NodeBusy { detail, .. }) => {
            assert!(detail.contains("slots are busy"), "{detail}")
        }
        other => panic!("expected NodeBusy, got {other:?}"),
    }
    assert_eq!(
        tries.load(std::sync::atomic::Ordering::SeqCst),
        MEMBER_EXEC_BUSY_BACKOFF.len() as u32 + 1
    );
    assert_eq!(started.elapsed(), std::time::Duration::from_millis(7500));

    let tries = std::sync::atomic::AtomicU32::new(0);
    let outcome: Result<(), _> = retry_node_busy(&MEMBER_EXEC_BUSY_BACKOFF, || async {
        tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(ExternalServiceError::InternalError {
            reason: "pg_autoctl failed".to_string(),
        })
    })
    .await;
    assert!(matches!(
        outcome,
        Err(ExternalServiceError::InternalError { .. })
    ));
    assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// F-ui-4: in a total outage the monitor still lists every dead member as
/// it last was, up to three `primary`. The API reports them as lost or
/// unreachable, never as primary.
#[test]
fn a_dead_member_is_never_reported_as_primary() {
    use super::{live_member_state, MonitorView};
    let view = |reported_state, health, seconds_since_report| {
        Some(MonitorView {
            reported_state,
            health,
            seconds_since_report,
        })
    };
    assert_eq!(
        live_member_state(true, view("secondary", 0, 0)).as_deref(),
        Some("lost"),
        "its node was given up"
    );
    assert_eq!(live_member_state(true, None).as_deref(), Some("lost"));
    // Greptile on #2306: on a node marked lost, a member the monitor hears
    // serving writes is reported as the primary it is.
    assert_eq!(
        live_member_state(true, view("primary", 1, 2)).as_deref(),
        Some("primary")
    );
    assert_eq!(
        live_member_state(true, view("primary", 1, 45)).as_deref(),
        Some("lost")
    );
    // A healthy standby the monitor hears is a standby, too.
    assert_eq!(
        live_member_state(true, view("secondary", 1, 2)).as_deref(),
        Some("secondary")
    );
    assert_eq!(
        live_member_state(false, view("primary", 0, 2)).as_deref(),
        Some("unreachable")
    );
    assert_eq!(
        live_member_state(false, view("primary", 1, 2)).as_deref(),
        Some("primary")
    );
    assert_eq!(
        live_member_state(false, view("primary", 1, 30)).as_deref(),
        Some("unreachable"),
        "a keeper silent for 30s is not trusted to still be the primary"
    );
    assert_eq!(
        live_member_state(false, view("secondary", -1, 0)).as_deref(),
        Some("secondary"),
        "not health-checked yet is not a failure"
    );
    assert_eq!(live_member_state(false, None), None);
}

/// Insert a cluster with `healthy` running data members and one more whose
/// node is offline past the failover grace period, at an address nothing
/// answers on, with no container and no monitor to ask. Returns the
/// service and the lost member.
#[cfg(feature = "docker-tests")]
async fn insert_cluster_with_a_member_on_a_gone_host(
    db: &DatabaseConnection,
    name: &str,
    healthy: i32,
    node_id: i32,
) -> (i32, i32) {
    let service_id = insert_test_service(db, name, "postgres", "cluster", "running").await;
    insert_test_member(
        db,
        service_id,
        "monitor",
        0,
        &format!("postgres-{name}-monitor"),
    )
    .await;
    for ordinal in 1..=healthy {
        insert_test_member(
            db,
            service_id,
            "replica",
            ordinal,
            &format!("postgres-{name}-{ordinal}"),
        )
        .await;
    }
    let lost_ordinal = healthy + 1;
    let lost_id = insert_test_member(
        db,
        service_id,
        "replica",
        lost_ordinal,
        &format!("postgres-{name}-{lost_ordinal}"),
    )
    .await;

    let mut node = crate::services::test_support::nodes_test_model(node_id);
    node.address = "https://127.0.0.1:1".to_string();
    node.status = "offline".to_string();
    node.failover_at = Some(Utc::now());
    let node: nodes::ActiveModel = node.into();
    nodes::Entity::insert(node).exec(db).await.unwrap();
    let mut lost: service_members::ActiveModel = service_members::Entity::find_by_id(lost_id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .into();
    lost.node_id = sea_orm::Set(Some(node_id));
    lost.status = sea_orm::Set(MEMBER_STATUS_UNREACHABLE.to_string());
    lost.update(db).await.unwrap();
    (service_id, lost_id)
}

/// F-ha-11: a member whose host was deleted is removed although its node
/// never answers, its container is gone and the monitor cannot confirm a
/// drop, as long as two data members are left to protect the cluster.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_remove_cluster_member_succeeds_for_a_member_whose_host_is_gone() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let (service_id, lost_id) =
        insert_cluster_with_a_member_on_a_gone_host(manager.db.as_ref(), "rm-lost", 2, 4343).await;

    let removal = manager
        .remove_cluster_member(service_id, lost_id)
        .await
        .expect("a member lost with its host is removed");
    // F-ha-15: its container could not be reached, so it is reported and
    // recorded for when its node comes back; the member itself is finished.
    let orphan = removal
        .orphaned_container
        .expect("the container on the lost node is reported");
    assert_eq!(orphan.node_id, 4343);
    assert!(service_members::Entity::find_by_id(lost_id)
        .one(manager.db.as_ref())
        .await
        .unwrap()
        .is_none());
    let recorded = temps_entities::orphaned_service_containers::Entity::find()
        .all(manager.db.as_ref())
        .await
        .unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].node_id, 4343);
    assert_eq!(recorded[0].container_name, orphan.container_name);
    assert_eq!(recorded[0].service_id, Some(service_id));
}

/// The time limit of a removal covers what it does under the member's name.
/// Once that is done the row's delete may take longer, held up here by another
/// transaction: the removal waits for it and reports what happened.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_removal_past_its_limit_still_finishes_the_row() {
    use sea_orm::{QuerySelect, TransactionTrait};
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let db = manager.db.clone();
    let (service_id, lost_id) =
        insert_cluster_with_a_member_on_a_gone_host(db.as_ref(), "rm-slow", 2, 4351).await;
    let service = manager.get_service(service_id).await.unwrap();
    let find = || service_members::Entity::find_by_id(lost_id);
    let member = find().one(db.as_ref()).await.unwrap().unwrap();
    let left = std::time::Duration::from_secs(10);
    let held = HeldRemoval {
        standing: None,
        monitor_readable: Some(false),
        already_admitted: false,
        status_before: member.status.clone(),
        marked_at: Utc::now() - MEMBER_REMOVAL_LIMIT + chrono::Duration::from_std(left).unwrap(),
    };

    let blocking = db.begin().await.unwrap();
    find().lock_exclusive().one(&blocking).await.unwrap();
    let removal = manager.carry_out_removal(&service, &member, &held, true, false);
    let unblock = async {
        tokio::time::sleep(left + std::time::Duration::from_secs(1)).await;
        blocking.commit().await.unwrap();
    };
    let (removed, ()) = tokio::join!(removal, unblock);

    let removed = removed.expect("the member is gone, and the removal says so");
    assert!(removed.orphaned_container.is_some());
    assert!(find().one(db.as_ref()).await.unwrap().is_none());
}

/// Greptile on #2306: removing the member of a node that is gone for good
/// must not leave that node undeletable. The member's row goes, and its
/// container is recorded on its own, so deleting the node succeeds and
/// drops the record with it.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_lost_node_can_be_deleted_once_its_member_is_removed() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let db = manager.db.clone();
    let (service_id, lost_id) =
        insert_cluster_with_a_member_on_a_gone_host(db.as_ref(), "rm-delnode", 2, 4347).await;
    let nodes_service = temps_nodes::services::node_service::NodeService::new(db.clone());
    assert!(
        nodes_service.remove(4347).await.is_err(),
        "a node a member still references is refused"
    );

    manager
        .remove_cluster_member(service_id, lost_id)
        .await
        .expect("the lost node's member is removed");
    nodes_service
        .remove(4347)
        .await
        .expect("the lost node is deleted once its member is gone");
    assert!(nodes::Entity::find_by_id(4347)
        .one(db.as_ref())
        .await
        .unwrap()
        .is_none());
    assert!(
        temps_entities::orphaned_service_containers::Entity::find()
            .all(db.as_ref())
            .await
            .unwrap()
            .is_empty(),
        "the container went with the node"
    );
}

/// A manager on a pool of `connections` connections to `test_db`.
#[cfg(feature = "docker-tests")]
async fn manager_on_a_pool_of(
    test_db: &temps_test_utils::TestDatabase,
    connections: u32,
) -> ExternalServiceManager {
    let options = sea_orm::ConnectOptions::new(test_db.database_url.clone())
        .max_connections(connections)
        .min_connections(0)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .sqlx_logging(false)
        .to_owned();
    let db = Arc::new(
        sea_orm::Database::connect(options)
            .await
            .expect("a pool on the test database"),
    );
    ExternalServiceManager::new(
        db.clone(),
        Arc::new(EncryptionService::new("test_encryption_key_1234567890ab").unwrap()),
        Arc::new(Docker::connect_with_local_defaults().unwrap()),
        Arc::new(temps_dns::DnsRegistry::new(db)),
    )
}

/// Greptile on #2306: the removal's hold kept a connection in its
/// transaction while reading the monitor and the members' nodes through
/// another, so on a pool of one connection every removal timed out. Every
/// read is made before the transaction opens now. F-ha-15: removing a
/// member whose node is truly gone finishes quickly, calling nothing on
/// that node.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_member_is_removed_on_a_pool_of_one_connection() {
    let (manager, test_db) = setup_test_manager_or_skip!();
    let (service_id, lost_id) =
        insert_cluster_with_a_member_on_a_gone_host(manager.db.as_ref(), "rm-pool1", 2, 4345).await;
    let single = manager_on_a_pool_of(&test_db, 1).await;

    let started = std::time::Instant::now();
    let removal = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        single.remove_cluster_member(service_id, lost_id),
    )
    .await
    .expect("the removal answers")
    .expect("a member lost with its host is removed on one connection");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "took {:?}",
        started.elapsed()
    );
    assert!(removal.orphaned_container.is_some());
    assert!(service_members::Entity::find_by_id(lost_id)
        .one(manager.db.as_ref())
        .await
        .unwrap()
        .is_none());
}

/// F-ha-15: a container a removal left on a lost node is removed once the
/// node heartbeats again, and not before: not while it is offline or still
/// failed over, nor right after it was recorded or tried. A try that cannot
/// reach it keeps the record and says why. A member Temps tracks under the
/// same name on that node now owns the name: its container is left alone.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn an_orphaned_container_is_removed_once_its_node_is_back() {
    use temps_entities::orphaned_service_containers;
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let db = manager.db.as_ref();
    let (service_id, lost_id) =
        insert_cluster_with_a_member_on_a_gone_host(db, "rm-return", 2, 4346).await;
    let container = service_members::Entity::find_by_id(lost_id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .container_name;
    manager
        .remove_cluster_member(service_id, lost_id)
        .await
        .expect("removed, its container recorded");
    let later = Utc::now() + chrono::Duration::minutes(10);
    let pending = |now| {
        let manager = manager.clone();
        async move {
            manager
                .pending_orphaned_containers(now)
                .await
                .unwrap()
                .into_iter()
                .map(|o| o.container_name)
                .collect::<Vec<_>>()
        }
    };
    assert!(pending(later).await.is_empty(), "its node is still offline");

    // The node comes back: heartbeats, the failover stamp cleared.
    let mut node: nodes::ActiveModel = nodes::Entity::find_by_id(4346)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .into();
    node.status = sea_orm::Set("active".to_string());
    node.failover_at = sea_orm::Set(None);
    node.last_heartbeat = sea_orm::Set(Some(later));
    node.update(db).await.unwrap();
    assert!(
        pending(Utc::now()).await.is_empty(),
        "just recorded: not before the retry delay"
    );
    assert_eq!(pending(later).await, vec![container.clone()]);

    // Tried now: its agent does not answer here, so the record stays,
    // with the attempt and why.
    let backdate = || async {
        orphaned_service_containers::Entity::update_many()
            .col_expr(
                orphaned_service_containers::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now() - chrono::Duration::minutes(10)),
            )
            .exec(db)
            .await
            .unwrap();
    };
    backdate().await;
    let mut node: nodes::ActiveModel = nodes::Entity::find_by_id(4346)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .into();
    node.last_heartbeat = sea_orm::Set(Some(Utc::now()));
    node.update(db).await.unwrap();
    let outcome = manager
        .finish_member_removals_on_recovered_nodes()
        .await
        .expect("the pass runs");
    assert_eq!(outcome.containers_removed, 0, "{outcome:?}");
    assert_eq!(outcome.still_pending.len(), 1, "{outcome:?}");
    let record = orphaned_service_containers::Entity::find()
        .one(db)
        .await
        .unwrap()
        .expect("kept for the next pass");
    assert_eq!(record.attempts, 1);
    assert!(record.last_error.is_some());

    // A member row under that name on that node (one that bypassed the
    // reservation) proves nothing about the container: the cleanup is kept,
    // never cancelled, and says why.
    let holder = insert_test_member(db, service_id, "replica", 9, &container).await;
    let mut holder_row: service_members::ActiveModel = service_members::Entity::find_by_id(holder)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .into();
    holder_row.node_id = sea_orm::Set(Some(4346));
    holder_row.status = sea_orm::Set("failed".to_string());
    holder_row.update(db).await.unwrap();
    backdate().await;
    let outcome = manager
        .finish_member_removals_on_recovered_nodes()
        .await
        .expect("the pass runs");
    assert_eq!(outcome.containers_removed, 0, "{outcome:?}");
    let record = orphaned_service_containers::Entity::find()
        .one(db)
        .await
        .unwrap()
        .expect("a name match never cancels the cleanup");
    assert_eq!(record.attempts, 2);
    assert!(
        record
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains(&format!("member {holder}"))),
        "{:?}",
        record.last_error
    );
}

/// A lost member's name stays reserved while its container waits for its
/// node: a replacement added on the same node, even one whose add fails,
/// takes another name, so the cleanup that runs when the node is back still
/// owns the old one.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_replacement_never_takes_the_name_of_a_container_awaiting_cleanup() {
    use temps_entities::orphaned_service_containers;
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let db = manager.db.as_ref();
    let (service_id, lost_id) =
        insert_cluster_with_a_member_on_a_gone_host(db, "rm-reserve", 2, 4347).await;
    let lost = service_members::Entity::find_by_id(lost_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    manager
        .remove_cluster_member(service_id, lost_id)
        .await
        .expect("removed, its container recorded");
    let record = orphaned_service_containers::Entity::find()
        .one(db)
        .await
        .unwrap()
        .expect("recorded");
    assert_eq!(record.container_name, lost.container_name);

    // The replacement's add on the same node picks its ordinal, and so its
    // container name, the way `plan_add_cluster_member` does: never the
    // reserved one, although the member table no longer holds it. That node
    // does not answer, so what else has the name is looked up here.
    let service = external_services::Entity::find_by_id(service_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let members = service_members::Entity::find()
        .filter(service_members::Column::ServiceId.eq(service_id))
        .all(db)
        .await
        .unwrap();
    assert!(
        members.iter().all(|m| m.ordinal != lost.ordinal),
        "the lost member's ordinal is free in the member table"
    );
    let chosen = manager
        .next_member_ordinal(service_id, &service.name, None, &members)
        .await
        .unwrap();
    assert_ne!(chosen, lost.ordinal, "the reserved ordinal is skipped");
    let chosen_name =
        temps_providers_core::externalsvc::naming::postgres_cluster_member_container_name(
            &service.name,
            chosen,
        );
    assert_ne!(chosen_name, lost.container_name);

    // The replacement's add failed and left a `failed` row under another
    // name. When the node is back, the old container is still the one the
    // cleanup removes: the failed row does not cancel it.
    let failed = insert_test_member(db, service_id, "replica", chosen, &chosen_name).await;
    let mut failed_row: service_members::ActiveModel = service_members::Entity::find_by_id(failed)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .into();
    failed_row.node_id = sea_orm::Set(Some(4347));
    failed_row.status = sea_orm::Set("failed".to_string());
    failed_row.update(db).await.unwrap();
    let error = manager
        .remove_orphaned_container(&record)
        .await
        .expect_err("its agent does not answer here")
        .to_string();
    assert!(
        !error.contains("holds the name"),
        "the cleanup goes for the old container, not stopped by the failed add: {error}"
    );
    assert!(
        orphaned_service_containers::Entity::find_by_id(record.id)
            .one(db)
            .await
            .unwrap()
            .is_some(),
        "kept until the old container is removed"
    );

    // Once the old container is removed, its name is free again, so a
    // delete-then-add gives the operator the same identity back.
    orphaned_service_containers::Entity::delete_by_id(record.id)
        .exec(db)
        .await
        .unwrap();
    let members = service_members::Entity::find()
        .filter(service_members::Column::ServiceId.eq(service_id))
        .all(db)
        .await
        .unwrap();
    assert_eq!(
        manager
            .next_member_ordinal(service_id, &service.name, None, &members)
            .await
            .unwrap(),
        lost.ordinal
    );
}

#[test]
fn the_lowest_free_ordinal_skips_names_awaiting_cleanup() {
    let used: std::collections::BTreeSet<i32> = [1, 3].into();
    let name = |ordinal: i32| format!("db-node-{ordinal}");
    assert_eq!(
        super::lowest_free_ordinal(&used, &Default::default(), name),
        2
    );
    let reserved: std::collections::HashSet<String> = ["db-node-2".to_string()].into();
    assert_eq!(super::lowest_free_ordinal(&used, &reserved, name), 4);
}

/// Records of containers left on a lost node, under these names.
fn reserved_names(names: &[String]) -> Vec<orphaned_service_containers::Model> {
    let record = |name: &String| orphaned_service_containers::Model {
        id: 5,
        node_id: 4,
        container_name: name.clone(),
        container_id: None,
        service_id: Some(7),
        attempts: 0,
        last_error: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    names.iter().map(record).collect()
}

/// The numbers a new cluster `orders` of `members` gets, where `db` has the
/// records of pending clean-ups.
async fn new_ordinals(
    db: sea_orm::MockDatabase,
    members: &[ClusterMemberRequest],
) -> Result<Vec<i32>, ExternalServiceError> {
    // No other service has one of its names.
    let db = db.append_query_results([Vec::<external_services::Model>::new()]);
    let manager = mock_service_manager_with_db(Arc::new(db.into_connection()));
    manager
        .new_cluster_ordinals(
            manager.db.as_ref(),
            7,
            "orders",
            members,
            &std::collections::HashSet::new(),
        )
        .await
}

/// A cluster built from scratch, by a Retry or under a deleted cluster's name,
/// leaves out the names whose old containers are still to be removed: the
/// clean-up would otherwise find a new member under one.
#[tokio::test]
async fn a_new_cluster_leaves_out_the_names_a_clean_up_has_reserved() {
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};

    let members = [
        member("monitor", None),
        member("primary", None),
        member("replica", Some(3)),
    ];
    let ordinals = |reserved: Vec<String>| {
        let members = members.clone();
        async move {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([reserved_names(&reserved)]);
            new_ordinals(db, &members).await
        }
    };
    let name = |ordinal: i32| format!("postgres-orders-{ordinal}");
    assert_eq!(ordinals(vec![]).await.unwrap(), [0, 1, 2]);
    assert_eq!(ordinals(vec![name(1)]).await.unwrap(), [0, 2, 3]);
    assert_eq!(ordinals(vec![name(2), name(3)]).await.unwrap(), [0, 1, 4]);
    // Another cluster's names are not this one's.
    let other = "postgres-billing-1".to_string();
    assert_eq!(ordinals(vec![other]).await.unwrap(), [0, 1, 2]);

    // Ten numbers to a cluster: two are still free with seven taken.
    assert_eq!(
        ordinals((1..8).map(name).collect()).await.unwrap(),
        [0, 8, 9]
    );
    let error = ordinals((1..9).map(name).collect()).await.unwrap_err();
    assert!(
        matches!(
            &error,
            ExternalServiceError::ClusterPortsUnavailable { service_id: 7, reason }
                if reason.contains("lost nodes")
        ),
        "{error:?}"
    );

    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_errors([DbErr::Custom("reset".to_string())]);
    let unread = new_ordinals(db, &members).await;
    assert!(
        matches!(unread, Err(ExternalServiceError::DatabaseError { .. })),
        "{unread:?}"
    );
}

/// The monitor's name does not follow its number, so it cannot step aside: it
/// is refused on the node that still has an earlier one, and on no other.
#[tokio::test]
async fn a_monitor_is_not_placed_where_an_earlier_one_may_be_left() {
    use sea_orm::{DatabaseBackend, MockDatabase};
    let place = |node_id: Option<i32>| async move {
        // On node 4.
        let reserved = reserved_names(&["postgres-orders-monitor".to_string()]);
        let db = MockDatabase::new(DatabaseBackend::Postgres).append_query_results([reserved]);
        let members = [member("monitor", node_id), member("primary", Some(4))];
        new_ordinals(db, &members).await
    };
    let error = place(Some(4)).await.expect_err("still to be removed");
    assert!(
        matches!(&error, ExternalServiceError::ParameterValidationFailed { service_id: 7, reason }
            if reason.contains("node 4") && reason.contains("postgres-orders-monitor")),
        "{error:?}"
    );
    for elsewhere in [None, Some(3)] {
        assert_eq!(place(elsewhere).await.unwrap(), [0, 1]);
    }
}

/// A Retry that no name is left for says so before it removes anything: its
/// claim is taken back, and the members of the failed attempt stay.
#[tokio::test]
async fn a_retry_without_free_names_tears_nothing_down() {
    use sea_orm::{DatabaseBackend, MockDatabase, TransactionTrait};

    let mut failed = encrypted_service_model(7, serde_json::json!({}));
    failed.topology = "cluster".to_string();
    failed.status = "failed".to_string();
    let name = |ordinal: i32| {
        temps_providers_core::externalsvc::naming::postgres_cluster_member_container_name(
            &failed.name,
            ordinal,
        )
    };
    let taken: Vec<String> = (1..10).map(name).collect();
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![failed.clone()]])
            .append_query_results([Vec::<temps_entities::restore_runs::Model>::new()])
            .append_query_results([vec![
                service_member_model(1, 0, "monitor"),
                service_member_model(2, 1, "primary"),
            ]])
            .append_query_results([reserved_names(&taken)])
            .append_query_results([Vec::<external_services::Model>::new()])
            .into_connection(),
    );
    let manager = mock_service_manager_with_db(db.clone());
    let lock = db.begin().await.expect("begin");
    let error = manager
        .claim_cluster_retry(&lock, 7, &[])
        .await
        .expect_err("no name is free");
    drop(lock);
    drop(manager);
    assert!(
        matches!(error, ExternalServiceError::ClusterPortsUnavailable { .. }),
        "{error:?}"
    );
    let log = Arc::try_unwrap(db)
        .expect("database released")
        .into_transaction_log();
    let writes: Vec<String> = log
        .iter()
        .flat_map(|transaction| transaction.statements())
        .map(ToString::to_string)
        .filter(|sql| sql.starts_with("UPDATE") || sql.starts_with("DELETE"))
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
}

/// F-ha-15: a step of a removal that does not answer gives up at its bound
/// with an error naming it, instead of holding the request.
#[tokio::test(start_paused = true)]
async fn a_removal_step_that_never_answers_gives_up_at_its_bound() {
    let never = std::future::pending::<Result<(), MemberStepError>>();
    let error = super::within(
        std::time::Duration::from_secs(30),
        "removing the member's container on its worker",
        never,
    )
    .await
    .expect_err("never answers");
    assert_eq!(
        error.to_string(),
        "removing the member's container on its worker timed out after 30s"
    );
    assert_eq!(
        super::within(std::time::Duration::from_secs(30), "x", async { Ok(7) })
            .await
            .ok(),
        Some(7)
    );
}

/// With one other data member left and the monitor unreadable, nothing
/// confirms the lost member is not the cluster's last primary (#2287's
/// rule), so it is kept and the refusal says why. With a readable monitor
/// that no longer counts it, it goes (`a_member_out_of_quorum_never_counts`).
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn test_a_lost_member_is_kept_when_an_unreadable_monitor_leaves_one_other() {
    let (manager, _test_db) = setup_test_manager_or_skip!();
    let (service_id, lost_id) =
        insert_cluster_with_a_member_on_a_gone_host(manager.db.as_ref(), "rm-last", 1, 4344).await;

    let error = manager
        .remove_cluster_member(service_id, lost_id)
        .await
        .expect_err("the lost member may be the last primary");
    assert!(error.to_string().contains("2-member quorum"), "{error}");
    let kept = service_members::Entity::find_by_id(lost_id)
        .one(manager.db.as_ref())
        .await
        .unwrap()
        .expect("the member is kept");
    assert_eq!(kept.status, MEMBER_STATUS_UNREACHABLE);
}

/// CodeRabbit on #2306: members that protect nothing (lost, or no longer
/// listed by a readable monitor) never count towards the quorum of another
/// member's removal, and one already being removed never does either. The
/// member being removed is always counted, so a lost member out of the
/// quorum can go with one healthy member left.
#[test]
fn a_member_out_of_quorum_never_counts() {
    use super::{protecting_data_members, RemovalQuorum};
    use crate::services::cluster_state::member_removal_breaks_quorum;
    let member = |id: i32, role: &str, status: &str| {
        let mut member = cluster_member(id, role, status);
        member.id = id;
        member
    };
    let members = vec![
        member(1, "monitor", "running"),
        member(2, "replica", "running"),
        member(3, "replica", "running"),
        member(4, "replica", MEMBER_STATUS_UNREACHABLE),
        member(5, "replica", MEMBER_REMOVING_STATUS),
    ];
    let quorum = |not_protecting: &[i32], member_out_of_quorum| RemovalQuorum {
        lost_replacement: None,
        member_out_of_quorum,
        not_protecting: not_protecting.iter().copied().collect(),
        protecting: None,
        vouched: Default::default(),
    };

    // Removing healthy member 3: the lost member 4 and the departing 5 do
    // not protect anything, so only 2 and 3 count, and 3 must stay.
    let healthy = quorum(&[4], false);
    assert_eq!(protecting_data_members(&members, 3, &healthy), 2);
    assert!(member_removal_breaks_quorum(
        2,
        healthy.member_out_of_quorum
    ));
    // Marked lost, 4 never counts for another's removal, even when the
    // read before the lock did not count it out.
    assert_eq!(protecting_data_members(&members, 3, &quorum(&[], false)), 2);

    // Removing the lost member 4 itself: it counts, and protects nothing,
    // so it may go while two members are left.
    let lost = quorum(&[4], true);
    assert_eq!(protecting_data_members(&members, 4, &lost), 3);
    assert!(!member_removal_breaks_quorum(3, lost.member_out_of_quorum));
    // Two data members, one of them lost and out of the quorum: removable.
    let pair = [members[0].clone(), members[1].clone(), members[3].clone()];
    let lost_of_pair = quorum(&[4], true);
    assert_eq!(protecting_data_members(&pair, 4, &lost_of_pair), 2);
    assert!(!member_removal_breaks_quorum(
        2,
        lost_of_pair.member_out_of_quorum
    ));

    // CodeRabbit on #2306: with the monitor answered, only members it
    // showed protecting count. Member 6, added after that read and not
    // registered yet, does not let the healthy member 3 go.
    let mut later = members.clone();
    later.push(member(6, "replica", "creating"));
    let read = RemovalQuorum {
        protecting: Some([2, 3].into_iter().collect()),
        ..quorum(&[4], false)
    };
    assert_eq!(protecting_data_members(&later, 3, &read), 2);
    assert!(member_removal_breaks_quorum(2, read.member_out_of_quorum));
    // With the monitor unreadable, it would count.
    assert_eq!(protecting_data_members(&later, 3, &quorum(&[4], false)), 3);

    // CodeRabbit on #2306: writer 2 and standbys 3 and 7. Removing 3 read 7
    // as protecting; 7's node then failed over (marked lost, perhaps swept
    // already) before the lock. Under the lock it no longer counts.
    let mut swept = vec![
        member(1, "monitor", "running"),
        member(2, "replica", "running"),
        member(3, "replica", "running"),
        member(7, "replica", MEMBER_STATUS_UNREACHABLE),
    ];
    let read = RemovalQuorum {
        protecting: Some([2, 3, 7].into_iter().collect()),
        ..quorum(&[], false)
    };
    assert_eq!(protecting_data_members(&swept, 3, &read), 2);
    assert!(member_removal_breaks_quorum(2, false));
    // Back to running (its node returned): it counts again.
    swept[3].status = "running".to_string();
    assert_eq!(protecting_data_members(&swept, 3, &read), 3);
}

/// A member registered under the legacy `node-N` name is dropped under it
/// when its container name is not listed, and a failed drop is never
/// reported as success because the other name happens to be absent.
#[tokio::test]
async fn a_member_is_dropped_under_whichever_name_the_monitor_lists() {
    use super::{drop_under_either_name, MonitorDropOutcome};
    use std::sync::Mutex;

    async fn run(
        by_container: Result<MonitorDropOutcome, &'static str>,
        by_legacy: Result<MonitorDropOutcome, &'static str>,
    ) -> (Result<(), String>, Vec<String>) {
        let tried = Mutex::new(Vec::new());
        let result = drop_under_either_name("postgres-orders-2", "node-2", |name| {
            tried.lock().unwrap().push(name.to_string());
            let answer = if name == "node-2" {
                by_legacy
            } else {
                by_container
            };
            async move {
                answer.map_err(|reason| ExternalServiceError::InternalError {
                    reason: reason.to_string(),
                })
            }
        })
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
        (result, tried.into_inner().unwrap())
    }

    use MonitorDropOutcome::{Absent, Dropped};
    // Dropped under its container name: the legacy name is not tried.
    let (result, tried) = run(Ok(Dropped), Ok(Absent)).await;
    assert!(result.is_ok());
    assert_eq!(tried, ["postgres-orders-2"]);

    // Registered under the legacy name only: dropped under it.
    let (result, tried) = run(Ok(Absent), Ok(Dropped)).await;
    assert!(result.is_ok());
    assert_eq!(tried, ["postgres-orders-2", "node-2"]);

    // Listed under neither: nothing left to drop.
    assert!(run(Ok(Absent), Ok(Absent)).await.0.is_ok());

    // The container name's drop failed and the legacy name is absent: the
    // failure is returned, not hidden.
    let (result, _) = run(Err("drop node timed out"), Ok(Absent)).await;
    assert!(
        result
            .as_ref()
            .is_err_and(|e| e.contains("drop node timed out")),
        "{result:?}"
    );
    // A failure excused by the drop under the legacy name.
    assert!(run(Err("drop node timed out"), Ok(Dropped)).await.0.is_ok());
    // Absent under the container name, the legacy drop failing: its error.
    let (result, _) = run(Ok(Absent), Err("monitor refused")).await;
    assert!(
        result
            .as_ref()
            .is_err_and(|e| e.contains("monitor refused")),
        "{result:?}"
    );
}

/// CodeRabbit on #2287: a cluster registered before members were named
/// after their containers knows them as `node-{ordinal}`. The primary guard
/// checks that name too, so a reachable legacy primary is never removable.
#[test]
fn the_primary_guard_knows_a_member_by_its_legacy_monitor_name() {
    let health = ClusterHealthReport {
        configured_standbys: 1,
        checked_at: chrono::Utc::now(),
        monitor_response_ms: 5,
        monitor_error: None,
        members: vec![
            cluster_member_health("node-1", "primary"),
            cluster_member_health("node-2", "secondary"),
        ],
        down_members: Vec::new(),
        data_members: Vec::new(),
        primary_app_access: None,
        primary_refusal: None,
    };
    let mut member = cluster_member(1, "replica", "running");
    member.container_name = "postgres-orders-1".to_string();
    member.ordinal = 1;
    assert!(ExternalServiceManager::member_is_primary_in(
        &health, &member
    ));
    assert_eq!(
        ExternalServiceManager::confirmed_replacement(&health, &monitor_names(&member)),
        None
    );
}

/// Greptile and CodeRabbit on #2287: a lost member may go with one data
/// member left only once the monitor confirms another primary. With the
/// monitor unreadable the stored role (`replica` for every data member)
/// cannot tell, so nothing is confirmed.
#[test]
fn another_primary_is_confirmed_only_by_a_readable_unambiguous_monitor() {
    let names = ["orders-1".to_string(), "node-1".to_string()];
    let mut dead = cluster_member_health("orders-1", "primary");
    dead.health = 0;
    dead.seconds_since_report = 600;
    let promoted = cluster_member_health("orders-2", "wait_primary");
    let report = |members, monitor_error: Option<String>| ClusterHealthReport {
        configured_standbys: 1,
        checked_at: chrono::Utc::now(),
        monitor_response_ms: 5,
        monitor_error,
        members,
        down_members: Vec::new(),
        data_members: Vec::new(),
        primary_app_access: None,
        primary_refusal: None,
    };

    assert_eq!(
        ExternalServiceManager::confirmed_replacement(
            &report(vec![dead.clone(), promoted.clone()], None),
            &names
        ),
        Some("orders-2")
    );
    assert!(
        ExternalServiceManager::confirmed_replacement(
            &report(vec![], Some("connection refused".to_string())),
            &names
        )
        .is_none(),
        "an unreadable monitor confirms nothing"
    );
    assert!(
        ExternalServiceManager::confirmed_replacement(&report(vec![dead.clone()], None), &names)
            .is_none(),
        "no other writer: the lost member may be the last primary"
    );
    let mut second = cluster_member_health("orders-3", "primary");
    second.nodename = "orders-3".to_string();
    assert!(
        ExternalServiceManager::confirmed_replacement(
            &report(vec![dead, promoted, second], None),
            &names
        )
        .is_none(),
        "two writers are ambiguous"
    );
}

/// Greptile on #2306: three data members; the primary's worker agent went
/// silent long enough for its node to fail over (its member marked lost),
/// while its PostgreSQL keeps serving and the monitor hears it. Removing a
/// healthy standby is allowed: the primary and the other standby protect
/// the cluster. Once the monitor stops vouching for the primary, it is not.
#[test]
fn a_standby_may_go_while_a_primary_with_a_silent_agent_still_serves() {
    use super::super::lost_members::standing_of;
    use super::{protecting_data_members, removal_quorum};
    use crate::services::cluster_state::member_removal_breaks_quorum;

    let member = |id: i32, ordinal: i32, status: &str| {
        let mut member = cluster_member(ordinal, "replica", status);
        member.id = id;
        member.node_id = Some(40 + ordinal);
        member
    };
    let mut monitor_member = cluster_member(0, "monitor", "running");
    monitor_member.id = 10;
    let primary = member(11, 1, MEMBER_STATUS_UNREACHABLE);
    let standby = member(12, 2, "running");
    let other = member(13, 3, "running");
    let all = vec![
        monitor_member,
        primary.clone(),
        standby.clone(),
        other.clone(),
    ];

    let row = |m: &service_members::Model, state: &str, health: i32, secs: i64| {
        let mut row = cluster_member_health(&m.container_name, state);
        row.health = health;
        row.seconds_since_report = secs;
        row
    };
    let report = |primary_row| ClusterHealthReport {
        configured_standbys: 2,
        down_members: Vec::new(),
        data_members: Vec::new(),
        primary_app_access: None,
        primary_refusal: None,
        checked_at: chrono::Utc::now(),
        monitor_response_ms: 5,
        monitor_error: None,
        members: vec![
            primary_row,
            row(&standby, "secondary", 1, 1),
            row(&other, "secondary", 1, 1),
        ],
    };
    // Its node failed over; the other nodes are up.
    let admit = |health: &ClusterHealthReport| {
        let standings: HashMap<i32, _> = [&primary, &standby, &other]
            .into_iter()
            .map(|m| (m.id, standing_of(m, m.id == primary.id, health)))
            .collect();
        let quorum = removal_quorum(&standby, standings[&standby.id], &standings, &all, health);
        let counted = protecting_data_members(&all, standby.id, &quorum);
        (
            counted,
            member_removal_breaks_quorum(counted, quorum.member_out_of_quorum),
        )
    };

    let serving = report(row(&primary, "primary", 1, 1));
    assert_eq!(admit(&serving), (3, false), "the serving primary counts");

    let silent = report(row(&primary, "primary", 0, 90));
    assert_eq!(
        admit(&silent),
        (2, true),
        "no longer vouched for: it does not"
    );
}

/// Greptile on #2306 ("Newly lost peers still count"): the quorum a
/// removal is admitted on comes from a monitor read taken under the
/// removal's lock, right before anything irreversible, with one predicate:
/// a peer counts while the monitor vouches for it (fresh and healthy),
/// whatever its worker's heartbeat says. A peer whose standing changed
/// since the request's own read is read once more; a monitor that cannot
/// be read then refuses the removal, naming the peer.
#[tokio::test]
async fn a_removal_is_admitted_on_the_monitor_read_taken_under_its_lock() {
    use super::super::lost_members::standing_of;
    use super::{confirm_quorum, protecting_data_members, removal_quorum, QuorumRead};
    use crate::services::cluster_state::member_removal_breaks_quorum;

    let member = |id: i32, ordinal: i32, status: &str| {
        let mut member = cluster_member(ordinal, "replica", status);
        member.id = id;
        member.node_id = Some(40 + ordinal);
        member
    };
    let mut monitor_member = cluster_member(0, "monitor", "running");
    monitor_member.id = 10;
    // The primary's worker agent went silent: its node failed over and
    // marked it, while its PostgreSQL keeps serving.
    let primary = member(11, 1, MEMBER_STATUS_UNREACHABLE);
    let standby = member(12, 2, "running");
    let other = member(13, 3, "running");
    let all = vec![
        monitor_member,
        primary.clone(),
        standby.clone(),
        other.clone(),
    ];
    let row = |m: &service_members::Model, state: &str, health: i32| {
        let mut row = cluster_member_health(&m.container_name, state);
        row.health = health;
        row.seconds_since_report = 1;
        row
    };
    // `other`'s monitor health, or no answer at all.
    let health = |other_health: Option<i32>| ClusterHealthReport {
        configured_standbys: 2,
        down_members: Vec::new(),
        data_members: Vec::new(),
        primary_app_access: None,
        primary_refusal: None,
        checked_at: chrono::Utc::now(),
        monitor_response_ms: 5,
        monitor_error: other_health
            .is_none()
            .then(|| "connection refused".to_string()),
        members: match other_health {
            Some(other_health) => vec![
                row(&primary, "primary", 1),
                row(&standby, "secondary", 1),
                row(&other, "secondary", other_health),
            ],
            None => Vec::new(),
        },
    };
    // Removing `standby`, judged from one read.
    let read_of = |other_health: Option<i32>| {
        let health = health(other_health);
        let standings: HashMap<i32, _> = [&primary, &standby, &other]
            .into_iter()
            .map(|m| (m.id, standing_of(m, m.id == primary.id, &health)))
            .collect();
        let standing = standings[&standby.id];
        QuorumRead {
            quorum: removal_quorum(&standby, standing, &standings, &all, &health),
            standing,
            readable: health.monitor_error.is_none(),
        }
    };
    let admitted = |read: &QuorumRead| {
        let counted = protecting_data_members(&all, standby.id, &read.quorum);
        !member_removal_breaks_quorum(counted, read.quorum.member_out_of_quorum)
    };
    // Confirm under the lock against `earlier`, with the monitor answering
    // `locked` in turn; how many reads it took.
    let confirm = |earlier: Option<i32>, locked: Vec<Option<i32>>| {
        let earlier = read_of(earlier).quorum;
        let mut script = locked.into_iter();
        let all = all.clone();
        let read_of = &read_of;
        async move {
            let reads = std::cell::Cell::new(0);
            let confirmed = confirm_quorum(7, standby.id, &earlier, &all, || {
                reads.set(reads.get() + 1);
                let next = script.next().expect("no more reads were scripted");
                async move { Ok(read_of(next)) }
            })
            .await;
            (confirmed, reads.get())
        }
    };

    // (a) The primary's agent is silent but its PostgreSQL is healthy: it
    // counts, so removing a standby is allowed, on one locked read.
    let (confirmed, reads) = confirm(Some(1), vec![Some(1)]).await;
    let confirmed = confirmed.expect("an unchanged read confirms");
    assert_eq!(reads, 1);
    assert_eq!(
        protecting_data_members(&all, standby.id, &confirmed.quorum),
        3,
        "the serving primary, whatever its agent says, and both standbys"
    );
    assert!(admitted(&confirmed));
    assert!(!confirmed.standing.live_primary && !confirmed.standing.lost);

    // (b) The other standby dies between the request's read and the locked
    // one: its standing changed, it is read once more, still dead, and the
    // removal is refused.
    let (confirmed, reads) = confirm(Some(1), vec![Some(0), Some(0)]).await;
    let confirmed = confirmed.expect("the monitor answered");
    assert_eq!(reads, 2, "a changed peer is read once more");
    assert_eq!(
        protecting_data_members(&all, standby.id, &confirmed.quorum),
        2
    );
    assert!(!admitted(&confirmed), "only the primary would be left");

    // ...the reverse: it was failing, and is back by the second read.
    let (confirmed, reads) = confirm(Some(0), vec![Some(1), Some(1)]).await;
    assert_eq!(reads, 2);
    assert!(admitted(&confirmed.expect("the monitor answered")));

    // ...and when the monitor cannot be read again, the removal is
    // refused as retryable, naming the peer that changed.
    let (confirmed, reads) = confirm(Some(1), vec![Some(0), None]).await;
    assert_eq!(reads, 2);
    match confirmed {
        Err(ExternalServiceError::ClusterMemberRemovalUnconfirmed {
            service_id: 7,
            member_id,
            peers,
            ..
        }) => {
            assert_eq!(member_id, standby.id);
            assert!(peers.contains(&other.container_name), "{peers}");
            assert!(!peers.contains(&primary.container_name), "{peers}");
        }
        Err(other) => panic!("expected an unconfirmed removal, got {other}"),
        Ok(_) => panic!("expected an unconfirmed removal, got an admission"),
    }
    // A monitor that stops answering under the lock changes every peer it
    // counted before, so it is read once more too.
    let (confirmed, reads) = confirm(Some(1), vec![None, None]).await;
    assert_eq!(reads, 2);
    assert!(matches!(
        confirmed,
        Err(ExternalServiceError::ClusterMemberRemovalUnconfirmed { .. })
    ));
}

/// CodeRabbit on #2306: pg_auto_failover 2.2 answers a drop of a name it no
/// longer lists by exiting nonzero with "Failed to find the node to remove
/// on the monitor" (the message its `pg_autoctl` 2.2 binary carries). A
/// member the sweep already dropped, listed under neither name, is then
/// gone, not a failed drop; any other failure still leaves it registered.
#[tokio::test]
async fn a_member_the_monitor_no_longer_lists_is_already_dropped() {
    use super::{drop_output_says_absent, drop_under_either_name, MonitorDropOutcome};

    let absent = "Failed to find the node to remove on the monitor";
    let drop_output_says_absent = |output| drop_output_says_absent("node-2", output);
    assert!(drop_output_says_absent(absent));
    assert!(drop_output_says_absent(
        "15:02:11 812 ERROR Failed to find the node to remove on the monitor"
    ));
    assert!(drop_output_says_absent("node \"node-2\" not found"));
    for failure in [
        "Failed to connect to \"postgres://autoctl_node@monitor:5432/pg_auto_failover\"",
        "pg_autoctl drop node timed out",
        "permission denied for function remove_node",
    ] {
        assert!(!drop_output_says_absent(failure), "{failure}");
    }

    // Both names absent, as pg_autoctl 2.2 reports it: the removal goes on.
    let outcome = |output: &'static str| async move {
        if drop_output_says_absent(output) {
            Ok(MonitorDropOutcome::Absent)
        } else {
            Err(ExternalServiceError::InternalError {
                reason: format!("pg_autoctl drop node failed (exit 1): {output}"),
            })
        }
    };
    assert!(
        drop_under_either_name("postgres-orders-2", "node-2", |_| outcome(absent))
            .await
            .is_ok()
    );
    // The monitor could not be reached: a failure, the member kept.
    let unreachable =
        "Failed to connect to \"postgres://autoctl_node@monitor:5432/pg_auto_failover\"";
    let kept = drop_under_either_name("postgres-orders-2", "node-2", |name| {
        outcome(if name == "node-2" {
            absent
        } else {
            unreachable
        })
    })
    .await;
    assert!(kept.is_err_and(|e| e.to_string().contains("Failed to connect")));
}

/// A worker that could not be reached for the first name and then refuses the
/// drop has refused it: read as the first failure, the removal would go on to
/// delete the member's container and data.
#[tokio::test]
async fn a_refused_drop_is_not_hidden_by_an_earlier_failure() {
    use super::drop_under_either_name;

    let dropped = drop_under_either_name("postgres-orders-2", "node-2", |name| async move {
        Err(if name == "node-2" {
            ExternalServiceError::ServiceOperationUnsupported {
                node: "worker-3".to_string(),
                operation: "drop_cluster_node",
            }
        } else {
            ExternalServiceError::InternalError {
                reason: "connection refused".to_string(),
            }
        })
    })
    .await;
    assert!(
        dropped
            .as_ref()
            .is_err_and(|failure| failure.may_have_run
                && failure.error.refused_service_operation()),
        "{dropped:?}"
    );
}

/// CodeRabbit on #2306: in a two-member cluster the monitor can omit a
/// standby while its keeper starts. The lower floor for a member the
/// monitor does not list comes from the read taken under the removal's
/// lock: if the standby registered meanwhile, the usual floor refuses its
/// removal; if it is still absent, it may go.
#[tokio::test]
async fn a_member_that_registered_since_the_request_keeps_the_usual_floor() {
    use super::super::lost_members::standing_of;
    use super::{confirm_quorum, protecting_data_members, removal_quorum, QuorumRead};
    use crate::services::cluster_state::member_removal_breaks_quorum;

    let member = |id: i32, ordinal: i32| {
        let mut member = cluster_member(ordinal, "replica", "running");
        member.id = id;
        member.node_id = Some(40 + ordinal);
        member
    };
    let mut monitor_member = cluster_member(0, "monitor", "running");
    monitor_member.id = 10;
    let writer = member(11, 1);
    let joining = member(12, 2);
    let all = vec![monitor_member, writer.clone(), joining.clone()];
    let read_of = |registered: bool| {
        let mut rows = vec![cluster_member_health(&writer.container_name, "primary")];
        if registered {
            rows.push(cluster_member_health(&joining.container_name, "secondary"));
        }
        let health = ClusterHealthReport {
            configured_standbys: 1,
            down_members: Vec::new(),
            data_members: Vec::new(),
            primary_app_access: None,
            primary_refusal: None,
            checked_at: chrono::Utc::now(),
            monitor_response_ms: 5,
            monitor_error: None,
            members: rows,
        };
        let standings: HashMap<i32, _> = [&writer, &joining]
            .into_iter()
            .map(|m| (m.id, standing_of(m, false, &health)))
            .collect();
        let standing = standings[&joining.id];
        QuorumRead {
            quorum: removal_quorum(&joining, standing, &standings, &all, &health),
            standing,
            readable: true,
        }
    };
    let admitted = |locked_registered: bool| {
        let earlier = read_of(false).quorum;
        let all = all.clone();
        let read_of = &read_of;
        async move {
            let read = confirm_quorum(7, joining.id, &earlier, &all, || async move {
                Ok(read_of(locked_registered))
            })
            .await
            .expect("the monitor answered");
            let counted = protecting_data_members(&all, joining.id, &read.quorum);
            !member_removal_breaks_quorum(counted, read.quorum.member_out_of_quorum)
        }
    };
    assert!(
        !admitted(true).await,
        "registered by the locked read: the usual floor keeps two members"
    );
    assert!(
        admitted(false).await,
        "still unlisted: it protects nothing and may go"
    );
}

/// A cluster whose monitor runs on a worker that will not drop a member: one
/// not updated yet, or one whose host policy denies it. The removal ends
/// before the member's container and data are touched, and the member is what
/// it was; one an earlier attempt already began removing stays marked.
#[tokio::test]
async fn a_removal_the_monitors_worker_refuses_leaves_the_member_as_it_was() {
    use crate::services::test_worker::{TestWorker, DENIED, NO_ROUTE, OPERATION};

    for (answer, already_admitted) in [(NO_ROUTE, false), (DENIED, false), (NO_ROUTE, true)] {
        let worker = TestWorker::start(answer).await;
        let mut monitor = service_member_model(1, 0, "monitor");
        monitor.node_id = Some(3);
        let member = service_member_model(8, 3, "replica");
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![monitor, member.clone()]])
                // Whether the monitor's node is lost, then its address.
                .append_query_results([vec![worker.node.clone()], vec![worker.node.clone()]])
                .append_query_results([vec![worker.settings.clone()]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let manager = mock_service_manager_with_db(db.clone());
        let held = HeldRemoval {
            standing: None,
            monitor_readable: Some(true),
            already_admitted,
            status_before: "exited".to_string(),
            marked_at: Utc::now(),
        };

        let service = encrypted_service_model(7, serde_json::json!({}));
        let refusal = manager
            .carry_out_removal(&service, &member, &held, false, true)
            .await
            .expect_err("the removal must not go on");
        assert!(refusal.refused_service_operation(), "{refusal:?}");
        // Asked once: no older route, and not again under the legacy name.
        assert_eq!(worker.asked(), [OPERATION]);

        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        let released: Vec<String> = log
            .iter()
            .flat_map(|transaction| transaction.statements())
            .filter(|statement| statement.sql.starts_with("UPDATE"))
            .map(|statement| format!("{statement:?}"))
            .collect();
        assert_eq!(
            released.len(),
            usize::from(!already_admitted),
            "{released:?}"
        );
        for update in released {
            // While it reads `removing`, whoever has touched the row since:
            // a health check moves its time.
            assert!(
                update.contains("exited")
                    && update.contains(MEMBER_REMOVING_STATUS)
                    && !update.contains(&format!("{:?}", held.marked_at)),
                "{update}"
            );
        }
    }
}

/// A provisioning step that lands while the member is being removed leaves the
/// removal's mark alone: a restore tells from its age whether the removal may
/// still run.
#[tokio::test]
async fn a_late_provisioning_step_keeps_a_removals_mark() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_results([sea_orm::MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection(),
    );
    let manager = mock_service_manager_with_db(db.clone());
    assert!(manager
        .claim_provisioning_step(8, member_provisioning_step::DONE)
        .await
        .unwrap());
    drop(manager);
    let log = Arc::try_unwrap(db)
        .expect("database released")
        .into_transaction_log();
    let statement = log[0].statements()[0].to_string();
    assert!(
        statement.contains(
            r#""updated_at" = (CASE WHEN ("status" = 'removing') THEN "updated_at" ELSE "#
        ),
        "{statement}"
    );
}
