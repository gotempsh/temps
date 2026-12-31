// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Postgres-backed integration tests for `crate::allocator::PostgresAllocator`.
//!
//! Same skip-when-Docker-unavailable convention as the migration test
//! suite. Each test is hermetic: own container, own database, no shared
//! state. Run with:
//!
//!   cargo test -p temps-network --test it_allocator --features control_plane
//!
//! These tests are deliberately NOT gated on `integration_kernel` — they
//! don't need privileged Linux, just Docker.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]
#![cfg(feature = "control_plane")]
#![allow(
    clippy::disallowed_methods,
    reason = "integration test: reads fixture configuration from the environment"
)]

use ipnet::Ipv4Net;
use sea_orm::{ActiveModelTrait, ConnectionTrait, Database, DatabaseConnection, EntityTrait, Set};
use sea_orm_migration::MigratorTrait;
use std::str::FromStr;
use std::sync::Arc;
use temps_entities::{network_config, nodes};
use temps_migrations::Migrator;
use temps_network::allocator::{AllocatorError, ComputeNetworkAllocator, PostgresAllocator};
use temps_test_containers::TestContainerExt;
use testcontainers::{core::WaitFor, runners::AsyncRunner, GenericImage, ImageExt};

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct Fixture {
    db: Arc<DatabaseConnection>,
    // Hold the container so it stays alive for the test's lifetime (none
    // when TEMPS_TEST_DATABASE_URL points at an existing server).
    _container: Option<testcontainers::ContainerAsync<GenericImage>>,
}

async fn fixture() -> Option<Fixture> {
    fixture_with("").await
}

/// A fresh database created with `create_options` (appended to `CREATE
/// DATABASE`), migrated. On TEMPS_TEST_DATABASE_URL's server when set, so
/// CI with a shared server still runs these tests, each in its own database.
async fn fixture_with(create_options: &str) -> Option<Fixture> {
    let (server_url, container) = match std::env::var("TEMPS_TEST_DATABASE_URL") {
        Ok(url) => (url, None),
        Err(_) => {
            let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
                // Without this, `start()` returns before PostgreSQL accepts
                // clients and the test races the database ("Connection
                // reset by peer"). Must match on stderr: the temporary
                // initdb server logs its "ready" line to stdout, the real
                // server to stderr.
                .with_wait_for(WaitFor::message_on_stderr(
                    "database system is ready to accept connections",
                ))
                .with_env_var("POSTGRES_DB", "postgres")
                .with_env_var("POSTGRES_USER", "postgres")
                .with_env_var("POSTGRES_PASSWORD", "postgres")
                .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
                .with_startup_timeout(std::time::Duration::from_secs(120))
                .with_test_labels()
                .start()
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("⏭️  skipping: docker not available: {}", e);
                    return None;
                }
            };
            let port = container
                .get_host_port_ipv4(5432)
                .await
                .expect("postgres port");
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            (
                format!("postgresql://postgres:postgres@localhost:{}/postgres", port),
                Some(container),
            )
        }
    };

    let server = connect(&server_url).await;
    let name = format!("temps_it_{}", uuid::Uuid::new_v4().simple());
    server
        .execute_unprepared(&format!("CREATE DATABASE {name} {create_options}"))
        .await
        .expect("create test database");
    let (base, query) = match server_url.split_once('?') {
        Some((base, query)) => (base, format!("?{query}")),
        None => (server_url.as_str(), String::new()),
    };
    let base = base.rsplit_once('/').map_or(base, |(root, _)| root);
    let db = connect(&format!("{base}/{name}{query}")).await;
    // A database made from template0 (to pick another locale) lacks the
    // extension template1 carries.
    db.execute_unprepared("CREATE EXTENSION IF NOT EXISTS timescaledb")
        .await
        .expect("timescaledb extension");
    Migrator::up(&db, None).await.expect("migrations");

    Some(Fixture {
        db: Arc::new(db),
        _container: container,
    })
}

async fn connect(url: &str) -> DatabaseConnection {
    let mut retries = 5;
    loop {
        match Database::connect(url).await {
            Ok(d) => break d,
            Err(e) if retries > 0 => {
                retries -= 1;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if retries == 0 {
                    panic!("connect failed: {}", e);
                }
            }
            Err(e) => panic!("connect failed: {}", e),
        }
    }
}

async fn insert_node(db: &DatabaseConnection, name: &str, underlay: Option<&str>) -> i32 {
    let now = chrono::Utc::now();
    let m = nodes::ActiveModel {
        name: Set(name.into()),
        token_hash: Set(format!("hash-{}", name)),
        token_encrypted: Set(None),
        address: Set("https://127.0.0.1:3100".into()),
        private_address: Set("10.0.0.1".into()),
        public_endpoint: Set(None),
        wg_public_key: Set(None),
        role: Set("worker".into()),
        status: Set("active".into()),
        labels: Set(serde_json::json!({})),
        capacity: Set(serde_json::json!({})),
        last_heartbeat: Set(None),
        edge_public_key: Set(None),
        compute_cidr: Set(None),
        underlay_address: Set(underlay.map(str::to_owned)),
        mesh_wg_public_key: Set(None),
        mesh_wg_endpoint: Set(None),
        mesh_wg_address: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    m.insert(db).await.expect("insert node").id
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pool_can_change_before_first_allocation() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let initial = allocator.cluster_config().await.unwrap();
    let configured = allocator
        .configure_pool("10.240.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap();
    assert_eq!(configured.previous, initial);
    assert_eq!(
        configured.config.compute_pool_cidr.to_string(),
        "10.240.0.0/16"
    );
    assert!(configured.reassigned.is_empty());
    let confirmed = allocator
        .configure_pool("10.240.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap();
    assert_eq!(confirmed.previous, confirmed.config);

    let node_id = insert_node(&fx.db, "node-custom", Some("10.0.0.1")).await;
    let allocation = allocator.allocate_for_node(node_id).await.unwrap();
    assert_eq!(allocation.compute_cidr.to_string(), "10.240.0.0/24");
}

#[tokio::test]
async fn pool_change_is_refused_while_a_node_has_not_reported_its_overlay() {
    // An agent older than ADR 056 never reports overlay status: nothing
    // proves it has not applied its allocation, so the pool stays locked.
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let node_id = insert_node(&fx.db, "node-fixed", Some("10.0.0.1")).await;
    allocator.allocate_for_node(node_id).await.unwrap();

    let error = allocator
        .configure_pool("10.240.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap_err();
    match &error {
        AllocatorError::PoolInUse { users, .. } => {
            assert_eq!(users.len(), 1, "{users:?}");
            assert!(users[0].contains("node-fixed"), "{users:?}");
            assert!(users[0].contains("has not reported"), "{users:?}");
        }
        other => panic!("expected PoolInUse, got {other:?}"),
    }
}

#[tokio::test]
async fn allocate_assigns_lowest_free_cidr() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let id = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let result = alloc.allocate_for_node(id).await.unwrap();

    // Default pool 10.202.0.0/16 (ADR 056) with /24 subnets → first free is .0.0/24.
    assert_eq!(result.compute_cidr.to_string(), "10.202.0.0/24");
    assert_eq!(result.bridge_address.to_string(), "10.202.0.1");
    assert_eq!(result.underlay_address.to_string(), "10.0.0.1");
    assert_eq!(result.node_id, id);

    // Persisted to nodes.compute_cidr.
    let row = nodes::Entity::find_by_id(id)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.compute_cidr.as_deref(), Some("10.202.0.0/24"));
}

#[tokio::test]
async fn second_allocation_picks_next_subnet() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let b = insert_node(&fx.db, "node-b", Some("10.0.0.2")).await;

    let r1 = alloc.allocate_for_node(a).await.unwrap();
    let r2 = alloc.allocate_for_node(b).await.unwrap();

    assert_eq!(r1.compute_cidr.to_string(), "10.202.0.0/24");
    assert_eq!(r2.compute_cidr.to_string(), "10.202.1.0/24");
}

#[tokio::test]
async fn legacy_public_underlay_remains_compatible_without_control_plane_peer() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let node_id = insert_node(&fx.db, "public-node", Some("203.0.113.10")).await;

    let allocation = allocator.allocate_for_node(node_id).await.unwrap();
    assert_eq!(allocation.underlay_address.to_string(), "203.0.113.10");
}

#[tokio::test]
async fn public_underlay_is_rejected_after_control_plane_overlay_is_ready() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let reservation = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();
    allocator
        .set_control_plane_ready_for(&reservation, true)
        .await
        .unwrap();

    let node_id = insert_node(&fx.db, "public-node", Some("203.0.113.10")).await;
    let error = allocator.allocate_for_node(node_id).await.unwrap_err();
    assert!(matches!(
        error,
        AllocatorError::PublicUnderlayAddress { node_id: rejected, .. }
            if rejected == node_id
    ));
}

#[tokio::test]
async fn control_plane_allocation_is_stable_and_visible_to_workers() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());

    let reservation = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();
    let control_plane = reservation.alloc.clone();
    assert_eq!(control_plane.compute_cidr.to_string(), "10.202.255.0/24");
    assert_eq!(control_plane.bridge_address.to_string(), "10.202.255.1");

    let worker_id = insert_node(&fx.db, "node-a", Some("10.200.4.2")).await;
    let worker = allocator.allocate_for_node(worker_id).await.unwrap();
    assert_eq!(worker.compute_cidr.to_string(), "10.202.0.0/24");

    let peers = allocator.peer_list(worker_id).await.unwrap();
    assert!(
        peers.is_empty(),
        "an unready reservation must not be advertised"
    );

    allocator
        .set_control_plane_ready_for(&reservation, true)
        .await
        .unwrap();
    let peers = allocator.peer_list(worker_id).await.unwrap();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].compute_cidr, control_plane.compute_cidr);
    assert_eq!(peers[0].underlay_address.to_string(), "10.200.4.1");

    let refreshed = allocator
        .ensure_control_plane_alloc("10.200.4.9".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(refreshed.compute_cidr, control_plane.compute_cidr);
    assert_eq!(refreshed.underlay_address.to_string(), "10.200.4.9");
    assert!(allocator.peer_list(worker_id).await.unwrap().is_empty());

    let persisted = network_config::Entity::find_by_id(1)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted.control_plane_compute_cidr.as_deref(),
        Some("10.202.255.0/24")
    );
    assert_eq!(
        persisted.control_plane_underlay_address.as_deref(),
        Some("10.200.4.9")
    );
}

#[tokio::test]
async fn stale_control_plane_setup_cannot_publish_replacement_reservation() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let stale = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();
    let current = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();

    assert!(current.setup_generation > stale.setup_generation);

    let error = allocator
        .set_control_plane_ready_for(&stale, true)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllocatorError::SupersededControlPlaneSetup { .. }
    ));
    allocator
        .set_control_plane_ready_for(&current, true)
        .await
        .unwrap();
    let stale_withdrawal = allocator
        .set_control_plane_ready_for(&stale, false)
        .await
        .unwrap_err();
    assert!(matches!(
        stale_withdrawal,
        AllocatorError::SupersededControlPlaneSetup { .. }
    ));
    let persisted = network_config::Entity::find_by_id(1)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(persisted.control_plane_overlay_ready);
    assert_eq!(
        persisted.control_plane_underlay_address.as_deref(),
        Some("10.200.4.1")
    );
}

/// A failed setup reports the addresses it left reserved, and none when it
/// released them or a newer setup replaced them.
#[tokio::test]
async fn a_failed_control_plane_setup_reports_only_what_it_left_saved() {
    use temps_network::control_plane::{settle_failed_setup, SavedControlPlane};
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let reserve = || allocator.ensure_control_plane_reservation("10.200.4.1".parse().unwrap());
    let stored = || async {
        network_config::Entity::find_by_id(1)
            .one(fx.db.as_ref())
            .await
            .unwrap()
            .unwrap()
            .control_plane_underlay_address
    };

    // Refused before the host was changed: released.
    let refused = reserve().await.unwrap();
    let mut saved = SavedControlPlane {
        reserved: Some(refused.alloc.clone()),
        published_endpoint: None,
    };
    settle_failed_setup(&allocator, &refused, false, &mut saved)
        .await
        .unwrap();
    assert_eq!(saved, SavedControlPlane::default());
    assert_eq!(stored().await, None);

    // Replaced by a newer setup, whose addresses are not its own.
    let replaced = reserve().await.unwrap();
    let newer = reserve().await.unwrap();
    saved.reserved = Some(replaced.alloc.clone());
    settle_failed_setup(&allocator, &replaced, false, &mut saved)
        .await
        .unwrap();
    assert_eq!(saved, SavedControlPlane::default());
    assert_eq!(stored().await.as_deref(), Some("10.200.4.1"));

    // Failed while changing the host: kept for the retry.
    saved.reserved = Some(newer.alloc.clone());
    settle_failed_setup(&allocator, &newer, true, &mut saved)
        .await
        .unwrap();
    assert_eq!(saved.reserved, Some(newer.alloc));
    assert_eq!(stored().await.as_deref(), Some("10.200.4.1"));
}

#[tokio::test]
async fn pool_change_is_rejected_while_control_plane_setup_is_in_flight() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let stale = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();

    let replacement_pool: Ipv4Net = "10.240.0.0/16".parse().unwrap();
    let error = allocator
        .configure_pool(replacement_pool, 24)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AllocatorError::ControlPlaneSetupInFlight { .. }),
        "{error:?}"
    );
    allocator
        .set_control_plane_ready_for(&stale, true)
        .await
        .unwrap();

    let persisted = network_config::Entity::find_by_id(1)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(persisted.control_plane_overlay_ready);
    assert_eq!(persisted.compute_pool_cidr, "10.202.0.0/16");
    assert_eq!(
        persisted.control_plane_setup_generation,
        stale.setup_generation
    );
}

#[tokio::test]
async fn failed_unready_setup_can_release_reservation_and_choose_corrected_pool() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let failed = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();

    allocator
        .release_unready_control_plane_reservation(&failed)
        .await
        .unwrap();
    let corrected_pool: Ipv4Net = "10.240.0.0/16".parse().unwrap();
    let corrected = allocator.configure_pool(corrected_pool, 24).await.unwrap();
    assert_eq!(corrected.config.compute_pool_cidr, corrected_pool);

    let persisted = network_config::Entity::find_by_id(1)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(persisted.control_plane_compute_cidr.is_none());
    assert!(persisted.control_plane_underlay_address.is_none());
    assert!(!persisted.control_plane_overlay_ready);
    assert!(persisted.control_plane_setup_generation > failed.setup_generation);
}

#[tokio::test]
async fn stale_setup_cannot_release_newer_control_plane_reservation() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let stale = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();
    let current = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();
    assert!(current.setup_generation > stale.setup_generation);

    let error = allocator
        .release_unready_control_plane_reservation(&stale)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllocatorError::SupersededControlPlaneSetup { .. }
    ));
}

#[tokio::test]
async fn ready_control_plane_reservation_cannot_be_released_by_failure_recovery() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let ready = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();
    allocator
        .set_control_plane_ready_for(&ready, true)
        .await
        .unwrap();

    let error = allocator
        .release_unready_control_plane_reservation(&ready)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllocatorError::ReadyControlPlaneRelease { .. }
    ));
}

#[tokio::test]
async fn allocate_twice_returns_already_allocated() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let id = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    alloc.allocate_for_node(id).await.unwrap();

    let err = alloc.allocate_for_node(id).await.unwrap_err();
    assert!(
        matches!(err, AllocatorError::AlreadyAllocated { node_id, existing }
            if node_id == id && existing == Ipv4Net::from_str("10.202.0.0/24").unwrap()),
        "got {:?}",
        err
    );
}

#[tokio::test]
async fn allocate_without_underlay_fails() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let id = insert_node(&fx.db, "node-a", None).await;
    let err = alloc.allocate_for_node(id).await.unwrap_err();
    assert!(matches!(err, AllocatorError::UnderlayMissing { node_id } if node_id == id));
}

#[tokio::test]
async fn allocate_unknown_node_returns_not_found() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let err = alloc.allocate_for_node(99_999).await.unwrap_err();
    assert!(matches!(err, AllocatorError::NodeNotFound { node_id } if node_id == 99_999));
}

#[tokio::test]
async fn release_clears_compute_cidr() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let id = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    alloc.allocate_for_node(id).await.unwrap();

    alloc.release(id).await.unwrap();
    let row = nodes::Entity::find_by_id(id)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(row.compute_cidr.is_none());

    // Reallocation after release must succeed and pick the same low slot.
    let r = alloc.allocate_for_node(id).await.unwrap();
    assert_eq!(r.compute_cidr.to_string(), "10.202.0.0/24");
}

#[tokio::test]
async fn release_is_idempotent() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    // Both no-op cases: no node, and node with no allocation.
    alloc.release(123_456).await.unwrap();

    let id = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    alloc.release(id).await.unwrap();
}

#[tokio::test]
async fn peer_list_excludes_viewer_and_unallocated() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let b = insert_node(&fx.db, "node-b", Some("10.0.0.2")).await;
    let c = insert_node(&fx.db, "node-c", Some("10.0.0.3")).await;
    // d has no underlay yet — must be excluded from peer lists.
    let _d = insert_node(&fx.db, "node-d", None).await;

    alloc.allocate_for_node(a).await.unwrap();
    alloc.allocate_for_node(b).await.unwrap();
    alloc.allocate_for_node(c).await.unwrap();

    let peers_seen_by_a = alloc.peer_list(a).await.unwrap();
    assert_eq!(peers_seen_by_a.len(), 2, "a sees b and c");

    let cidrs: Vec<_> = peers_seen_by_a
        .iter()
        .map(|p| p.compute_cidr.to_string())
        .collect();
    assert!(cidrs.contains(&"10.202.1.0/24".to_string()));
    assert!(cidrs.contains(&"10.202.2.0/24".to_string()));
    assert!(
        !cidrs.contains(&"10.202.0.0/24".to_string()),
        "viewer's own cidr must be excluded"
    );
}

#[tokio::test]
async fn get_alloc_returns_none_when_unallocated() {
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let id = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    assert!(alloc.get_alloc(id).await.unwrap().is_none());

    alloc.allocate_for_node(id).await.unwrap();
    let got = alloc.get_alloc(id).await.unwrap().unwrap();
    assert_eq!(got.compute_cidr.to_string(), "10.202.0.0/24");
    assert_eq!(got.bridge_address.to_string(), "10.202.0.1");
}

#[tokio::test]
async fn external_id_is_stable_across_calls() {
    // The synthesized v5 UUID must be deterministic — two get_alloc calls
    // for the same node must return the same external_id.
    let Some(fx) = fixture().await else { return };
    let alloc = PostgresAllocator::new(fx.db.clone());

    let id = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let first = alloc.allocate_for_node(id).await.unwrap();
    let second = alloc.get_alloc(id).await.unwrap().unwrap();
    assert_eq!(first.external_id, second.external_id);
}

#[tokio::test]
async fn pool_exhaustion_returns_typed_error() {
    let Some(fx) = fixture().await else { return };

    // Shrink the pool to two /30s to force exhaustion fast while preserving
    // the production invariant that a pool contains more than one node CIDR.
    fx.db
        .execute_unprepared(
            "UPDATE network_config SET compute_pool_cidr = '172.30.0.0/29', \
             subnet_prefix_len = 30 WHERE id = 1",
        )
        .await
        .unwrap();

    let alloc = PostgresAllocator::new(fx.db.clone());
    // /30 within /29 = exactly 2 subnets.
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let b = insert_node(&fx.db, "node-b", Some("10.0.0.2")).await;
    let c = insert_node(&fx.db, "node-c", Some("10.0.0.3")).await;

    alloc.allocate_for_node(a).await.unwrap();
    alloc.allocate_for_node(b).await.unwrap();
    let err = alloc.allocate_for_node(c).await.unwrap_err();
    assert!(
        matches!(err, AllocatorError::PoolExhausted { .. }),
        "got {:?}",
        err
    );
}

// ---------------------------------------------------------------------------
// WireGuard mesh registration
// ---------------------------------------------------------------------------

fn mesh_key(seed: u8) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode([seed; 32])
}

/// One container for the whole mesh lifecycle: enabling, address assignment,
/// stable re-registration, key collisions, underlay switch, peer lists.
#[tokio::test]
async fn mesh_registration_assigns_stable_addresses_and_switches_the_underlay() {
    use temps_network::mesh::{self, MeshError};

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    // Nodes that joined with public addresses: no private underlay yet.
    let node_a = insert_node(&db, "node-a", Some("203.0.113.10")).await;
    let node_b = insert_node(&db, "node-b", Some("198.51.100.20")).await;
    let endpoint_a: std::net::SocketAddr = "203.0.113.10:51820".parse().unwrap();
    let endpoint_b: std::net::SocketAddr = "198.51.100.20:51820".parse().unwrap();

    // Off by default: registration is refused and nobody gets mesh peers.
    assert_eq!(mesh::load_settings(&db).await.unwrap(), None);
    assert_eq!(
        mesh::register_node(&db, node_a, &mesh_key(1), Some(endpoint_a)).await,
        Err(MeshError::Disabled)
    );

    // A pool overlapping the compute pool is refused.
    assert!(matches!(
        mesh::enable(&db, Some("10.202.0.0/24"), None, None).await,
        Err(MeshError::OverlapsComputePool { .. })
    ));
    let settings = mesh::enable(&db, Some("10.201.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    assert_eq!(settings.control_plane_address().to_string(), "10.201.0.1");

    let a = mesh::register_node(&db, node_a, &mesh_key(1), Some(endpoint_a))
        .await
        .unwrap();
    let b = mesh::register_node(&db, node_b, &mesh_key(2), Some(endpoint_b))
        .await
        .unwrap();
    assert_eq!(a.address.to_string(), "10.201.0.2");
    assert_eq!(b.address.to_string(), "10.201.0.3");
    assert_eq!((a.prefix_len, a.listen_port), (24, 51820));

    // Re-registering (agent restart, new endpoint) keeps the address.
    let moved = Some("203.0.113.99:51820".parse().unwrap());
    let again = mesh::register_node(&db, node_a, &mesh_key(1), moved)
        .await
        .unwrap();
    assert_eq!(again.address, a.address);

    // Another node cannot claim a key already in the mesh.
    assert_eq!(
        mesh::register_node(&db, node_b, &mesh_key(1), Some(endpoint_b)).await,
        Err(MeshError::PublicKeyInUse)
    );
    assert_eq!(
        mesh::register_node(&db, node_b, "not-a-key", Some(endpoint_b)).await,
        Err(MeshError::InvalidPublicKey)
    );

    // The mesh address is now each node's underlay, so allocation works for
    // nodes that joined with public addresses.
    let row = nodes::Entity::find_by_id(node_a)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.underlay_address.as_deref(), Some("10.201.0.2"));
    let allocator = PostgresAllocator::new(db.clone());
    allocator.allocate_for_node(node_a).await.unwrap();

    // The pool and port are frozen once nodes hold addresses; re-running
    // with the same settings is fine.
    assert!(matches!(
        mesh::enable(&db, Some("10.203.0.0/24"), None, None).await,
        Err(MeshError::InUse {
            setting: "pool",
            ..
        })
    ));
    assert!(matches!(
        mesh::enable(&db, None, Some(51821), None).await,
        Err(MeshError::InUse {
            setting: "port",
            ..
        })
    ));
    assert_eq!(
        mesh::enable(&db, Some("10.201.0.0/24"), Some(51820), None).await,
        Ok(settings.clone())
    );
    // WireGuard can't share the VXLAN port.
    assert_eq!(
        mesh::enable(&db, None, Some(4789), None).await,
        Err(MeshError::PortClashesWithVxlan(4789))
    );

    // Peer lists: a worker sees the control plane (once published) and the
    // other worker, never itself; the control plane sees every worker.
    let cp_key = mesh_key(9);
    mesh::publish_control_plane(
        &db,
        &cp_key,
        Some("192.0.2.1:51820".parse().unwrap()),
        &mesh::load_settings(&db).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    let for_a = mesh::peers(&db, Some(node_a)).await.unwrap();
    assert_eq!(
        for_a
            .iter()
            .map(|p| (p.name.as_str(), p.peer.address.to_string()))
            .collect::<Vec<_>>(),
        vec![
            ("control-plane", "10.201.0.1".to_string()),
            ("node-b", "10.201.0.3".to_string()),
        ]
    );
    assert_eq!(for_a[1].peer.endpoint, Some(endpoint_b));
    let for_cp = mesh::peers(&db, None).await.unwrap();
    assert_eq!(for_cp.len(), 2);
    assert!(for_cp.iter().all(|p| p.name != "control-plane"));

    // The control plane's key cannot be registered by a node either.
    assert_eq!(
        mesh::register_node(&db, node_b, &cp_key, Some(endpoint_b)).await,
        Err(MeshError::PublicKeyInUse)
    );

    // A removed node disappears from every peer list (revocation).
    nodes::Entity::delete_by_id(node_b)
        .exec(db.as_ref())
        .await
        .unwrap();
    let for_a = mesh::peers(&db, Some(node_a)).await.unwrap();
    assert_eq!(for_a.len(), 1);
    assert_eq!(for_a[0].name, "control-plane");
}

/// An upgraded cluster whose compute pool covers the stored default mesh
/// pool (`10.201.0.0/16`, never used because the mesh was off): turning the
/// mesh on with that default is refused, but naming a clear range works.
#[tokio::test]
async fn the_mesh_turns_on_with_a_requested_range_when_the_default_overlaps_the_compute_pool() {
    use temps_network::mesh::{self, MeshError, DEFAULT_MESH_CIDR};

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    fx.db
        .execute_unprepared(
            "UPDATE network_config SET compute_pool_cidr = '10.201.0.0/16' WHERE id = 1",
        )
        .await
        .unwrap();
    let stored = network_config::Entity::find_by_id(1)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.wireguard_cidr, DEFAULT_MESH_CIDR.to_string());
    assert!(!stored.wireguard_enabled);

    // No range asked for: the default overlaps, and the error says so.
    assert_eq!(
        mesh::enable(&db, None, None, None).await,
        Err(MeshError::OverlapsComputePool {
            mesh: DEFAULT_MESH_CIDR,
            pool: "10.201.0.0/16".parse().unwrap(),
        })
    );
    assert_eq!(mesh::load_settings(&db).await.unwrap(), None);

    // A requested range clear of the compute pool is not held back by the
    // stored default, and becomes the stored pool.
    let settings = mesh::enable(&db, Some("10.250.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    assert_eq!(settings.cidr.to_string(), "10.250.0.0/24");
    assert_eq!(settings.control_plane_address().to_string(), "10.250.0.1");
    assert_eq!(
        mesh::load_settings(&db).await.unwrap(),
        Some(settings.clone())
    );

    // Turning it on again without a range keeps the requested one.
    assert_eq!(mesh::enable(&db, None, None, None).await, Ok(settings));

    // A requested range that overlaps is still refused.
    assert!(matches!(
        mesh::enable(&db, Some("10.201.4.0/24"), None, None).await,
        Err(MeshError::OverlapsComputePool { .. })
    ));
}

/// One-paste pairing (ADR 048 D2b): a pairing reserves an address, the
/// control plane peers with it once the node's key arrives, and the node
/// registering with the pairing's token takes over key and address.
#[tokio::test]
async fn a_pairing_reserves_an_address_and_hands_it_to_the_node_it_enrolls() {
    use temps_entities::node_enrollment_tokens;
    use temps_network::{
        mesh::{self, MeshError},
        pairing::{self, NewPairing},
    };

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    let now = chrono::Utc::now();
    let token = |id: &str| node_enrollment_tokens::ActiveModel {
        token_hash: Set(format!("hash-{id}")),
        max_uses: Set(1),
        used_count: Set(0),
        expires_at: Set(now + chrono::Duration::minutes(30)),
        bound_node_name: Set(Some(id.to_string())),
        bound_labels: Set(None),
        created_by_user_id: Set(None),
        revoked_at: Set(None),
        ca_fingerprint: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let token_a = token("paired-a").insert(db.as_ref()).await.unwrap().id;
    let token_b = token("paired-b").insert(db.as_ref()).await.unwrap().id;
    let new = |name: &str, token: i32, endpoint: &str| NewPairing {
        pairing_id: format!("id-{name}"),
        name: name.to_string(),
        node_endpoint: endpoint.parse().unwrap(),
        secret_encrypted: "encrypted".into(),
        enrollment_token_id: token,
        expires_at: now + chrono::Duration::minutes(30),
        created_by_user_id: None,
    };

    // Pairing needs the mesh.
    assert!(matches!(
        pairing::create(&db, new("paired-a", token_a, "198.51.100.7:51820")).await,
        Err(MeshError::Disabled)
    ));
    mesh::enable(&db, Some("10.203.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    mesh::publish_control_plane(
        &db,
        &mesh_key(90),
        None,
        &mesh::load_settings(&db).await.unwrap().unwrap(),
    )
    .await
    .unwrap();

    let a = pairing::create(&db, new("paired-a", token_a, "198.51.100.7:51820"))
        .await
        .unwrap();
    let b = pairing::create(&db, new("paired-b", token_b, "198.51.100.8:51820"))
        .await
        .unwrap();
    assert_eq!(a.mesh_address, "10.203.0.2");
    assert_eq!(
        b.mesh_address, "10.203.0.3",
        "pending pairings hold their address"
    );

    // A node registering on its own does not take a reserved address.
    let other = insert_node(&db, "other", Some("203.0.113.5")).await;
    let other_reg = mesh::register_node(
        &db,
        other,
        &mesh_key(3),
        Some("203.0.113.5:51820".parse().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(other_reg.address.to_string(), "10.203.0.4");

    // Both are dialed until the node answers; keys must be unique.
    assert_eq!(pairing::due(&db).await.unwrap().len(), 2);
    assert_eq!(
        pairing::record_key(&db, a.id, &mesh_key(3)).await,
        Err(MeshError::PublicKeyInUse)
    );
    pairing::record_key(&db, a.id, &mesh_key(1)).await.unwrap();
    assert_eq!(pairing::due(&db).await.unwrap().len(), 1);
    // A pairing that stopped waiting (here: it already has its key) takes
    // no other key, so the node is not confirmed for it.
    assert_eq!(
        pairing::record_key(&db, a.id, &mesh_key(4)).await,
        Err(MeshError::PairingClosed)
    );

    // A refusal outlives later attempts' errors, until a key is accepted.
    pairing::record_rejection(&db, b.id, "its key belongs to another node")
        .await
        .unwrap();
    pairing::record_attempt(&db, b.id, Some("no answer yet"))
        .await
        .unwrap();
    let refused = pairing::get(&db, b.id).await.unwrap().unwrap();
    assert_eq!(refused.last_error.as_deref(), Some("no answer yet"));
    assert_eq!(
        refused.last_rejection.as_deref(),
        Some("its key belongs to another node")
    );
    pairing::record_key(&db, b.id, &mesh_key(5)).await.unwrap();
    let accepted = pairing::get(&db, b.id).await.unwrap().unwrap();
    assert_eq!(accepted.last_rejection, None);
    assert_eq!(accepted.status, pairing::STATUS_KEY_RECEIVED);

    // The control plane peers with the pairing; workers do not see it.
    let cp_view = mesh::peers(&db, None).await.unwrap();
    let paired = cp_view
        .iter()
        .find(|peer| peer.peer.public_key == mesh_key(1))
        .expect("the control plane peers with the pairing");
    assert_eq!(paired.peer.address.to_string(), "10.203.0.2");
    assert_eq!(
        paired.peer.endpoint,
        Some("198.51.100.7:51820".parse().unwrap())
    );
    assert!(mesh::peers(&db, Some(other))
        .await
        .unwrap()
        .iter()
        .all(|peer| peer.peer.public_key != mesh_key(1)));

    // Registering with the pairing's token hands the node its key and
    // reserved address, and completes the pairing.
    let node_a = insert_node(&db, "paired-a", Some("198.51.100.7")).await;
    pairing::link_node(&db, token_a, node_a)
        .await
        .unwrap()
        .unwrap();
    let row = nodes::Entity::find_by_id(node_a)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.mesh_wg_address.as_deref(), Some("10.203.0.2"));
    assert_eq!(row.mesh_wg_public_key, Some(mesh_key(1)));
    assert_eq!(row.underlay_address.as_deref(), Some("10.203.0.2"));
    assert_eq!(
        pairing::get(&db, a.id).await.unwrap().unwrap().status,
        pairing::STATUS_COMPLETED
    );
    // The agent registering the same key afterwards changes nothing.
    let again = mesh::register_node(
        &db,
        node_a,
        &mesh_key(1),
        Some("198.51.100.7:51820".parse().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(again.address.to_string(), "10.203.0.2");
    // One peer entry for it, from the node row now.
    assert_eq!(
        mesh::peers(&db, None)
            .await
            .unwrap()
            .iter()
            .filter(|peer| peer.peer.public_key == mesh_key(1))
            .count(),
        1
    );

    // Cancelling releases the address; a finished pairing cannot be cancelled.
    assert!(pairing::cancel(&db, b.id).await.unwrap());
    assert!(!pairing::cancel(&db, b.id).await.unwrap());
    assert!(!pairing::cancel(&db, a.id).await.unwrap());
    let token_c = token("paired-c").insert(db.as_ref()).await.unwrap().id;
    let c = pairing::create(&db, new("paired-c", token_c, "198.51.100.9:51820"))
        .await
        .unwrap();
    assert_eq!(
        c.mesh_address, "10.203.0.3",
        "a cancelled pairing's address is reused"
    );

    // Expired pairings stop being dialed and release their address.
    use sea_orm::{ColumnTrait, QueryFilter};
    temps_entities::node_pairings::Entity::update_many()
        .col_expr(
            temps_entities::node_pairings::Column::ExpiresAt,
            sea_orm::sea_query::Expr::value(now - chrono::Duration::minutes(1)),
        )
        .filter(temps_entities::node_pairings::Column::Id.eq(c.id))
        .exec(db.as_ref())
        .await
        .unwrap();
    assert!(pairing::due(&db).await.unwrap().is_empty());
    assert_eq!(pairing::expire_stale(&db).await.unwrap(), 1);
    assert_eq!(
        pairing::get(&db, c.id).await.unwrap().unwrap().status,
        pairing::STATUS_EXPIRED
    );
}

#[tokio::test]
async fn pairings_in_progress_are_capped_until_one_finishes() {
    use temps_entities::node_enrollment_tokens;
    use temps_network::{
        mesh::{self, MeshError},
        pairing::{self, NewPairing, MAX_PENDING},
    };

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    let now = chrono::Utc::now();
    mesh::enable(&db, Some("10.203.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    let create = |index: usize| {
        let db = db.clone();
        async move {
            let token = node_enrollment_tokens::ActiveModel {
                token_hash: Set(format!("hash-{index}")),
                max_uses: Set(1),
                used_count: Set(0),
                expires_at: Set(now + chrono::Duration::minutes(30)),
                bound_node_name: Set(Some(format!("node-{index}"))),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            pairing::create(
                &db,
                NewPairing {
                    pairing_id: format!("id-{index}"),
                    name: format!("node-{index}"),
                    node_endpoint: format!("198.51.100.{}:51820", index + 1).parse().unwrap(),
                    secret_encrypted: "encrypted".into(),
                    enrollment_token_id: token.id,
                    expires_at: now + chrono::Duration::minutes(30),
                    created_by_user_id: None,
                },
            )
            .await
        }
    };
    let mut first = None;
    for index in 0..MAX_PENDING {
        let created = create(index).await.unwrap();
        first.get_or_insert(created.id);
    }
    assert_eq!(
        create(MAX_PENDING).await,
        Err(MeshError::TooManyPairings { limit: MAX_PENDING })
    );
    pairing::cancel(&db, first.unwrap()).await.unwrap();
    create(MAX_PENDING + 1).await.unwrap();
}

fn enrollment_token(name: &str) -> temps_entities::node_enrollment_tokens::ActiveModel {
    let now = chrono::Utc::now();
    temps_entities::node_enrollment_tokens::ActiveModel {
        token_hash: Set(format!("hash-{name}")),
        max_uses: Set(1),
        used_count: Set(0),
        expires_at: Set(now + chrono::Duration::minutes(30)),
        bound_node_name: Set(Some(name.to_string())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
}

fn new_pairing(
    name: &str,
    token: i32,
    endpoint: &str,
    expires_in: chrono::Duration,
) -> temps_network::pairing::NewPairing {
    temps_network::pairing::NewPairing {
        pairing_id: format!("id-{name}"),
        name: name.to_string(),
        node_endpoint: endpoint.parse().unwrap(),
        secret_encrypted: "encrypted".into(),
        enrollment_token_id: token,
        expires_at: chrono::Utc::now() + expires_in,
        created_by_user_id: None,
    }
}

/// Under a locale collation, base64 keys differing in case sort unlike
/// their bytes ("O…" > "c…" in en-US, "O…" < "c…" in byte order). The
/// routing table must still accept every pair the control plane writes.
#[tokio::test]
async fn mesh_links_keep_byte_order_under_a_locale_collation() {
    use std::collections::HashMap;
    use temps_network::{mesh, mesh_links};

    let Some(fx) =
        fixture_with("TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'en-US' LOCALE 'C.UTF-8'")
            .await
    else {
        return;
    };
    let db = fx.db.clone();
    // The database really sorts these two the other way round.
    let locale_says: bool = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 'ODg' < 'cHB' AS lt".to_string(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "lt")
        .unwrap();
    assert!(
        !locale_says,
        "the test database must use a locale collation"
    );

    mesh::enable(&db, Some("10.201.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    // 90 → "Wl…", 56 → "ODg…", 112 → "cHB…".
    mesh::publish_control_plane(
        &db,
        &mesh_key(90),
        None,
        &mesh::load_settings(&db).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    for (name, seed, ip) in [
        ("node-o", 56, "203.0.113.10"),
        ("node-c", 112, "203.0.113.11"),
    ] {
        let node = insert_node(&db, name, Some(ip)).await;
        mesh::register_node(
            &db,
            node,
            &mesh_key(seed),
            Some(format!("{ip}:51820").parse().unwrap()),
        )
        .await
        .unwrap();
    }

    mesh_links::evaluate(&db, &HashMap::new()).await.unwrap();
    assert_eq!(mesh_links::load_links(&db).await.unwrap().len(), 3);
}

/// The hub lifecycle through the database: who can be the hub, which
/// reports count, rerouting a pair that never connected, the routed peer
/// lists, and pruning a member that left.
#[tokio::test]
async fn a_hub_carries_pairs_that_never_connected_until_it_is_removed() {
    use std::collections::HashMap;
    use temps_entities::{mesh_links as links_table, node_mesh_reports};
    use temps_network::{
        mesh::{self, MeshError},
        mesh_links::{self, Hub},
    };

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    assert_eq!(
        mesh_links::set_hub(&db, Some(Hub::ControlPlane)).await,
        Err(MeshError::Disabled)
    );
    mesh::enable(&db, Some("10.201.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    mesh::publish_control_plane(
        &db,
        &mesh_key(90),
        None,
        &mesh::load_settings(&db).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    let a = insert_node(&db, "node-a", Some("203.0.113.10")).await;
    let b = insert_node(&db, "node-b", Some("198.51.100.20")).await;
    let off_mesh = insert_node(&db, "node-off", Some("198.51.100.30")).await;
    let reg_a = mesh::register_node(
        &db,
        a,
        &mesh_key(1),
        Some("203.0.113.10:51820".parse().unwrap()),
    )
    .await
    .unwrap();
    let reg_b = mesh::register_node(
        &db,
        b,
        &mesh_key(2),
        Some("198.51.100.20:51820".parse().unwrap()),
    )
    .await
    .unwrap();

    assert_eq!(
        mesh_links::set_hub(&db, Some(Hub::Node(9999))).await,
        Err(MeshError::NodeNotFound(9999))
    );
    assert_eq!(
        mesh_links::set_hub(&db, Some(Hub::Node(off_mesh))).await,
        Err(MeshError::NotOnMesh("node-off".into()))
    );

    // Reports keep only members' keys, and drop ages that do not fit.
    let cp = mesh_key(90);
    mesh_links::record_report(
        &db,
        a,
        &HashMap::from([
            (cp.clone(), 5),
            ("not-a-member".to_string(), 5),
            (mesh_key(2), u64::MAX),
        ]),
    )
    .await
    .unwrap();
    mesh_links::record_report(&db, b, &HashMap::from([(cp.clone(), 5)]))
        .await
        .unwrap();
    let report = node_mesh_reports::Entity::find_by_id(a)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let keys: Vec<_> = report
        .handshakes
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, vec![cp.clone()]);

    // The control plane reaches both; a and b never handshook.
    let now = chrono::Utc::now();
    let cp_view = HashMap::from([(mesh_key(1), now), (mesh_key(2), now)]);
    mesh_links::evaluate(&db, &cp_view).await.unwrap();
    let pair = if mesh_key(1) < mesh_key(2) {
        (mesh_key(1), mesh_key(2))
    } else {
        (mesh_key(2), mesh_key(1))
    };
    let links = mesh_links::load_links(&db).await.unwrap();
    assert!(!links[&pair].via_hub, "every pair starts direct");

    // Past the grace period, with no hub: nothing moves.
    db.execute_unprepared("UPDATE mesh_links SET since = NOW() - INTERVAL '10 minutes'")
        .await
        .unwrap();
    mesh_links::evaluate(&db, &cp_view).await.unwrap();
    assert!(!mesh_links::load_links(&db).await.unwrap()[&pair].via_hub);

    // With the control plane as hub the pair moves onto it...
    mesh_links::set_hub(&db, Some(Hub::ControlPlane))
        .await
        .unwrap();
    mesh_links::evaluate(&db, &cp_view).await.unwrap();
    assert!(mesh_links::load_links(&db).await.unwrap()[&pair].via_hub);

    // ...so a reaches b through the control plane's entry.
    let peers_of_a = mesh::peers(&db, Some(a)).await.unwrap();
    let names: Vec<_> = peers_of_a.iter().map(|peer| peer.name.as_str()).collect();
    assert_eq!(names, vec!["control-plane"]);
    assert_eq!(peers_of_a[0].peer.relayed, vec![reg_b.address]);
    let peers_of_b = mesh::peers(&db, Some(b)).await.unwrap();
    assert_eq!(peers_of_b[0].peer.relayed, vec![reg_a.address]);

    // Removing the hub sends the pair back to the direct path.
    mesh_links::set_hub(&db, None).await.unwrap();
    mesh_links::evaluate(&db, &cp_view).await.unwrap();
    assert!(!mesh_links::load_links(&db).await.unwrap()[&pair].via_hub);

    // A member that leaves takes its pairs with it.
    nodes::Entity::delete_by_id(b)
        .exec(db.as_ref())
        .await
        .unwrap();
    mesh_links::evaluate(&db, &cp_view).await.unwrap();
    let left = links_table::Entity::find().all(db.as_ref()).await.unwrap();
    assert!(left
        .iter()
        .all(|link| link.key_a != mesh_key(2) && link.key_b != mesh_key(2)));
    assert_eq!(left.len(), 1, "control plane and node-a remain");
}

/// A pairing that cannot complete must not half-register its node, and a
/// key is refused wherever another member or pending pairing holds it.

#[tokio::test]
async fn a_pairing_cancelled_after_the_link_check_never_links() {
    use temps_entities::node_pairings;
    use temps_network::{
        mesh::{self, MeshError},
        pairing,
    };

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    mesh::enable(&db, Some("10.204.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    mesh::publish_control_plane(
        &db,
        &mesh_key(90),
        None,
        &mesh::load_settings(&db).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    let token = enrollment_token("late-cancel")
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
    let created = pairing::create(
        &db,
        new_pairing(
            "late-cancel",
            token,
            "198.51.100.9:51820",
            chrono::Duration::minutes(30),
        ),
    )
    .await
    .unwrap();
    pairing::record_key(&db, created.id, &mesh_key(11))
        .await
        .unwrap();

    // The node passed the check before it was created...
    assert_eq!(pairing::check_linkable(&db, token).await, Ok(()));
    // ...then the pairing was cancelled (an operator, or recovery of an
    // interrupted SSH enrollment) before the link ran.
    assert!(pairing::cancel(&db, created.id).await.unwrap());

    let node = insert_node(&db, "late-cancel", Some("198.51.100.9")).await;
    assert_eq!(
        pairing::link_node(&db, token, node).await.map(|_| ()),
        Err(MeshError::PairingClosed)
    );
    let row = node_pairings::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, pairing::STATUS_CANCELLED);
    assert_eq!(row.node_id, None, "a cancelled pairing is never linked");
    let registered = nodes::Entity::find_by_id(node)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(registered.mesh_wg_public_key, None);
    assert_eq!(registered.mesh_wg_address, None);
}
#[tokio::test]
async fn pairings_refuse_taken_keys_and_link_atomically() {
    use temps_entities::node_pairings;
    use temps_network::{
        mesh::{self, MeshError},
        pairing,
    };

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    mesh::enable(&db, Some("10.203.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    mesh::publish_control_plane(
        &db,
        &mesh_key(90),
        None,
        &mesh::load_settings(&db).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    let minutes = chrono::Duration::minutes;
    let token_a = enrollment_token("paired-a")
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
    let token_b = enrollment_token("paired-b")
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
    let token_c = enrollment_token("paired-c")
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;

    // An endpoint inside the mesh pool is not a node's public address.
    assert!(pairing::create(
        &db,
        new_pairing("paired-a", token_a, "10.203.0.50:51820", minutes(30))
    )
    .await
    .is_err());
    let a = pairing::create(
        &db,
        new_pairing("paired-a", token_a, "198.51.100.7:51820", minutes(30)),
    )
    .await
    .unwrap();
    let b = pairing::create(
        &db,
        new_pairing("paired-b", token_b, "198.51.100.8:51820", minutes(30)),
    )
    .await
    .unwrap();

    // One dialer per pairing across control-plane processes.
    let lease = std::time::Duration::from_secs(30);
    assert!(pairing::claim(&db, a.id, lease).await.unwrap());
    assert!(!pairing::claim(&db, a.id, lease).await.unwrap());
    pairing::release(&db, a.id).await.unwrap();
    assert!(pairing::claim(&db, a.id, lease).await.unwrap());

    // Keys: malformed, the control plane's, another pending pairing's.
    assert_eq!(
        pairing::record_key(&db, a.id, "not-a-key").await,
        Err(MeshError::InvalidPublicKey)
    );
    assert_eq!(
        pairing::record_key(&db, a.id, &mesh_key(90)).await,
        Err(MeshError::PublicKeyInUse)
    );
    pairing::record_key(&db, a.id, &mesh_key(5)).await.unwrap();
    assert_eq!(
        pairing::record_key(&db, b.id, &mesh_key(5)).await,
        Err(MeshError::PublicKeyInUse)
    );
    // A node registering on its own cannot take a key a pairing holds.
    let other = insert_node(&db, "other", Some("203.0.113.5")).await;
    assert_eq!(
        mesh::register_node(
            &db,
            other,
            &mesh_key(5),
            Some("203.0.113.5:51820".parse().unwrap())
        )
        .await,
        Err(MeshError::PublicKeyInUse)
    );

    // Past its deadline, a pairing takes no key even before the sweep.
    let late = pairing::create(
        &db,
        new_pairing("paired-c", token_c, "198.51.100.9:51820", minutes(-1)),
    )
    .await
    .unwrap();
    assert_eq!(
        pairing::record_key(&db, late.id, &mesh_key(7)).await,
        Err(MeshError::PairingClosed)
    );

    // The pairing can complete: the node registers and adopts its address.
    assert_eq!(pairing::check_linkable(&db, token_a).await, Ok(()));
    assert_eq!(
        pairing::check_linkable(&db, token_b).await,
        Err(MeshError::PairingClosed)
    );

    // If another node took the key meanwhile, nothing is linked.
    db.execute_unprepared(&format!(
        "UPDATE nodes SET mesh_wg_public_key = '{}' WHERE id = {other}",
        mesh_key(5)
    ))
    .await
    .unwrap();
    assert_eq!(
        pairing::check_linkable(&db, token_a).await,
        Err(MeshError::PublicKeyInUse)
    );
    let paired = insert_node(&db, "paired-a", Some("198.51.100.7")).await;
    assert_eq!(
        pairing::link_node(&db, token_a, paired).await.map(|_| ()),
        Err(MeshError::PublicKeyInUse)
    );
    let row = node_pairings::Entity::find_by_id(a.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.node_id, None, "the failed link was rolled back");

    // With the key free again, linking completes the pairing.
    db.execute_unprepared(&format!(
        "UPDATE nodes SET mesh_wg_public_key = NULL WHERE id = {other}"
    ))
    .await
    .unwrap();
    pairing::link_node(&db, token_a, paired).await.unwrap();
    let node = nodes::Entity::find_by_id(paired)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        node.mesh_wg_address.as_deref(),
        Some(a.mesh_address.as_str())
    );
    assert_eq!(
        node.mesh_wg_public_key.as_deref(),
        Some(mesh_key(5).as_str())
    );
}

/// Enabling the mesh refuses a pool that holds an address a node registered
/// as its own: the cluster CA signed that node a leaf for it, valid for the
/// control plane's mesh address or whichever member gets the address.
#[tokio::test]
async fn enabling_the_mesh_refuses_a_pool_holding_a_registered_node_address() {
    use temps_network::mesh::{self, MeshError};

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    let squatter = insert_node(db.as_ref(), "squatter", None).await;
    let mut active: nodes::ActiveModel = nodes::Entity::find_by_id(squatter)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    active.private_address = Set("10.201.0.1".into());
    active.update(db.as_ref()).await.unwrap();

    let error = mesh::enable(&db, None, None, None).await.unwrap_err();
    let MeshError::InvalidCidr { value, reason } = &error else {
        panic!("expected InvalidCidr, got {error:?}");
    };
    assert_eq!(value, "10.201.0.0/16");
    assert!(
        reason.contains(&format!("node 'squatter' (id {squatter})")),
        "{reason}"
    );
    assert!(
        reason.contains("the control plane's mesh address"),
        "{reason}"
    );
    assert!(
        mesh::load_settings(&db).await.unwrap().is_none(),
        "a refused enable leaves the mesh off"
    );

    // Anywhere inside the pool, and through the agent URL too.
    let mut active: nodes::ActiveModel = nodes::Entity::find_by_id(squatter)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap()
        .into();
    active.private_address = Set("10.0.0.1".into());
    active.address = Set("https://10.201.3.3:3100".into());
    active.update(db.as_ref()).await.unwrap();
    let error = mesh::enable(&db, None, None, None).await.unwrap_err();
    assert!(
        matches!(&error, MeshError::InvalidCidr { reason, .. } if reason.contains("inside this pool")),
        "{error:?}"
    );

    // A pool clear of every node's addresses is fine.
    let settings = mesh::enable(&db, Some("10.203.0.0/24"), None, None)
        .await
        .unwrap();
    assert_eq!(settings.cidr.to_string(), "10.203.0.0/24");
}

/// A pending pairing holds an address of the current pool and its code
/// carries the pool and port, so neither can change until it finishes.
#[tokio::test]
async fn the_pool_and_port_stay_put_while_a_pairing_is_pending() {
    use temps_network::{
        mesh::{self, MeshError},
        pairing,
    };

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    mesh::enable(&db, Some("10.205.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    let token = enrollment_token("pending-a")
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
    let pending = pairing::create(
        &db,
        new_pairing(
            "pending-a",
            token,
            "198.51.100.30:51820",
            chrono::Duration::minutes(30),
        ),
    )
    .await
    .unwrap();

    assert!(matches!(
        mesh::enable(&db, Some("10.206.0.0/24"), None, None).await,
        Err(MeshError::InUse {
            setting: "pool",
            assigned: 1,
            ..
        })
    ));
    assert!(matches!(
        mesh::enable(&db, None, Some(51821), None).await,
        Err(MeshError::InUse {
            setting: "port",
            assigned: 1,
            ..
        })
    ));
    // Unchanged settings are still fine.
    mesh::enable(&db, Some("10.205.0.0/24"), Some(51820), None)
        .await
        .unwrap();

    // Once the pairing is no longer pending, the pool can move.
    assert!(pairing::cancel(&db, pending.id).await.unwrap());
    let moved = mesh::enable(&db, Some("10.206.0.0/24"), Some(51821), None)
        .await
        .unwrap();
    assert_eq!(moved.cidr.to_string(), "10.206.0.0/24");
    assert_eq!(moved.port, 51821);
}

/// Set up a CA whose complete issuance history starts with this test.
async fn certificate_history_ca(db: &DatabaseConnection) {
    db.execute_unprepared("INSERT INTO settings (id, data, created_at, updated_at) VALUES (1, '{\"multi_node\":{\"cluster_ca_cert_pem\":\"test-ca\"}}'::jsonb, NOW(), NOW()) ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data").await.unwrap();
    db.execute_unprepared(&format!(
        "INSERT INTO cluster_certificate_history (ca_key) VALUES ('{}')",
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"test-ca"))
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn certificate_history_blocks_deleted_nodes_and_unknown_old_cas() {
    use temps_network::mesh;
    let Some(f) = fixture().await else {
        return;
    };
    certificate_history_ca(&f.db).await;
    assert!(!mesh::ca_predates_certificate_history(f.db.as_ref())
        .await
        .unwrap());
    mesh::reserve_certificate_addresses(&f.db, "test-ca", &["10.203.0.1".into()], None)
        .await
        .unwrap();
    let node_id = insert_node(&f.db, "historical-worker", None).await;
    nodes::Entity::delete_by_id(node_id)
        .exec(f.db.as_ref())
        .await
        .unwrap();
    let error = mesh::enable(&f.db, Some("10.203.0.0/24"), None, None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("issued a worker certificate"),
        "{error}"
    );
    f.db.execute_unprepared("DELETE FROM cluster_certificate_history")
        .await
        .unwrap();
    assert!(mesh::ca_predates_certificate_history(f.db.as_ref())
        .await
        .unwrap());
    let error = mesh::enable(&f.db, None, None, None).await.unwrap_err();
    assert!(
        matches!(error, mesh::MeshError::CaPredatesCertificateHistory { .. }),
        "{error}"
    );
    // An unchanged, already active pool introduces no new identity. Ordinary
    // port updates and idempotent enable calls must not force a CA rotation.
    f.db.execute_unprepared("UPDATE network_config SET wireguard_enabled = TRUE")
        .await
        .unwrap();
    mesh::enable(&f.db, None, None, None).await.unwrap();
    let error = mesh::enable(&f.db, Some("10.203.0.0/24"), None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, mesh::MeshError::CaPredatesCertificateHistory { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn certificate_reservation_and_pool_changes_are_serialized() {
    use temps_network::mesh;
    let Some(f) = fixture().await else {
        return;
    };
    certificate_history_ca(&f.db).await;
    let identities = ["10.203.0.1".into()];
    let (issued, enabled) = tokio::join!(
        mesh::reserve_certificate_addresses(&f.db, "test-ca", &identities, None),
        mesh::enable(&f.db, Some("10.203.0.0/24"), None, None),
    );
    assert!(
        issued.is_ok() ^ enabled.is_ok(),
        "issued={issued:?}, enabled={enabled:?}"
    );
}

/// ADR 055: a worker that joins outbound only hands its key over HTTPS. Its
/// pairing starts with the key and no endpoint, is never dialed, is peered
/// with no endpoint, and links a node that has none either; the node's own
/// mesh address is the one pool address its registration may claim.
#[tokio::test]
async fn an_outbound_pairing_starts_with_its_key_and_links_a_node_without_an_endpoint() {
    use std::net::Ipv4Addr;
    use temps_network::{
        mesh::{self, MeshAddressOwner, MeshError, MeshIdentityHolder, OwnMeshAddress},
        pairing::{self, NewOutboundPairing},
    };

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    let token_a = enrollment_token("outbound-a")
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
    let token_b = enrollment_token("outbound-b")
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
    let outbound = |name: &str, token: i32, key: String| NewOutboundPairing {
        pairing_id: format!("id-{name}"),
        name: name.to_string(),
        public_key: key,
        secret_encrypted: "encrypted".into(),
        enrollment_token_id: token,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(30),
        created_by_user_id: None,
    };

    assert!(matches!(
        pairing::create_outbound(&db, outbound("outbound-a", token_a, mesh_key(1))).await,
        Err(MeshError::Disabled)
    ));
    mesh::enable(&db, Some("10.204.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    mesh::publish_control_plane(
        &db,
        &mesh_key(90),
        Some("203.0.113.1:51820".parse().unwrap()),
        &mesh::load_settings(&db).await.unwrap().unwrap(),
    )
    .await
    .unwrap();

    assert!(matches!(
        pairing::create_outbound(&db, outbound("outbound-a", token_a, "not-a-key".into())).await,
        Err(MeshError::InvalidPublicKey)
    ));
    assert!(matches!(
        pairing::create_outbound(&db, outbound("outbound-a", token_a, mesh_key(90))).await,
        Err(MeshError::PublicKeyInUse)
    ));

    let a = pairing::create_outbound(&db, outbound("outbound-a", token_a, mesh_key(1)))
        .await
        .unwrap();
    assert_eq!(a.status, pairing::STATUS_KEY_RECEIVED);
    assert_eq!(a.node_endpoint, None);
    assert_eq!(a.public_key.as_deref(), Some(mesh_key(1).as_str()));
    assert_eq!(a.mesh_address, "10.204.0.2");
    assert!(a.key_received_at.is_some());
    assert!(
        pairing::due(&db).await.unwrap().is_empty(),
        "the initiator never dials an outbound pairing"
    );
    // A key a pending pairing holds is in use for the next one.
    assert!(matches!(
        pairing::create_outbound(&db, outbound("outbound-b", token_b, mesh_key(1))).await,
        Err(MeshError::PublicKeyInUse)
    ));

    // The control plane peers it with no endpoint; WireGuard roams.
    let for_cp = mesh::peers(&db, None).await.unwrap();
    let peer = for_cp
        .iter()
        .find(|peer| peer.name == "pairing:outbound-a")
        .expect("the outbound pairing is peered");
    assert_eq!(peer.peer.endpoint, None);
    assert_eq!(peer.peer.address, Ipv4Addr::new(10, 204, 0, 2));

    // Its own reserved address is the one pool address it may claim.
    let own = OwnMeshAddress {
        owner: MeshAddressOwner::Pairing(a.id),
        address: Ipv4Addr::new(10, 204, 0, 2),
    };
    let claim = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
    assert!(matches!(
        mesh::mesh_identity_claimed(&db, &claim(&["10.204.0.2"]), None).await.unwrap(),
        Some(claim) if matches!(claim.holder, MeshIdentityHolder::Pool { .. })
    ));
    assert_eq!(
        mesh::mesh_identity_claimed(
            &db,
            &claim(&["10.204.0.2", "https://10.204.0.2:3100"]),
            Some(own)
        )
        .await
        .unwrap(),
        None
    );
    // Another pairing's exemption does not cover this pairing's address.
    let foreign = OwnMeshAddress {
        owner: MeshAddressOwner::Pairing(a.id + 1000),
        ..own
    };
    assert!(matches!(
        mesh::mesh_identity_claimed(&db, &claim(&["10.204.0.2"]), Some(foreign)).await.unwrap(),
        Some(claim) if matches!(claim.holder, MeshIdentityHolder::Pairing { .. })
    ));
    // Any other pool address, and the control plane's, stay refused.
    assert!(matches!(
        mesh::mesh_identity_claimed(&db, &claim(&["10.204.0.2", "10.204.0.9"]), Some(own)).await.unwrap(),
        Some(claim) if claim.claimed == "10.204.0.9"
    ));
    let control_plane = OwnMeshAddress {
        owner: MeshAddressOwner::Pairing(a.id),
        address: Ipv4Addr::new(10, 204, 0, 1),
    };
    assert!(matches!(
        mesh::mesh_identity_claimed(&db, &claim(&["10.204.0.1"]), Some(control_plane)).await.unwrap(),
        Some(claim) if matches!(claim.holder, MeshIdentityHolder::ControlPlane { .. })
    ));

    // The node registers under its mesh address and is linked with no
    // endpoint.
    let node = insert_node(&db, "outbound-a", None).await;
    db.execute_unprepared(&format!(
        "UPDATE nodes SET private_address = '10.204.0.2', address = 'https://10.204.0.2:3100' WHERE id = {node}"
    ))
    .await
    .unwrap();
    pairing::link_node(&db, token_a, node)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pairing::get(&db, a.id).await.unwrap().unwrap().status,
        pairing::STATUS_COMPLETED
    );
    let row = nodes::Entity::find_by_id(node)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.mesh_wg_endpoint, None);
    assert_eq!(row.mesh_wg_address.as_deref(), Some("10.204.0.2"));
    assert_eq!(row.underlay_address.as_deref(), Some("10.204.0.2"));
    // A node holding the address is never exempt for a pairing.
    assert!(matches!(
        mesh::mesh_identity_claimed(&db, &claim(&["10.204.0.2"]), Some(own)).await.unwrap(),
        Some(claim) if matches!(claim.holder, MeshIdentityHolder::Node { .. })
    ));
    // ADR 060: the node itself, re-registering from that address, may name
    // it; another node may not, nor may it name any other pool address.
    let rejoin = OwnMeshAddress {
        owner: MeshAddressOwner::Node(node),
        address: Ipv4Addr::new(10, 204, 0, 2),
    };
    assert_eq!(
        mesh::mesh_identity_claimed(
            &db,
            &claim(&["10.204.0.2", "https://10.204.0.2:3100"]),
            Some(rejoin)
        )
        .await
        .unwrap(),
        None
    );
    let impostor = OwnMeshAddress {
        owner: MeshAddressOwner::Node(node + 1000),
        ..rejoin
    };
    assert!(matches!(
        mesh::mesh_identity_claimed(&db, &claim(&["10.204.0.2"]), Some(impostor)).await.unwrap(),
        Some(claim) if matches!(claim.holder, MeshIdentityHolder::Node { node_id, .. } if node_id == node)
    ));
    assert!(matches!(
        mesh::mesh_identity_claimed(&db, &claim(&["10.204.0.9"]), Some(rejoin)).await.unwrap(),
        Some(claim) if matches!(claim.holder, MeshIdentityHolder::Pool { .. })
    ));

    // The agent re-registering with no endpoint changes nothing.
    let again = mesh::register_node(&db, node, &mesh_key(1), None)
        .await
        .unwrap();
    assert_eq!(again.address, Ipv4Addr::new(10, 204, 0, 2));
    // Its private address inside the pool is its own, so reapplying the
    // mesh settings still works.
    mesh::enable(&db, None, None, Some(8443)).await.unwrap();

    // An address a leaf of the current CA names is never handed out again.
    certificate_history_ca(&db).await;
    assert!(
        mesh::reserve_certificate_addresses(&db, "test-ca", &claim(&["10.204.0.3"]), None)
            .await
            .is_err(),
        "pool addresses are refused without the exemption"
    );
    mesh::reserve_certificate_addresses(
        &db,
        "test-ca",
        &claim(&["10.204.0.3"]),
        Some(OwnMeshAddress {
            owner: MeshAddressOwner::Pairing(0),
            address: Ipv4Addr::new(10, 204, 0, 3),
        }),
    )
    .await
    .unwrap();
    let b = pairing::create_outbound(&db, outbound("outbound-b", token_b, mesh_key(2)))
        .await
        .unwrap();
    assert_eq!(b.mesh_address, "10.204.0.4");
}

/// ADR 055: a node can register its mesh key with no endpoint, and an
/// endpoint it had is cleared when it stops publishing one.
#[tokio::test]
async fn a_node_registers_on_the_mesh_without_an_endpoint() {
    use temps_network::mesh;

    let Some(fx) = fixture().await else { return };
    let db = fx.db.clone();
    mesh::enable(&db, Some("10.205.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    mesh::publish_control_plane(
        &db,
        &mesh_key(90),
        Some("203.0.113.1:51820".parse().unwrap()),
        &mesh::load_settings(&db).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    let node = insert_node(&db, "endpointless", None).await;
    let reg = mesh::register_node(&db, node, &mesh_key(1), None)
        .await
        .unwrap();
    assert_eq!(reg.address.to_string(), "10.205.0.2");
    let endpoint_of = |db: Arc<DatabaseConnection>| async move {
        nodes::Entity::find_by_id(node)
            .one(db.as_ref())
            .await
            .unwrap()
            .unwrap()
            .mesh_wg_endpoint
    };
    assert_eq!(endpoint_of(db.clone()).await, None);
    mesh::register_node(
        &db,
        node,
        &mesh_key(1),
        Some("198.51.100.9:51820".parse().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(
        endpoint_of(db.clone()).await.as_deref(),
        Some("198.51.100.9:51820")
    );
    let again = mesh::register_node(&db, node, &mesh_key(1), None)
        .await
        .unwrap();
    assert_eq!(again.address, reg.address);
    assert_eq!(endpoint_of(db.clone()).await, None);
    let peers = mesh::peers(&db, None).await.unwrap();
    let me = peers.iter().find(|p| p.name == "endpointless").unwrap();
    assert_eq!(me.peer.endpoint, None);
}

// ---------------------------------------------------------------------------
// ADR 056: occupied ranges, auto-remediation, changing the pool
// ---------------------------------------------------------------------------

async fn set_node(db: &DatabaseConnection, id: i32, sql_set: &str) {
    db.execute_unprepared(&format!("UPDATE nodes SET {sql_set} WHERE id = {id}"))
        .await
        .expect("update node");
}

fn occupied_json(ranges: &[(&str, &str)]) -> String {
    let ranges: Vec<serde_json::Value> = ranges
        .iter()
        .map(|(cidr, name)| serde_json::json!({"cidr": cidr, "source": "docker", "name": name}))
        .collect();
    serde_json::Value::Array(ranges).to_string()
}

#[tokio::test]
async fn allocation_avoids_every_members_occupied_ranges() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let b = insert_node(&fx.db, "node-b", Some("10.0.0.2")).await;
    // Node A runs a Compose project on 10.202.0.0/24; node B's own Docker
    // pool covers 10.202.1.0/24. A new allocation for either skips both.
    set_node(
        &fx.db,
        a,
        &format!(
            "occupied_ranges = '{}'",
            occupied_json(&[("10.202.0.0/24", "shop_default")])
        ),
    )
    .await;
    set_node(
        &fx.db,
        b,
        &format!(
            "occupied_ranges = '{}'",
            occupied_json(&[("10.202.1.0/24", "blog_default")])
        ),
    )
    .await;
    let first = allocator.allocate_for_node(a).await.unwrap();
    assert_eq!(first.compute_cidr.to_string(), "10.202.2.0/24");
    let second = allocator.allocate_for_node(b).await.unwrap();
    assert_eq!(second.compute_cidr.to_string(), "10.202.3.0/24");
}

#[tokio::test]
async fn an_unapplied_colliding_allocation_is_moved_automatically() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let before = allocator.allocate_for_node(a).await.unwrap();
    assert_eq!(before.compute_cidr.to_string(), "10.202.0.0/24");

    // The agent then reports a Docker network over its allocation.
    set_node(
        &fx.db,
        a,
        &format!(
            "occupied_ranges = '{}', overlay_status = 'unavailable'",
            occupied_json(&[("10.202.0.0/16", "br-f6051ccc7abf")])
        ),
    )
    .await;
    // Nothing in the pool is clear of a /16 covering it: left alone.
    assert_eq!(
        allocator.remediate_unapplied_collision(a).await.unwrap(),
        None
    );

    set_node(
        &fx.db,
        a,
        &format!(
            "occupied_ranges = '{}'",
            occupied_json(&[("10.202.0.0/23", "shop_default")])
        ),
    )
    .await;
    let moved = allocator
        .remediate_unapplied_collision(a)
        .await
        .unwrap()
        .expect("collision is remediated");
    assert_eq!(moved.from, "10.202.0.0/24");
    assert_eq!(moved.to.to_string(), "10.202.2.0/24");
    let row = nodes::Entity::find_by_id(a)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.compute_cidr.as_deref(), Some("10.202.2.0/24"));
    let note = row.overlay_remediation.expect("remediation is recorded");
    assert!(
        note.contains("10.202.0.0/24") && note.contains("shop_default"),
        "{note}"
    );
    // Idempotent: nothing collides any more.
    assert_eq!(
        allocator.remediate_unapplied_collision(a).await.unwrap(),
        None
    );
}

/// A service member on `node_id` that holds an overlay address.
async fn insert_overlay_member(db: &DatabaseConnection, node_id: i32, compute_ip: &str) {
    db.execute_unprepared(&format!(
        "WITH svc AS ( \
           INSERT INTO external_services (name, service_type, status, topology, created_at, updated_at) \
           VALUES ('svc-{node_id}', 'postgres', 'running', 'standalone', now(), now()) RETURNING id) \
         INSERT INTO service_members \
           (service_id, node_id, role, container_name, status, ordinal, compute_ip, created_at, updated_at) \
         SELECT id, {node_id}, 'primary', 'svc-{node_id}-0', 'running', 0, '{compute_ip}', now(), now() FROM svc"
    ))
    .await
    .expect("insert service member");
}

#[tokio::test]
async fn an_allocation_services_hold_addresses_in_is_not_moved_automatically() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    allocator.allocate_for_node(a).await.unwrap();
    // Never reported ready, but a service already got an address in it.
    insert_overlay_member(&fx.db, a, "10.202.0.5").await;
    set_node(
        &fx.db,
        a,
        &format!(
            "occupied_ranges = '{}', overlay_status = 'unavailable'",
            occupied_json(&[("10.202.0.0/23", "shop_default")])
        ),
    )
    .await;
    assert_eq!(
        allocator.remediate_unapplied_collision(a).await.unwrap(),
        None
    );
    let row = nodes::Entity::find_by_id(a)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.compute_cidr.as_deref(), Some("10.202.0.0/24"));
}

#[tokio::test]
async fn a_pool_change_is_refused_while_services_hold_addresses() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    allocator.allocate_for_node(a).await.unwrap();
    set_node(&fx.db, a, "overlay_status = 'unavailable'").await;
    insert_overlay_member(&fx.db, a, "10.202.0.5").await;
    let error = allocator
        .configure_pool("10.210.0.0/16".parse().unwrap(), 24)
        .await
        .expect_err("services hold addresses in the allocation");
    match error {
        AllocatorError::PoolInUse { users, .. } => assert!(
            users.iter().any(|user| user.contains("runs services")),
            "{users:?}"
        ),
        other => panic!("expected PoolInUse, got {other:?}"),
    }
}

#[tokio::test]
async fn an_applied_allocation_is_never_moved_automatically() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    allocator.allocate_for_node(a).await.unwrap();
    set_node(
        &fx.db,
        a,
        &format!(
            "occupied_ranges = '{}', overlay_status = 'unavailable', \
             overlay_ready_cidr = '10.202.0.0/24'",
            occupied_json(&[("10.202.0.0/24", "shop_default")])
        ),
    )
    .await;
    assert_eq!(
        allocator.remediate_unapplied_collision(a).await.unwrap(),
        None
    );
    let row = nodes::Entity::find_by_id(a)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.compute_cidr.as_deref(), Some("10.202.0.0/24"));
}

#[tokio::test]
async fn pool_change_reassigns_allocations_that_were_never_applied() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let b = insert_node(&fx.db, "node-b", Some("10.0.0.2")).await;
    allocator.allocate_for_node(a).await.unwrap();
    allocator.allocate_for_node(b).await.unwrap();
    // A reports a collision; B has applied a previous allocation, not this one.
    set_node(&fx.db, a, "overlay_status = 'unavailable'").await;
    set_node(
        &fx.db,
        b,
        "overlay_status = 'ready', overlay_ready_cidr = '10.202.9.0/24'",
    )
    .await;

    let change = allocator
        .configure_pool("10.240.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap();
    assert_eq!(change.config.compute_pool_cidr.to_string(), "10.240.0.0/16");
    let moved: Vec<(i32, String)> = change
        .reassigned
        .iter()
        .map(|r| (r.node_id, r.to.to_string()))
        .collect();
    assert_eq!(
        moved,
        [
            (a, "10.240.0.0/24".to_owned()),
            (b, "10.240.1.0/24".to_owned())
        ]
    );
    let row = nodes::Entity::find_by_id(a)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.compute_cidr.as_deref(), Some("10.240.0.0/24"));
    let cfg = network_config::Entity::find_by_id(1)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cfg.compute_pool_cidr, "10.240.0.0/16");
}

#[tokio::test]
async fn pool_change_is_refused_while_a_node_runs_the_overlay_and_names_it() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    let b = insert_node(&fx.db, "node-b", Some("10.0.0.2")).await;
    allocator.allocate_for_node(a).await.unwrap();
    allocator.allocate_for_node(b).await.unwrap();
    set_node(
        &fx.db,
        a,
        "overlay_status = 'ready', overlay_ready_cidr = '10.202.0.0/24'",
    )
    .await;
    set_node(&fx.db, b, "overlay_status = 'unavailable'").await;

    let error = allocator
        .configure_pool("10.240.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap_err();
    match &error {
        AllocatorError::PoolInUse { users, .. } => {
            assert_eq!(users.len(), 1, "{users:?}");
            assert!(users[0].contains("node-a") && users[0].contains("overlay up"));
        }
        other => panic!("expected PoolInUse, got {other:?}"),
    }
    assert!(error.to_string().contains("remove those nodes"), "{error}");
    // Nothing moved.
    let row = nodes::Entity::find_by_id(b)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.compute_cidr.as_deref(), Some("10.202.1.0/24"));
}

#[tokio::test]
async fn pool_change_is_refused_when_the_control_plane_overlay_is_up() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let reservation = allocator
        .ensure_control_plane_reservation("10.200.4.1".parse().unwrap())
        .await
        .unwrap();
    allocator
        .set_control_plane_ready_for(&reservation, true)
        .await
        .unwrap();
    let error = allocator
        .configure_pool("10.240.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap_err();
    match &error {
        AllocatorError::PoolInUse { users, .. } => {
            assert!(users[0].contains("control plane"), "{users:?}")
        }
        other => panic!("expected PoolInUse, got {other:?}"),
    }
}

#[tokio::test]
async fn pool_change_is_refused_over_the_mesh_pool_an_address_or_an_occupied_range() {
    let Some(fx) = fixture().await else { return };
    let allocator = PostgresAllocator::new(fx.db.clone());
    let a = insert_node(&fx.db, "node-a", Some("10.0.0.1")).await;
    set_node(
        &fx.db,
        a,
        &format!(
            "occupied_ranges = '{}'",
            occupied_json(&[("192.168.32.0/20", "br-compose")])
        ),
    )
    .await;

    let mesh = allocator
        .configure_pool("10.201.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap_err();
    assert!(
        matches!(mesh, AllocatorError::PoolOverlapsMesh { .. }),
        "{mesh:?}"
    );

    let underlay = allocator
        .configure_pool("10.0.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap_err();
    assert!(
        matches!(&underlay, AllocatorError::PoolOverlapsUnderlay { member, .. } if member.contains("node-a")),
        "{underlay:?}"
    );

    let occupied = allocator
        .configure_pool("192.168.0.0/16".parse().unwrap(), 24)
        .await
        .unwrap_err();
    assert!(
        matches!(&occupied, AllocatorError::PoolOverlapsOccupied { member, range, .. }
            if member.contains("node-a") && range.contains("br-compose")),
        "{occupied:?}"
    );
    let cfg = network_config::Entity::find_by_id(1)
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        cfg.compute_pool_cidr,
        temps_entities::network_config::DEFAULT_COMPUTE_POOL_CIDR
    );
}
