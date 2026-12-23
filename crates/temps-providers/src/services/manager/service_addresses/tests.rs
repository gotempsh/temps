// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

fn observed(pairs: &[(&'static str, &str)]) -> HashMap<&'static str, IpAddr> {
    pairs
        .iter()
        .map(|(name, ip)| (*name, ip.parse().unwrap()))
        .collect()
}

/// A record left on .7 after the stored address already moved to .9:
/// the alarm names .7, not .9 twice.
#[test]
fn the_address_moved_from_is_the_stale_one() {
    let actual: IpAddr = "10.0.4.9".parse().unwrap();
    assert_eq!(
        recorded_before(Some("10.0.4.7"), &["10.0.4.7".to_string()], actual).as_deref(),
        Some("10.0.4.7")
    );
    assert_eq!(
        recorded_before(Some("10.0.4.9"), &["10.0.4.7".to_string()], actual).as_deref(),
        Some("10.0.4.7")
    );
    assert_eq!(
        recorded_before(None, &["10.0.4.7".to_string()], actual).as_deref(),
        Some("10.0.4.7")
    );
    assert_eq!(
        recorded_before(None, &[], actual),
        None,
        "nothing was recorded before"
    );
}

/// Without the addresses other records name, a create could hand one
/// of them to the new container: it is refused instead.
#[tokio::test]
async fn a_create_is_refused_when_the_reserved_addresses_cannot_be_read() {
    use crate::services::test_support::*;
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection lost".to_string())])
            .into_connection(),
    );
    let manager = control_plane_manager_with_db(db);
    let parameters = HashMap::from([(COMPUTE_IP.to_string(), "10.0.4.254".into())]);
    let error = manager
        .overlay_hint_for(21, 4, &parameters)
        .await
        .expect_err("the create does not go ahead");
    let message = error.to_string();
    assert!(
        matches!(
            error,
            ExternalServiceError::InitializationFailed { id: 21, .. }
        ) && message.contains("node 4"),
        "{message}"
    );
}

/// A new cluster member on a node never gets an address another record
/// there still names: it is created with those reserved, as a
/// standalone create is, and no address to keep.
#[tokio::test]
async fn a_cluster_member_create_reserves_the_addresses_other_records_name() {
    use crate::services::test_support::*;
    let row = |ip: &str| {
        std::collections::BTreeMap::from([(
            "ip".to_string(),
            sea_orm::Value::String(Some(Box::new(ip.to_string()))),
        )])
    };
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![row("10.0.4.9"), row("10.0.4.12")]])
            .into_connection(),
    );
    let manager = control_plane_manager_with_db(db.clone());
    let hint = manager
        .cluster_member_overlay_hint(21, 4)
        .await
        .expect("the reserved addresses are read");
    assert_eq!(hint.preferred, None);
    assert_eq!(
        hint.reserved,
        vec![
            "10.0.4.9".parse::<Ipv4Addr>().unwrap(),
            "10.0.4.12".parse::<Ipv4Addr>().unwrap()
        ]
    );
    drop(manager);
    let log = format!(
        "{:?}",
        Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log()
    );
    assert!(log.contains("Int(Some(4))"), "read for node 4: {log}");
}

/// A heartbeat that moves nothing costs two queries however many
/// services the node runs: its services, whose parameters come from the
/// rows read, and the records of those on the report, in one batch.
#[tokio::test]
async fn a_heartbeat_with_nothing_moved_reads_services_and_records_once() {
    use crate::services::test_support::*;
    let service = |id: i32, container: &str, ip: &str| {
        let mut model = encrypted_service_model(
            id,
            serde_json::json!({
                "container_name": container,
                "port": "5432",
                "compute_ip": ip,
            }),
        );
        model.node_id = Some(4);
        model
    };
    let record = |id: i64, owner_id: i64, ip: &str| temps_entities::service_endpoints::Model {
        id,
        fqdn: format!("svc-{owner_id}.temps.local"),
        record_type: "A".to_string(),
        target_ip: Some(ip.to_string()),
        target_port: Some(5432),
        ttl: 30,
        owner_kind: "service_role".to_string(),
        owner_id,
        node_id: Some(4),
        generation: 1,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![
                service(11, "postgres-a", "10.0.4.254"),
                service(12, "postgres-b", "10.0.4.253"),
                service(13, "postgres-gone", "10.0.4.252"),
            ]])
            .append_query_results([vec![
                record(1, 11, "10.0.4.254"),
                record(2, 12, "10.0.4.253"),
            ]])
            .into_connection(),
    );
    let manager = control_plane_manager_with_db(db.clone());
    let observed = [
        ("postgres-a".to_string(), "10.0.4.254".parse().unwrap()),
        ("postgres-b".to_string(), "10.0.4.253".parse().unwrap()),
    ];

    let moved = manager
        .follow_standalone_service_addresses(4, &observed, &unstamped(), &|_| {})
        .await
        .unwrap()
        .moved;

    assert!(moved.is_empty(), "{moved:?}");
    drop(manager);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    assert_eq!(log.len(), 2, "{log:#?}");
    let records = format!("{:?}", log[1]);
    assert!(
        records.contains("service_endpoints") && records.contains("IN"),
        "{records}"
    );
}

/// A service whose move failed (its store hit a database error) leaves the
/// report unfollowed: the heartbeat follower answers with an error, so the
/// queue keeps the report retryable instead of recording it as followed.
#[tokio::test]
async fn a_failed_move_leaves_the_report_retryable() {
    use crate::services::test_support::*;
    let mut service = encrypted_service_model(
        11,
        serde_json::json!({
            "container_name": "postgres-a",
            "port": "5432",
            "compute_ip": "10.0.4.253",
        }),
    );
    service.node_id = Some(4);
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![service]])
            .append_query_results([Vec::<temps_entities::service_endpoints::Model>::new()])
            .append_exec_errors([sea_orm::DbErr::Custom(
                "connection reset while storing".to_string(),
            )])
            .into_connection(),
    );
    let manager = Arc::new(control_plane_manager_with_db(db));
    let follower = StandaloneAddressFollower::new(manager, None);
    let observed = [("postgres-a".to_string(), "10.0.4.254".parse().unwrap())];

    let result = follower
        .follow_service_addresses(4, &observed, &unstamped())
        .await;

    assert!(result.is_err(), "{result:?}");
}

/// A stamped report that confirms a stored address, with nothing later to
/// record than the order stored with it (a resent report), costs the same
/// two reads and writes nothing: the row read already shows it.
#[tokio::test]
async fn a_resent_confirming_report_writes_nothing() {
    use crate::services::test_support::*;
    let mut service = encrypted_service_model(
        21,
        serde_json::json!({
            "container_name": "postgres-a",
            "port": "5432",
            "compute_ip": "10.0.4.254",
            "compute_ip_observed": "test-agent-boot/5",
        }),
    );
    service.node_id = Some(4);
    let record = temps_entities::service_endpoints::Model {
        id: 1,
        fqdn: "svc-21.temps.local".to_string(),
        record_type: "A".to_string(),
        target_ip: Some("10.0.4.254".to_string()),
        target_port: Some(5432),
        ttl: 30,
        owner_kind: "service_role".to_string(),
        owner_id: 21,
        node_id: Some(4),
        generation: 1,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let db = Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![service]])
            .append_query_results([vec![record]])
            .into_connection(),
    );
    let manager = control_plane_manager_with_db(db.clone());
    let observed = [("postgres-a".to_string(), "10.0.4.254".parse().unwrap())];
    let resent = ObservationOrder::Stamped(ObservationStamp {
        boot: "test-agent-boot".to_string(),
        seq: 5,
    });

    let moved = manager
        .follow_standalone_service_addresses(4, &observed, &resent, &|_| {})
        .await
        .unwrap()
        .moved;

    assert!(moved.is_empty(), "{moved:?}");
    drop(manager);
    let log = Arc::try_unwrap(db)
        .unwrap_or_else(|_| panic!("db still has owners"))
        .into_transaction_log();
    assert_eq!(log.len(), 2, "{log:#?}");
}

/// A settings save that lands while a moved address is being stored is
/// kept: the address is merged into the configuration under the row
/// lock, not into a copy read before the save.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn storing_an_address_keeps_a_setting_saved_meanwhile() {
    use crate::services::test_support::*;
    use sea_orm::TransactionTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let parameters = |max_connections: &str| -> HashMap<String, serde_json::Value> {
        HashMap::from([
            ("container_name".to_string(), "postgres-limitsdb".into()),
            ("max_connections".to_string(), max_connections.into()),
            (COMPUTE_IP.to_string(), "10.0.4.254".into()),
        ])
    };
    let service = external_services::ActiveModel {
        name: Set("limitsdb".to_string()),
        service_type: Set("postgres".to_string()),
        status: Set("running".to_string()),
        topology: Set("standalone".to_string()),
        config: Set(Some(
            manager.encrypt_parameters(&parameters("100")).unwrap(),
        )),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    // A settings save holds the row lock while the address is stored.
    let save = db.begin().await.unwrap();
    let locked = external_services::Entity::find_by_id(service.id)
        .lock_exclusive()
        .one(&save)
        .await
        .unwrap()
        .unwrap();
    let store = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager
                .store_compute_ip_if(service.id, None, "10.0.4.252", &unstamped())
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut update: external_services::ActiveModel = locked.into();
    update.config = Set(Some(
        manager.encrypt_parameters(&parameters("200")).unwrap(),
    ));
    update.update(&save).await.unwrap();
    save.commit().await.unwrap();
    store.await.unwrap().unwrap();

    let stored = manager.get_service_parameters(service.id).await.unwrap();
    assert_eq!(
        stored.get("max_connections"),
        Some(&serde_json::Value::from("200")),
        "the setting saved meanwhile is kept: {stored:?}"
    );
    assert_eq!(stored_compute_ip(&stored).as_deref(), Some("10.0.4.252"));
}

/// The reported failure: the recreated container holds .9 while the
/// stored address and the record still name .7.
#[test]
fn a_container_on_another_address_than_recorded_has_drifted() {
    let seen = observed(&[("postgres-appdb", "10.0.4.9"), ("redis-cache", "10.0.4.7")]);
    assert_eq!(
        drifted_address(
            "postgres-appdb",
            Some("10.0.4.7"),
            &["10.0.4.7".to_string()],
            &seen
        ),
        Some("10.0.4.9".parse().unwrap())
    );
}

#[test]
fn a_record_left_behind_is_drift_even_when_the_stored_address_moved() {
    let seen = observed(&[("postgres-appdb", "10.0.4.9")]);
    assert_eq!(
        drifted_address(
            "postgres-appdb",
            Some("10.0.4.9"),
            &["10.0.4.7".to_string()],
            &seen
        ),
        Some("10.0.4.9".parse().unwrap())
    );
    // A service that never stored one gets the one its container holds.
    assert_eq!(
        drifted_address("postgres-appdb", None, &[], &seen),
        Some("10.0.4.9".parse().unwrap())
    );
}

#[test]
fn nothing_moves_when_everything_names_the_held_address_or_it_is_not_running() {
    let seen = observed(&[("postgres-appdb", "10.0.4.9")]);
    assert_eq!(
        drifted_address(
            "postgres-appdb",
            Some(" 10.0.4.9 "),
            &["10.0.4.9".to_string()],
            &seen
        ),
        None
    );
    // Not running on the overlay: the report says nothing about it.
    assert_eq!(
        drifted_address(
            "postgres-other",
            Some("10.0.4.7"),
            &["10.0.4.7".to_string()],
            &seen
        ),
        None
    );
}

#[test]
fn the_alarm_names_the_service_node_and_both_addresses() {
    let drift = ServiceAddressDrift {
        service_id: 12,
        service_name: "appdb".into(),
        node_id: 3,
        container_name: "postgres-appdb".into(),
        recorded: Some("10.0.4.7".into()),
        published_before: Some("10.0.4.7".into()),
        actual: "10.0.4.9".parse().unwrap(),
    };
    let alarm = StandaloneAddressFollower::alarm_for(&drift);
    assert_eq!(alarm.alarm_type, AlarmType::ServiceAddressDrift);
    assert_eq!(alarm.service_id, Some(12));
    assert!(alarm.title.contains("appdb") && alarm.title.contains("node 3"));
    assert!(alarm.message.contains("10.0.4.7") && alarm.message.contains("10.0.4.9"));
    assert_eq!(alarm.metadata.unwrap()["node_id"], 3);
}

/// The alarm says where the service's DNS record sent connections, not the
/// address stored before: a failed publish left the record on .250 while
/// .252 was stored, and the heartbeat moved both to .254. With no record
/// naming another address, it claims none.
#[test]
fn the_alarm_names_the_address_the_record_named() {
    let drift = |published_before: Option<&str>| ServiceAddressDrift {
        service_id: 12,
        service_name: "appdb".into(),
        node_id: 3,
        container_name: "postgres-appdb".into(),
        recorded: Some("10.0.4.252".into()),
        published_before: published_before.map(str::to_string),
        actual: "10.0.4.254".parse().unwrap(),
    };
    let alarm = StandaloneAddressFollower::alarm_for(&drift(Some("10.0.4.250")));
    assert!(
        alarm.message.contains("record named 10.0.4.250")
            && alarm.message.contains("whatever held 10.0.4.250"),
        "{}",
        alarm.message
    );
    assert!(
        !alarm.message.contains("whatever held 10.0.4.252"),
        "{}",
        alarm.message
    );
    assert_eq!(alarm.metadata.unwrap()["published_before"], "10.0.4.250");

    let alarm = StandaloneAddressFollower::alarm_for(&drift(None));
    assert!(
        !alarm.message.contains("whatever held"),
        "{}",
        alarm.message
    );
    assert!(alarm.message.contains("10.0.4.254"), "{}", alarm.message);
}

/// The record's previous address is the first published one naming
/// another address, and none when every record names the held one.
#[test]
fn the_address_the_record_named_is_one_it_published() {
    let actual: IpAddr = "10.0.4.254".parse().unwrap();
    assert_eq!(
        published_before(&["10.0.4.250".to_string()], actual).as_deref(),
        Some("10.0.4.250")
    );
    assert_eq!(published_before(&["10.0.4.254".to_string()], actual), None);
    assert_eq!(published_before(&[], actual), None);
}

/// The follower leaves a service whose container runs under the legacy
/// bare name alone (the report cannot tell it is that service's), stores
/// the address of a service whose name has no DNS label without reporting
/// a move it never published, and the live lookup never stores over an
/// address stored while it asked.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_heartbeat_ignores_legacy_names_and_skips_services_without_a_record() {
    use crate::services::test_support::*;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id: i32 = db
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
             labels, capacity, compute_cidr) VALUES ('legacy-name-node', \
             'legacy-name-hash', 'http://127.0.0.1:9', '10.0.0.3', 'worker', 'active', \
             '{}', '{}', '10.0.4.0/24') RETURNING id"
                .to_string(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    let insert = |name: &str, parameters: HashMap<String, serde_json::Value>| {
        external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("standalone".to_string()),
            node_id: Set(Some(node_id)),
            config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
            ..Default::default()
        }
    };
    // Created by an earlier release: no persisted container name, and
    // the container runs under the bare service name.
    let orders = insert(
        "orders",
        HashMap::from([
            ("port".to_string(), "5432".into()),
            (COMPUTE_IP.to_string(), "10.0.4.254".into()),
        ]),
    )
    .insert(db.as_ref())
    .await
    .unwrap();
    manager
        .register_standalone_service_dns(orders.id)
        .await
        .unwrap()
        .expect("record published");
    // A name with no DNS label: it never has a record.
    let unnamed = insert(
        "!!!",
        HashMap::from([
            ("container_name".to_string(), "postgres-unnamed".into()),
            ("port".to_string(), "5432".into()),
            (COMPUTE_IP.to_string(), "10.0.4.250".into()),
        ]),
    )
    .insert(db.as_ref())
    .await
    .unwrap();

    let observed = [
        ("orders".to_string(), "10.0.4.252".parse().unwrap()),
        (
            "postgres-unnamed".to_string(),
            "10.0.4.249".parse().unwrap(),
        ),
    ];
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &unstamped(), &|_| {})
        .await
        .unwrap()
        .moved;
    assert!(moved.is_empty(), "nothing published moved: {moved:?}");
    let records = manager
        .dns_registry
        .list_by_owner(
            temps_dns::InternalOwnerKind::ServiceRole,
            i64::from(orders.id),
        )
        .await
        .unwrap();
    assert!(
        !records.is_empty()
            && records
                .iter()
                .all(|r| r.target_ip.as_deref() == Some("10.0.4.254")),
        "a legacy-named container is not followed: {records:?}"
    );
    let stored = |id: i32| {
        let manager = manager.clone();
        async move { stored_compute_ip(&manager.get_service_parameters(id).await.unwrap()) }
    };
    assert_eq!(stored(unnamed.id).await.as_deref(), Some("10.0.4.249"));
    assert!(manager
        .dns_registry
        .list_by_owner(
            temps_dns::InternalOwnerKind::ServiceRole,
            i64::from(unnamed.id),
        )
        .await
        .unwrap()
        .is_empty());

    assert_eq!(stored(orders.id).await.as_deref(), Some("10.0.4.254"));

    // A lookup that read .253 before .254 was stored does not store its
    // answer over it, and is told the newer address.
    let now = manager
        .store_compute_ip_if(
            orders.id,
            Some(Some("10.0.4.253")),
            "10.0.4.9",
            &unstamped(),
        )
        .await
        .unwrap();
    assert_eq!(now.as_deref(), Some("10.0.4.254"));
    assert_eq!(stored(orders.id).await.as_deref(), Some("10.0.4.254"));
    let now = manager
        .store_compute_ip_if(
            orders.id,
            Some(Some("10.0.4.254")),
            "10.0.4.9",
            &unstamped(),
        )
        .await
        .unwrap();
    assert_eq!(now.as_deref(), Some("10.0.4.9"));
    assert_eq!(stored(orders.id).await.as_deref(), Some("10.0.4.9"));
}

/// Inserts a worker node for a Docker DB test and returns its ID.
#[cfg(feature = "docker-tests")]
async fn insert_worker_node(db: &sea_orm::DatabaseConnection, name: &str) -> i32 {
    use sea_orm::ConnectionTrait;
    db.query_one(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
         labels, capacity, compute_cidr) VALUES ($1, $2, 'http://127.0.0.1:9', \
         '10.0.0.4', 'worker', 'active', '{}', '{}', '10.0.4.0/24') RETURNING id",
        [name.into(), format!("{name}-hash").into()],
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "id")
    .unwrap()
}

/// A worker standalone postgres service stored on `ip`, for Docker DB
/// tests.
#[cfg(feature = "docker-tests")]
fn worker_service(
    manager: &ExternalServiceManager,
    node_id: i32,
    name: &str,
    topology: &str,
    ip: &str,
) -> external_services::ActiveModel {
    let parameters: HashMap<String, serde_json::Value> = HashMap::from([
        (
            "container_name".to_string(),
            format!("postgres-{name}").into(),
        ),
        ("port".to_string(), "5432".into()),
        (COMPUTE_IP.to_string(), ip.into()),
    ]);
    external_services::ActiveModel {
        name: Set(name.to_string()),
        service_type: Set("postgres".to_string()),
        status: Set("running".to_string()),
        topology: Set(topology.to_string()),
        node_id: Set(Some(node_id)),
        config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
        ..Default::default()
    }
}

/// A new cluster member never gets an address one of its own cluster's
/// members is recorded on: the cluster's role records may still name
/// it after that member's container is gone.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_cluster_member_create_reserves_its_own_clusters_member_addresses() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "cluster-hint-node").await;
    let cluster = worker_service(&manager, node_id, "pgcluster", "cluster", "10.0.4.20")
        .insert(db.as_ref())
        .await
        .unwrap();
    temps_entities::service_members::ActiveModel {
        service_id: Set(cluster.id),
        node_id: Set(Some(node_id)),
        role: Set("primary".to_string()),
        container_name: Set("pgcluster-0".to_string()),
        compute_ip: Set(Some("10.0.4.5".to_string())),
        status: Set("running".to_string()),
        ordinal: Set(0),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();

    let hint = manager
        .cluster_member_overlay_hint(cluster.id, node_id)
        .await
        .unwrap();
    assert_eq!(hint.preferred, None);
    assert!(
        hint.reserved.contains(&"10.0.4.5".parse().unwrap()),
        "{hint:?}"
    );
}

/// A publish that set out with an address older than the one stored
/// since writes the stored one, and waits for a publish holding the
/// service's record lock instead of interleaving with it.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_publish_that_raced_a_newer_store_writes_the_newer_address() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "record-lock-node").await;
    let service = worker_service(&manager, node_id, "racedb", "standalone", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();
    let record_ips = || {
        let manager = manager.clone();
        async move {
            manager
                .dns_registry
                .list_by_owner(
                    temps_dns::InternalOwnerKind::ServiceRole,
                    i64::from(service.id),
                )
                .await
                .unwrap()
                .into_iter()
                .filter_map(|r| r.target_ip)
                .collect::<Vec<_>>()
        }
    };

    // A heartbeat stored .252; a publish that read .254 before it runs
    // now, and writes .252.
    manager
        .store_compute_ip_if(service.id, None, "10.0.4.252", &unstamped())
        .await
        .unwrap();
    let published = manager
        .publish_standalone_service_record_at(service.id, Some("10.0.4.254"))
        .await
        .unwrap()
        .expect("record published");
    assert_eq!(published.1, "10.0.4.252");
    let ips = record_ips().await;
    assert!(
        !ips.is_empty() && ips.iter().all(|ip| ip == "10.0.4.252"),
        "{ips:?}"
    );

    // While the service's record lock alone is held (not the DNS generation
    // lock every DNS writer also takes), a publish queues on exactly that
    // lock and finishes once it is released.
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let key = |service_id: i32| {
        sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock(hashtextextended('external-service-record:' || $1, 0))",
            [service_id.to_string().into()],
        )
    };
    let held = db.begin().await.unwrap();
    held.execute(key(service.id)).await.unwrap();
    let waiting = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager
                .publish_standalone_service_record_at(service.id, Some("10.0.4.252"))
                .await
        }
    });
    let queued_on_the_record_lock = || {
        let db = db.clone();
        async move {
            db.query_one(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT count(*) AS waiting FROM pg_locks \
                 WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1 \
                 AND ((classid::bigint << 32) | objid::bigint) = \
                     hashtextextended('external-service-record:' || $1, 0)",
                [service.id.to_string().into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<i64>("", "waiting")
            .unwrap()
                > 0
        }
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while !queued_on_the_record_lock().await {
        assert!(
            !waiting.is_finished() && tokio::time::Instant::now() < deadline,
            "the publish never queued on the service's record lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!waiting.is_finished(), "waits for the record lock");
    held.commit().await.unwrap();
    waiting.await.unwrap().unwrap().expect("record published");
}

/// A worker's DNS write and a node's removal take their locks in one
/// order (the DNS generation, then the node row), so running them at once
/// queues one behind the other and both finish. The removal here takes
/// the locks `NodeService::remove_with` takes, in its order, while the
/// write holds its record lock and then publishes.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_worker_dns_write_and_a_node_removal_both_finish() {
    use crate::services::test_support::*;
    use sea_orm::{ActiveModelTrait, TransactionTrait};
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "removal-order-node").await;
    let service = worker_service(&manager, node_id, "orderdb", "standalone", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();

    // The write takes its record lock first...
    let (held, stored) = manager.lock_worker_record(service.id).await.unwrap();
    assert_eq!(stored.as_deref(), Some("10.0.4.254"));
    // ...then the removal starts: the generation lock, then the node row.
    let removal = tokio::spawn({
        let db = db.clone();
        async move {
            let txn = db.begin().await.map_err(|e| e.to_string())?;
            temps_dns::DnsRegistry::delete_node_endpoints_in(&txn, node_id)
                .await
                .map_err(|e| e.to_string())?;
            temps_entities::nodes::Entity::find_by_id(node_id)
                .lock_exclusive()
                .one(&txn)
                .await
                .map_err(|e| e.to_string())?;
            // It would refuse: the node still runs a service.
            txn.rollback().await.map_err(|e| e.to_string())
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    // ...and the write publishes in its transaction.
    let draft = temps_dns::EndpointDraft {
        fqdn: "orderdb.temps.local".to_string(),
        record_type: temps_dns::InternalRecordType::A,
        target_ip: stored,
        target_port: Some(5432),
        ttl: 30,
        owner_kind: temps_dns::InternalOwnerKind::ServiceRole,
        owner_id: i64::from(service.id),
        node_id: Some(node_id),
    };
    let published = tokio::time::timeout(
        Duration::from_secs(10),
        temps_dns::DnsRegistry::replace_endpoints_for_owner_in(
            &held,
            temps_dns::InternalOwnerKind::ServiceRole,
            i64::from(service.id),
            &[draft],
        ),
    )
    .await
    .expect("the write finishes");
    published.expect("the write is not aborted as a deadlock");
    held.commit().await.expect("the write commits");
    tokio::time::timeout(Duration::from_secs(10), removal)
        .await
        .expect("the removal finishes")
        .unwrap()
        .expect("the removal is not aborted as a deadlock");
}

/// The `seq`-th observation of one agent process.
#[cfg(feature = "docker-tests")]
fn stamp(seq: u64) -> ObservationOrder {
    ObservationOrder::Stamped(ObservationStamp {
        boot: "test-agent-boot".to_string(),
        seq,
    })
}

/// An observation from an agent that does not stamp, received now.
fn unstamped() -> ObservationOrder {
    ObservationOrder::Received(Utc::now())
}

/// An observation from an agent that does not stamp, received `secs`
/// seconds after a fixed instant.
#[cfg(feature = "docker-tests")]
fn received(secs: i64) -> ObservationOrder {
    ObservationOrder::Received(
        DateTime::from_timestamp(1_900_000_000 + secs, 0).expect("a valid instant"),
    )
}

/// Wait, at most 10 s, until service `service_id` stores `ip`.
#[cfg(feature = "docker-tests")]
async fn wait_until_stored(manager: &ExternalServiceManager, service_id: i32, ip: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let parameters = manager.get_service_parameters(service_id).await.unwrap();
        if stored_compute_ip(&parameters).as_deref() == Some(ip) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "service {service_id} never stored {ip}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A move reports the address its record was written with: one stored
/// while the follower waited for the record lock wins, and the drift names
/// it rather than the address the heartbeat reported.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_move_reports_the_address_its_record_was_written_with() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "reported-address-node").await;
    let service = worker_service(&manager, node_id, "racedb", "standalone", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();
    manager
        .register_standalone_service_dns(service.id)
        .await
        .unwrap()
        .expect("record published");

    // Another publish holds the record lock while the heartbeat's follow
    // stores .252 and waits for it; once .252 is stored, the agent's later
    // answer stores .251.
    let (held, _) = manager.lock_worker_record(service.id).await.unwrap();
    let follow = tokio::spawn({
        let manager = manager.clone();
        async move {
            let observed = [("postgres-racedb".to_string(), "10.0.4.252".parse().unwrap())];
            manager
                .follow_standalone_service_addresses(node_id, &observed, &stamp(2), &|_| {})
                .await
        }
    });
    wait_until_stored(&manager, service.id, "10.0.4.252").await;
    assert!(!follow.is_finished(), "waits for the record lock");
    manager
        .store_compute_ip_if(service.id, None, "10.0.4.251", &stamp(3))
        .await
        .unwrap();
    held.commit().await.unwrap();

    let moved = follow.await.unwrap().unwrap().moved;
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0].actual, "10.0.4.251".parse::<IpAddr>().unwrap());
}

/// A heartbeat report that waited in its queue (or was resent) while the
/// agent answered a status call and its answer was stored does not move
/// the service back: the agent observed it before that answer, so neither
/// the stored address nor the record changes. A report it made later
/// still moves it.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_report_older_than_the_stored_address_does_not_move_it_back() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "delayed-report-node").await;
    let service = worker_service(&manager, node_id, "laterdb", "standalone", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();
    manager
        .register_standalone_service_dns(service.id)
        .await
        .unwrap()
        .expect("record published");

    // The agent's answer, observed after the queued report (seq 2), puts
    // the recreated container on .251.
    assert_eq!(
        manager
            .store_compute_ip_if(service.id, None, "10.0.4.251", &stamp(3))
            .await
            .unwrap()
            .as_deref(),
        Some("10.0.4.251")
    );
    manager
        .register_standalone_service_dns(service.id)
        .await
        .unwrap()
        .expect("record published");

    // The queued report, observed before it, is followed only now.
    let observed = [(
        "postgres-laterdb".to_string(),
        "10.0.4.252".parse().unwrap(),
    )];
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &stamp(2), &|_| {})
        .await
        .unwrap()
        .moved;
    assert!(moved.is_empty(), "{moved:?}");
    let parameters = manager.get_service_parameters(service.id).await.unwrap();
    assert_eq!(
        stored_compute_ip(&parameters).as_deref(),
        Some("10.0.4.251")
    );
    assert_eq!(stored_observation(&parameters), Some(stamp(3)));
    let records = manager
        .dns_registry
        .list_by_owner(
            temps_dns::InternalOwnerKind::ServiceRole,
            i64::from(service.id),
        )
        .await
        .unwrap();
    assert!(
        !records.is_empty()
            && records
                .iter()
                .all(|r| r.target_ip.as_deref() == Some("10.0.4.251")),
        "{records:?}"
    );

    // A report the agent made after its answer is followed.
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &stamp(4), &|_| {})
        .await
        .unwrap()
        .moved;
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0].actual, "10.0.4.252".parse::<IpAddr>().unwrap());
}

/// An agent answer that confirms the stored address is recorded as the
/// newest observation of it, without a move or a DNS write: a heartbeat
/// report the agent made before it, still queued and naming another
/// address, does not move the service afterwards.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_live_confirmation_outranks_an_older_queued_report() {
    use crate::services::test_support::*;
    use axum::{extract::Path, routing::get, Json, Router};
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    // The agent answers that the container is on .254, as its 3rd
    // observation.
    let app = Router::new().route(
        "/agent/services/{name}/status",
        get(|Path(name): Path<String>| async move {
            Json(serde_json::json!({
                "success": true,
                "data": {
                    "container_name": name,
                    "container_id": "id-confirmdb",
                    "running": true,
                    "health": null,
                    "compute_ip": "10.0.4.254",
                    "observed": { "boot": "test-agent-boot", "seq": 3 },
                },
                "error": null,
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent_port = listener.local_addr().unwrap().port();
    let agent = tokio::spawn(async move { axum::serve(listener, app).await });
    let token = manager
        .encryption_service
        .encrypt_string("agent-token")
        .unwrap();
    let node_id: i32 = db
        .query_one(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO nodes (name, token_hash, token_encrypted, address, \
             private_address, role, status, labels, capacity, compute_cidr) VALUES \
             ('confirm-node', 'confirm-hash', $1, $2, '10.0.0.6', 'worker', \
             'active', '{}', '{}', '10.0.4.0/24') RETURNING id",
            [
                token.into(),
                format!("http://127.0.0.1:{agent_port}").into(),
            ],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    let service = worker_service(&manager, node_id, "confirmdb", "standalone", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();
    manager
        .store_compute_ip_if(service.id, None, "10.0.4.254", &stamp(1))
        .await
        .unwrap();
    let published = manager
        .register_standalone_service_dns(service.id)
        .await
        .unwrap()
        .expect("record published");
    assert_eq!(published, "confirmdb.temps.local");
    let parameters = manager.get_service_parameters(service.id).await.unwrap();
    assert_eq!(
        stored_observation(&parameters),
        Some(stamp(3)),
        "the confirmation"
    );

    // The report the agent made before it (seq 2), naming .252, is followed
    // only now.
    let observed = [(
        "postgres-confirmdb".to_string(),
        "10.0.4.252".parse().unwrap(),
    )];
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &stamp(2), &|_| {})
        .await
        .unwrap()
        .moved;
    assert!(moved.is_empty(), "{moved:?}");
    let parameters = manager.get_service_parameters(service.id).await.unwrap();
    assert_eq!(
        stored_compute_ip(&parameters).as_deref(),
        Some("10.0.4.254")
    );
    agent.abort();
}

/// A heartbeat report that confirms the stored address records its later
/// order, without rewriting the record: an agent answer it made before
/// (a status call whose reply was delayed, naming another address) does
/// not move the service afterwards. A report older than the stored order
/// records nothing.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_confirming_report_outranks_an_older_delayed_answer() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "confirming-report-node").await;
    let service = worker_service(&manager, node_id, "confirmeddb", "standalone", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();
    manager
        .store_compute_ip_if(service.id, None, "10.0.4.254", &stamp(1))
        .await
        .unwrap();
    manager
        .register_standalone_service_dns(service.id)
        .await
        .unwrap()
        .expect("record published");
    let records = || {
        let manager = manager.clone();
        async move {
            manager
                .dns_registry
                .list_by_owner(
                    temps_dns::InternalOwnerKind::ServiceRole,
                    i64::from(service.id),
                )
                .await
                .unwrap()
        }
    };
    let before = records().await;

    // The heartbeat (seq 3) confirms .254.
    let observed = [(
        "postgres-confirmeddb".to_string(),
        "10.0.4.254".parse().unwrap(),
    )];
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &stamp(3), &|_| {})
        .await
        .unwrap()
        .moved;
    assert!(moved.is_empty(), "{moved:?}");
    let parameters = manager.get_service_parameters(service.id).await.unwrap();
    assert_eq!(stored_observation(&parameters), Some(stamp(3)));
    let after = records().await;
    assert_eq!(
        after
            .iter()
            .map(|r| (r.id, r.updated_at))
            .collect::<Vec<_>>(),
        before
            .iter()
            .map(|r| (r.id, r.updated_at))
            .collect::<Vec<_>>(),
        "the record is not rewritten"
    );

    // The status answer the agent gave before it (seq 2, .252) arrives now.
    let kept = manager
        .store_compute_ip_if(
            service.id,
            Some(Some("10.0.4.254")),
            "10.0.4.252",
            &stamp(2),
        )
        .await
        .unwrap();
    assert_eq!(kept.as_deref(), Some("10.0.4.254"));

    // A report older than the stored order records nothing.
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &stamp(2), &|_| {})
        .await
        .unwrap()
        .moved;
    assert!(moved.is_empty(), "{moved:?}");
    let parameters = manager.get_service_parameters(service.id).await.unwrap();
    assert_eq!(stored_observation(&parameters), Some(stamp(3)));
}

/// A heartbeat that confirms the stored address while the record still
/// names another one repairs the record and records its later order: an
/// agent answer it made before (a delayed status reply naming the record's
/// old address) does not move the service back afterwards.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_record_repair_records_the_confirming_reports_order() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "record-repair-node").await;
    let service = worker_service(&manager, node_id, "repaireddb", "standalone", "10.0.4.252")
        .insert(db.as_ref())
        .await
        .unwrap();
    manager
        .register_standalone_service_dns(service.id)
        .await
        .unwrap()
        .expect("record published");
    // .254 is stored (seq 1), but its record was never written: the record
    // is left on .252.
    manager
        .store_compute_ip_if(service.id, None, "10.0.4.254", &stamp(1))
        .await
        .unwrap();

    // The heartbeat (seq 3) confirms .254: the record is repaired.
    let observed = [(
        "postgres-repaireddb".to_string(),
        "10.0.4.254".parse().unwrap(),
    )];
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &stamp(3), &|_| {})
        .await
        .unwrap()
        .moved;
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0].actual, "10.0.4.254".parse::<IpAddr>().unwrap());
    let parameters = manager.get_service_parameters(service.id).await.unwrap();
    assert_eq!(stored_observation(&parameters), Some(stamp(3)));

    // The status answer the agent gave before it (seq 2, .252) arrives now.
    let kept = manager
        .store_compute_ip_if(
            service.id,
            Some(Some("10.0.4.254")),
            "10.0.4.252",
            &stamp(2),
        )
        .await
        .unwrap();
    assert_eq!(kept.as_deref(), Some("10.0.4.254"));
}

/// A stamp is stored beside the address, the same observation again
/// writes nothing, and an unstamped observation (an agent that does not
/// stamp) never replaces it.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn the_observation_is_stored_with_the_address() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "stamp-storage-node").await;
    let service = worker_service(&manager, node_id, "stampdb", "standalone", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();
    let observation = || {
        let manager = manager.clone();
        async move { stored_observation(&manager.get_service_parameters(service.id).await.unwrap()) }
    };
    let updated_at = || {
        let db = db.clone();
        async move {
            external_services::Entity::find_by_id(service.id)
                .one(db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .updated_at
        }
    };

    manager
        .store_compute_ip_if(service.id, None, "10.0.4.253", &stamp(5))
        .await
        .unwrap();
    assert_eq!(observation().await, Some(stamp(5)));
    let written = updated_at().await;
    manager
        .store_compute_ip_if(service.id, None, "10.0.4.253", &stamp(5))
        .await
        .unwrap();
    assert_eq!(updated_at().await, written, "nothing new to record");
    let kept = manager
        .store_compute_ip_if(service.id, None, "10.0.4.252", &unstamped())
        .await
        .unwrap();
    assert_eq!(kept.as_deref(), Some("10.0.4.253"));
    assert_eq!(observation().await, Some(stamp(5)));
}

/// Writes what a (re)create stores, as `initialize_service_remote` does: the
/// address the agent answered with, and where that answer stands.
#[cfg(feature = "docker-tests")]
async fn recreate_stores(
    manager: &ExternalServiceManager,
    service: &external_services::Model,
    db: &sea_orm::DatabaseConnection,
    ip: &str,
    observed: &ObservationOrder,
) {
    use sea_orm::ActiveModelTrait;
    let mut parameters = manager.get_service_parameters(service.id).await.unwrap();
    parameters.insert(COMPUTE_IP.to_string(), serde_json::Value::from(ip));
    record_observation(&mut parameters, Some(observed));
    let mut update: external_services::ActiveModel = service.clone().into();
    update.config = Set(Some(manager.encrypt_parameters(&parameters).unwrap()));
    update.updated_at = Set(Utc::now());
    update.update(db).await.unwrap();
}

/// A heartbeat from an agent that does not stamp, naming the old address,
/// waits in the queue while a recreate stores the new one. Followed
/// afterwards, it moves nothing: not over an address stamped by an
/// upgraded agent (ever), nor over one an unstamped agent answered after
/// the report was received. A report received after that store still
/// moves it.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn an_unstamped_report_does_not_undo_a_later_recreate() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "rolling-upgrade-node").await;
    let follow = |container: &'static str, ip: &'static str, order: ObservationOrder| {
        let manager = manager.clone();
        async move {
            let observed = [(container.to_string(), ip.parse().unwrap())];
            manager
                .follow_standalone_service_addresses(node_id, &observed, &order, &|_| {})
                .await
                .unwrap()
                .moved
        }
    };
    let stored = |id: i32| {
        let manager = manager.clone();
        async move { stored_compute_ip(&manager.get_service_parameters(id).await.unwrap()) }
    };

    // The agent was upgraded between the report and the recreate.
    let upgraded = worker_service(&manager, node_id, "upgradeddb", "standalone", "10.0.4.250")
        .insert(db.as_ref())
        .await
        .unwrap();
    recreate_stores(&manager, &upgraded, db.as_ref(), "10.0.4.251", &stamp(1)).await;
    let moved = follow("postgres-upgradeddb", "10.0.4.250", received(10)).await;
    assert!(moved.is_empty(), "{moved:?}");
    assert_eq!(stored(upgraded.id).await.as_deref(), Some("10.0.4.251"));

    // Neither agent stamps: the report was received (0) before the
    // recreate's answer (5).
    let old = worker_service(&manager, node_id, "olddb", "standalone", "10.0.4.240")
        .insert(db.as_ref())
        .await
        .unwrap();
    recreate_stores(&manager, &old, db.as_ref(), "10.0.4.241", &received(5)).await;
    let moved = follow("postgres-olddb", "10.0.4.240", received(0)).await;
    assert!(moved.is_empty(), "{moved:?}");
    assert_eq!(stored(old.id).await.as_deref(), Some("10.0.4.241"));

    // A report received after the recreate's answer is followed.
    let moved = follow("postgres-olddb", "10.0.4.242", received(6)).await;
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(stored(old.id).await.as_deref(), Some("10.0.4.242"));
}

/// Each move is handed off as soon as its record is written, before
/// the rest of the report is followed: a follow cut short after a move
/// still raises that move's alarm.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_move_is_handed_off_before_the_rest_is_followed() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "hand-off-node").await;
    for (name, ip) in [("firstdb", "10.0.4.254"), ("seconddb", "10.0.4.253")] {
        let service = worker_service(&manager, node_id, name, "standalone", ip)
            .insert(db.as_ref())
            .await
            .unwrap();
        manager
            .register_standalone_service_dns(service.id)
            .await
            .unwrap()
            .expect("record published");
    }
    let observed = [
        (
            "postgres-firstdb".to_string(),
            "10.0.4.252".parse().unwrap(),
        ),
        (
            "postgres-seconddb".to_string(),
            "10.0.4.251".parse().unwrap(),
        ),
    ];
    let handed = std::sync::Mutex::new(Vec::new());
    let first_moved = tokio::sync::Notify::new();
    let on_moved = |drift: &ServiceAddressDrift| {
        handed.lock().unwrap().push(drift.clone());
        first_moved.notify_one();
    };
    let order = unstamped();
    // Cut the follow short as soon as the first move is handed off.
    tokio::select! {
        biased;
        () = first_moved.notified() => {}
        _ = manager.follow_standalone_service_addresses(node_id, &observed, &order, &on_moved) => {
            panic!("the follow ran to its end before the first move was handed off")
        }
    }
    let handed = handed.lock().unwrap().clone();
    assert_eq!(handed.len(), 1, "{handed:?}");
}

/// Every write of a worker service's address goes through the node's
/// overlay subnet: a heartbeat move to an address outside it, a store
/// (the sweep's and the live lookup's), and a publish of an address
/// stored before the node's subnet was reallocated are all refused,
/// leaving the stored address and the record as they were.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn addresses_outside_the_nodes_subnet_are_never_stored_or_published() {
    use crate::services::test_support::*;
    use sea_orm::{ActiveModelTrait, ConnectionTrait};
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    let node_id = insert_worker_node(db.as_ref(), "subnet-check-node").await;
    let service = worker_service(&manager, node_id, "fencedb", "standalone", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();
    manager
        .register_standalone_service_dns(service.id)
        .await
        .unwrap()
        .expect("record published");
    let stored = || {
        let manager = manager.clone();
        async move { stored_compute_ip(&manager.get_service_parameters(service.id).await.unwrap()) }
    };
    let record_ips = || {
        let manager = manager.clone();
        async move {
            manager
                .dns_registry
                .list_by_owner(
                    temps_dns::InternalOwnerKind::ServiceRole,
                    i64::from(service.id),
                )
                .await
                .unwrap()
                .into_iter()
                .filter_map(|r| r.target_ip)
                .collect::<Vec<_>>()
        }
    };

    // Heartbeat follow.
    let observed = [("postgres-fencedb".to_string(), "10.0.9.9".parse().unwrap())];
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &unstamped(), &|_| {})
        .await
        .unwrap()
        .moved;
    assert!(moved.is_empty(), "{moved:?}");
    // A store, conditional (the live lookup's) or not.
    assert_eq!(
        manager
            .store_compute_ip_if(service.id, None, "10.0.9.9", &unstamped())
            .await
            .unwrap()
            .as_deref(),
        Some("10.0.4.254")
    );
    assert_eq!(
        manager
            .store_compute_ip_if(
                service.id,
                Some(Some("10.0.4.254")),
                "10.0.9.9",
                &unstamped()
            )
            .await
            .unwrap()
            .as_deref(),
        Some("10.0.4.254")
    );
    assert_eq!(stored().await.as_deref(), Some("10.0.4.254"));
    assert_eq!(record_ips().await, vec!["10.0.4.254".to_string()]);

    // The node's subnet is reallocated: the address stored before is no
    // longer published.
    db.execute_unprepared(&format!(
        "UPDATE nodes SET compute_cidr = '10.0.7.0/24' WHERE id = {node_id}"
    ))
    .await
    .unwrap();
    assert_eq!(
        manager
            .publish_standalone_service_record_at(service.id, Some("10.0.4.254"))
            .await
            .unwrap(),
        None
    );
    assert_eq!(record_ips().await, vec!["10.0.4.254".to_string()]);
}

/// The live lookup trusts only the service's own container: one
/// answering to the legacy bare name is not asked (the status call
/// cannot tell it is this service's), and an answer outside the node's
/// subnet is not stored. A canonical container inside it is.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn the_live_lookup_trusts_only_the_services_own_container_inside_the_subnet() {
    use crate::services::test_support::*;
    use axum::{extract::Path, routing::get, Json, Router};
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    // A foreign container runs as `orders`; `postgres-orders` is absent.
    let app = Router::new().route(
        "/agent/services/{name}/status",
        get(|Path(name): Path<String>| async move {
            let address = match name.as_str() {
                "orders" => Some("10.0.4.9"),
                "postgres-outdb" => Some("10.0.9.9"),
                "postgres-gooddb" => Some("10.0.4.7"),
                _ => None,
            };
            Json(serde_json::json!({
                "success": true,
                "data": {
                    "container_name": name,
                    "container_id": address.map(|_| format!("id-{name}")),
                    "running": address.is_some(),
                    "health": null,
                    "compute_ip": address,
                },
                "error": null,
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent_port = listener.local_addr().unwrap().port();
    let agent = tokio::spawn(async move { axum::serve(listener, app).await });
    let token = manager
        .encryption_service
        .encrypt_string("agent-token")
        .unwrap();
    let node_id: i32 = db
        .query_one(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO nodes (name, token_hash, token_encrypted, address, \
             private_address, role, status, labels, capacity, compute_cidr) VALUES \
             ('live-lookup-node', 'live-lookup-hash', $1, $2, '10.0.0.5', 'worker', \
             'active', '{}', '{}', '10.0.4.0/24') RETURNING id",
            [
                token.into(),
                format!("http://127.0.0.1:{agent_port}").into(),
            ],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    let insert = |name: &str, parameters: HashMap<String, serde_json::Value>| {
        external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("standalone".to_string()),
            node_id: Set(Some(node_id)),
            config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
            ..Default::default()
        }
    };
    let orders = insert(
        "orders",
        HashMap::from([
            ("port".to_string(), "5432".into()),
            (COMPUTE_IP.to_string(), "10.0.4.254".into()),
        ]),
    )
    .insert(db.as_ref())
    .await
    .unwrap();
    let stored_on = |name: &str, ip: &str| {
        HashMap::from([
            (
                "container_name".to_string(),
                serde_json::Value::from(format!("postgres-{name}")),
            ),
            ("port".to_string(), "5432".into()),
            (COMPUTE_IP.to_string(), ip.into()),
        ])
    };
    let outdb = insert("outdb", stored_on("outdb", "10.0.4.253"))
        .insert(db.as_ref())
        .await
        .unwrap();
    let gooddb = insert("gooddb", stored_on("gooddb", "10.0.4.252"))
        .insert(db.as_ref())
        .await
        .unwrap();

    for (service, expected) in [
        (&orders, "10.0.4.254"),
        (&outdb, "10.0.4.253"),
        (&gooddb, "10.0.4.7"),
    ] {
        manager
            .register_standalone_service_dns(service.id)
            .await
            .unwrap()
            .expect("record published");
        let stored = stored_compute_ip(&manager.get_service_parameters(service.id).await.unwrap());
        assert_eq!(stored.as_deref(), Some(expected), "{}", service.name);
        let records = manager
            .dns_registry
            .list_by_owner(
                temps_dns::InternalOwnerKind::ServiceRole,
                i64::from(service.id),
            )
            .await
            .unwrap();
        assert!(
            !records.is_empty()
                && records
                    .iter()
                    .all(|r| r.target_ip.as_deref() == Some(expected)),
            "{}: {records:?}",
            service.name
        );
    }
    agent.abort();
}

/// With a one-connection pool, a worker record is still published: the
/// record lock and the write share one connection.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_worker_record_is_published_on_a_one_connection_pool() {
    use crate::services::test_support::*;
    use sea_orm::ActiveModelTrait;
    let (manager, test_db) = setup_test_manager_or_skip!();
    let node_id = insert_worker_node(test_db.db.as_ref(), "one-connection-node").await;
    let service = worker_service(&manager, node_id, "tinydb", "standalone", "10.0.4.254")
        .insert(test_db.db.as_ref())
        .await
        .unwrap();
    let mut options = sea_orm::ConnectOptions::new(test_db.database_url.clone());
    options
        .max_connections(1)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(5));
    let single = Arc::new(sea_orm::Database::connect(options).await.unwrap());
    let docker = Arc::new(bollard::Docker::connect_with_local_defaults().unwrap());
    let small = ExternalServiceManager::new(
        single.clone(),
        manager.encryption_service.clone(),
        docker,
        Arc::new(temps_dns::DnsRegistry::new(single)),
    );
    let published = tokio::time::timeout(
        Duration::from_secs(20),
        small.publish_standalone_service_record_at(service.id, Some("10.0.4.254")),
    )
    .await
    .expect("never waits for a second connection")
    .expect("published");
    assert_eq!(published.map(|(_, ip)| ip).as_deref(), Some("10.0.4.254"));
}

/// A node whose agent API accepts connections but never answers (its
/// heartbeats still arrive) gets its records moved and republished
/// within the heartbeat's budget, on the reported address: following
/// never waits on the agent.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_heartbeat_repairs_records_when_the_agent_api_never_answers() {
    use crate::services::test_support::*;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    // Accepts every connection and never writes a byte back.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent_port = listener.local_addr().unwrap().port();
    let silent_agent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    // With a token, so the lookup really dials the agent and waits.
    let token = manager
        .encryption_service
        .encrypt_string("agent-token")
        .unwrap();
    let node_id: i32 = db
        .query_one(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO nodes (name, token_hash, token_encrypted, address, \
             private_address, role, status, labels, capacity, compute_cidr) VALUES \
             ('silent-agent-node', 'silent-agent-hash', $1, $2, '10.0.0.2', 'worker', \
             'active', '{}', '{}', '10.0.4.0/24') RETURNING id",
            [
                token.into(),
                format!("http://127.0.0.1:{agent_port}").into(),
            ],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    let parameters: HashMap<String, serde_json::Value> = HashMap::from([
        ("container_name".to_string(), "postgres-quietdb".into()),
        ("port".to_string(), "5432".into()),
        (COMPUTE_IP.to_string(), "10.0.4.254".into()),
    ]);
    let service = external_services::ActiveModel {
        name: Set("quietdb".to_string()),
        service_type: Set("postgres".to_string()),
        status: Set("running".to_string()),
        topology: Set("standalone".to_string()),
        node_id: Set(Some(node_id)),
        config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    // Published on the stored .254 (the live lookup gives up on the
    // silent agent and falls back).
    manager
        .register_standalone_service_dns(service.id)
        .await
        .unwrap()
        .expect("record published");
    let record_ips = || {
        let manager = manager.clone();
        async move {
            manager
                .dns_registry
                .list_by_owner(
                    temps_dns::InternalOwnerKind::ServiceRole,
                    i64::from(service.id),
                )
                .await
                .unwrap()
                .into_iter()
                .filter_map(|r| r.target_ip)
                .collect::<Vec<_>>()
        }
    };
    // The heartbeat path's budget (`STANDALONE_FOLLOW_BUDGET` in
    // temps-nodes).
    let budget = Duration::from_secs(3);

    // The container was recreated on .252.
    let observed = [(
        "postgres-quietdb".to_string(),
        "10.0.4.252".parse().unwrap(),
    )];
    let moved = tokio::time::timeout(
        budget,
        manager.follow_standalone_service_addresses(node_id, &observed, &unstamped(), &|_| {}),
    )
    .await
    .expect("following never waits on the silent agent")
    .unwrap()
    .moved;
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0].actual, "10.0.4.252".parse::<IpAddr>().unwrap());
    let ips = record_ips().await;
    assert!(
        !ips.is_empty() && ips.iter().all(|ip| ip == "10.0.4.252"),
        "{ips:?}"
    );

    // A record lost after the address was stored is republished from
    // the next report, also without waiting on the agent.
    manager
        .dns_registry
        .delete_by_owner(
            temps_dns::InternalOwnerKind::ServiceRole,
            i64::from(service.id),
        )
        .await
        .unwrap();
    let moved = tokio::time::timeout(
        budget,
        manager.follow_standalone_service_addresses(node_id, &observed, &unstamped(), &|_| {}),
    )
    .await
    .expect("republishing never waits on the silent agent")
    .unwrap()
    .moved;
    assert!(moved.is_empty(), "{moved:?}");
    let ips = record_ips().await;
    assert!(
        !ips.is_empty() && ips.iter().all(|ip| ip == "10.0.4.252"),
        "{ips:?}"
    );
    silent_agent.abort();
}

/// The reported failure end to end on a real database: a worker's
/// database was recreated on another overlay address while its stored
/// address and record kept the old one. The node's next heartbeat moves
/// both, and leaves the service on the old address's new holder alone.
#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn a_heartbeat_moves_a_recreated_worker_services_record_and_address() {
    use crate::services::test_support::*;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Statement};
    let (manager, test_db) = setup_test_manager_or_skip!();
    let db = test_db.db.clone();
    // An agent address nothing listens on: the live lookup falls back.
    let node_id: i32 = db
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
             labels, capacity, compute_cidr) VALUES ('addr-follow-node', \
             'addr-follow-hash', 'http://127.0.0.1:9', '10.0.0.1', 'worker', 'active', \
             '{}', '{}', '10.0.4.0/24') RETURNING id"
                .to_string(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();
    let insert = |name: &str, ip: &str| {
        let parameters: HashMap<String, serde_json::Value> = HashMap::from([
            (
                "container_name".to_string(),
                format!("postgres-{name}").into(),
            ),
            ("port".to_string(), "5432".into()),
            (COMPUTE_IP.to_string(), ip.into()),
        ]);
        external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set("standalone".to_string()),
            node_id: Set(Some(node_id)),
            config: Set(Some(manager.encrypt_parameters(&parameters).unwrap())),
            ..Default::default()
        }
    };
    let appdb = insert("appdb", "10.0.4.254")
        .insert(db.as_ref())
        .await
        .unwrap();
    let other = insert("otherdb", "10.0.4.253")
        .insert(db.as_ref())
        .await
        .unwrap();
    for service in [&appdb, &other] {
        manager
            .register_standalone_service_dns(service.id)
            .await
            .unwrap()
            .expect("record published");
    }

    // appdb's container was recreated on .252.
    let observed = [
        ("postgres-appdb".to_string(), "10.0.4.252".parse().unwrap()),
        (
            "postgres-otherdb".to_string(),
            "10.0.4.253".parse().unwrap(),
        ),
    ];
    let moved = manager
        .follow_standalone_service_addresses(node_id, &observed, &unstamped(), &|_| {})
        .await
        .unwrap()
        .moved;
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0].service_id, appdb.id);
    assert_eq!(moved[0].recorded.as_deref(), Some("10.0.4.254"));
    assert_eq!(moved[0].actual, "10.0.4.252".parse::<IpAddr>().unwrap());

    let stored = stored_compute_ip(&manager.get_service_parameters(appdb.id).await.unwrap());
    assert_eq!(stored.as_deref(), Some("10.0.4.252"));
    let record_ips = |id: i32| {
        let manager = manager.clone();
        async move {
            manager
                .dns_registry
                .list_by_owner(temps_dns::InternalOwnerKind::ServiceRole, i64::from(id))
                .await
                .unwrap()
                .into_iter()
                .filter_map(|r| r.target_ip)
                .collect::<Vec<_>>()
        }
    };
    assert!(record_ips(appdb.id)
        .await
        .iter()
        .all(|ip| ip == "10.0.4.252"));
    let other_ips = record_ips(other.id).await;
    assert!(
        !other_ips.is_empty() && other_ips.iter().all(|ip| ip == "10.0.4.253"),
        "otherdb keeps its record: {other_ips:?}"
    );

    // A new service on the node never gets appdb's address, and keeps
    // the one stored for it.
    let parameters = HashMap::from([(COMPUTE_IP.to_string(), "10.0.4.253".into())]);
    let hint = manager
        .overlay_hint_for(other.id, node_id, &parameters)
        .await
        .expect("the reserved addresses are read");
    assert_eq!(hint.preferred, Some("10.0.4.253".parse().unwrap()));
    assert!(
        hint.reserved.contains(&"10.0.4.252".parse().unwrap()),
        "{hint:?}"
    );
    assert!(
        !hint.reserved.contains(&"10.0.4.253".parse().unwrap()),
        "{hint:?}"
    );

    // Followed once: the next report changes nothing.
    let again = manager
        .follow_standalone_service_addresses(node_id, &observed, &unstamped(), &|_| {})
        .await
        .unwrap()
        .moved;
    assert!(again.is_empty(), "{again:?}");

    // A record whose publish failed after its address was stored is
    // published from the next report, without reporting a move.
    manager
        .dns_registry
        .delete_by_owner(
            temps_dns::InternalOwnerKind::ServiceRole,
            i64::from(other.id),
        )
        .await
        .unwrap();
    assert!(record_ips(other.id).await.is_empty());
    let republished = manager
        .follow_standalone_service_addresses(node_id, &observed, &unstamped(), &|_| {})
        .await
        .unwrap()
        .moved;
    assert!(republished.is_empty(), "{republished:?}");
    assert_eq!(record_ips(other.id).await, vec!["10.0.4.253".to_string()]);
}
