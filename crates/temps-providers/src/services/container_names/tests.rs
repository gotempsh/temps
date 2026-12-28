// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::externalsvc::ServiceType;
use crate::services::test_support::mock_service_manager;

/// Every container an engine names itself is among the names its service
/// reserves.
#[test]
fn a_standalone_service_reserves_the_names_its_engine_uses() {
    let manager = mock_service_manager(Vec::new());
    #[allow(deprecated, reason = "MinIO services are still managed")]
    let types = [
        ServiceType::Postgres,
        ServiceType::Redis,
        ServiceType::Kv,
        ServiceType::Mariadb,
        ServiceType::Mongodb,
        ServiceType::S3,
        ServiceType::Rustfs,
        ServiceType::Blob,
        ServiceType::Minio,
    ];
    for service_type in types {
        let engine = manager
            .create_service_instance("orders".to_string(), service_type)
            .expect("an engine");
        let used = engine
            .docker_resource_names()
            .expect("an engine names its containers")
            .containers;
        let reserved = container_names_of(&service_type.to_string(), "standalone", "orders");
        assert!(!used.is_empty());
        for container in used {
            assert!(
                reserved.contains(&container),
                "{service_type}: '{container}' is not in {reserved:?}"
            );
        }
    }
}

#[test]
fn a_cluster_reserves_its_monitor_and_every_ordinal() {
    let names = container_names_of("postgres", "cluster", "orders");
    assert_eq!(names.len(), 11);
    assert!(names.contains(&"postgres-orders-monitor".to_string()));
    assert!(names.contains(&"postgres-orders-0".to_string()));
    assert!(names.contains(&"postgres-orders-9".to_string()));
    for name in &names {
        assert_eq!(cluster_with(name), Some("orders"), "{name}");
    }
}

#[test]
fn only_a_member_name_belongs_to_a_cluster() {
    for name in [
        "postgres-orders",
        "postgres-orders-10",
        "postgres-orders-01",
        "postgres-orders-monitors",
        "postgres--1",
        "postgres-1",
        "redis-orders-1",
        "orders-1",
    ] {
        assert_eq!(cluster_with(name), None, "{name}");
    }
    // The last part is the member, whatever the cluster is called.
    assert_eq!(cluster_with("postgres-orders-1-2"), Some("orders-1"));
}
