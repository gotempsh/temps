// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for [`DnsRegistry`] (ADR-011).
//!
//! These run against a real TimescaleDB container — the schema invariants
//! we care about (monotonic generation, atomic replace, FK cascade) only
//! show up against a real Postgres engine. Skips gracefully when Docker is
//! unavailable, matching the convention from
//! `temps-migrations/tests/migration_tests.rs`.

#![allow(
    clippy::disallowed_methods,
    reason = "integration test: reads fixture configuration from the environment"
)]
// Test-only helpers outside `#[test]` fns (fixtures, mock servers, setup):
// a panic there is the test failure, which is what we want.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]
use std::sync::Arc;

use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};
use temps_dns::services::{
    cluster_member_fqdn, DnsRegistry, EndpointDraft, MemberFollow, OwnerKind, RecordType,
};
use temps_migrations::{Migrator, MigratorTrait};
use temps_test_containers::TestContainerExt;
use testcontainers::{core::WaitFor, runners::AsyncRunner, GenericImage, ImageExt};

async fn boot_db() -> Option<Arc<DatabaseConnection>> {
    // CI's migrations group can only empty this variable, not unset it, so empty
    // has to mean "not configured" or these tests never reach their checks.
    if std::env::var("TEMPS_TEST_DATABASE_URL")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        // External DB — pretend Docker is missing rather than mutating shared state.
        eprintln!("⏭️  TEMPS_TEST_DATABASE_URL set — skipping DnsRegistry integration test");
        return None;
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        // Without this, `start()` returns before PostgreSQL accepts clients
        // and the test races the database ("Connection reset by peer").
        // Must match on stderr: the temporary initdb server logs its "ready"
        // line to stdout, the real server to stderr.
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
            eprintln!("⏭️  Docker unavailable, skipping DnsRegistry test: {e}");
            return None;
        }
    };

    let port = container.get_host_port_ipv4(5432).await.ok()?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);
    tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;

    let mut tries = 5;
    let db = loop {
        match Database::connect(&db_url).await {
            Ok(db) => break db,
            Err(_) if tries > 0 => {
                tries -= 1;
                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            }
            Err(e) => panic!("connect failed: {e}"),
        }
    };
    Migrator::up(&db, None).await.expect("migrations");
    // Hold the container handle alive for the lifetime of the connection
    // by leaking it. This is a test — it's fine — and the alternative
    // (returning the container) makes every caller juggle two values.
    Box::leak(Box::new(container));
    Some(Arc::new(db))
}

async fn insert_node(db: &DatabaseConnection, name: &str, token_hash: &str) -> i32 {
    db.execute(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        format!(
            "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
             labels, capacity) \
             VALUES ('{name}', '{token_hash}', '127.0.0.1', '10.0.0.1', \
             'worker', 'active', '{{}}', '{{}}')"
        ),
    ))
    .await
    .expect("insert node");
    let row = db
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT id FROM nodes WHERE name = '{name}'"),
        ))
        .await
        .expect("select node")
        .expect("node row");
    row.try_get("", "id").expect("id col")
}

fn draft(fqdn: &str, ip: &str, owner_id: i64) -> EndpointDraft {
    EndpointDraft {
        fqdn: fqdn.into(),
        record_type: RecordType::A,
        target_ip: Some(ip.into()),
        target_port: Some(5432),
        ttl: 30,
        owner_kind: OwnerKind::ServiceMember,
        owner_id,
        node_id: None,
    }
}

#[tokio::test]
async fn replace_endpoints_for_owner_handles_ip_churn() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());

    // First container start — IP A.
    let g1 = registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            42,
            &[draft(
                "pg-orders-0.pg-orders.temps.local",
                "172.20.5.10",
                42,
            )],
        )
        .await
        .expect("first replace");
    assert!(g1 >= 1, "first generation must be ≥ 1, got {g1}");

    // Container restarts → fresh IP B.
    let g2 = registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            42,
            &[draft(
                "pg-orders-0.pg-orders.temps.local",
                "172.20.5.99",
                42,
            )],
        )
        .await
        .expect("second replace");
    assert!(
        g2 > g1,
        "generation must monotonically increase: {g1} → {g2}"
    );

    // Zone snapshot has exactly the new record — old IP is gone.
    let snap = registry.get_full_zone().await.expect("snapshot");
    let mine: Vec<_> = snap
        .records
        .iter()
        .filter(|r| r.owner_id == 42 && r.owner_kind == "service_member")
        .collect();
    assert_eq!(mine.len(), 1, "exactly one record for owner after replace");
    assert_eq!(mine[0].target_ip.as_deref(), Some("172.20.5.99"));
    assert_eq!(mine[0].generation, g2);

    // `list_by_owner` is what callers use to answer "is this name actually
    // resolvable?" before handing an address to a workload, so it must see
    // exactly the same single, current record.
    let owned = registry
        .list_by_owner(OwnerKind::ServiceMember, 42)
        .await
        .expect("list_by_owner");
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].fqdn, "pg-orders-0.pg-orders.temps.local");
    assert_eq!(owned[0].target_ip.as_deref(), Some("172.20.5.99"));

    // An owner that never published anything reports nothing published,
    // rather than erroring — that's the "record missing" signal.
    let none = registry
        .list_by_owner(OwnerKind::ServiceRole, 42)
        .await
        .expect("list_by_owner for an owner with no records");
    assert!(none.is_empty());
}

/// `list_by_owners` reads the records of many owners of one kind in one
/// query, as a heartbeat does for every service on a node: each owner's
/// records, nothing of another kind, nothing for an empty list.
#[tokio::test]
async fn list_by_owners_reads_the_records_of_every_owner_given() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());
    let role = |fqdn: &str, ip: &str, owner_id: i64| EndpointDraft {
        owner_kind: OwnerKind::ServiceRole,
        ..draft(fqdn, ip, owner_id)
    };
    for (owner_id, fqdn, ip) in [
        (610, "pg-a.temps.local", "10.0.4.254"),
        (611, "pg-b.temps.local", "10.0.4.253"),
        (612, "pg-c.temps.local", "10.0.4.252"),
    ] {
        registry
            .replace_endpoints_for_owner(
                OwnerKind::ServiceRole,
                owner_id,
                &[role(fqdn, ip, owner_id)],
            )
            .await
            .expect("publish a service record");
    }
    registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            610,
            &[draft("pg-a-0.pg-a.temps.local", "10.0.4.9", 610)],
        )
        .await
        .expect("publish a member record");

    let mut owned: Vec<(i64, String)> = registry
        .list_by_owners(OwnerKind::ServiceRole, &[610, 611, 699])
        .await
        .expect("list_by_owners")
        .into_iter()
        .map(|record| (record.owner_id, record.target_ip.unwrap_or_default()))
        .collect();
    owned.sort();
    assert_eq!(
        owned,
        vec![
            (610, "10.0.4.254".to_string()),
            (611, "10.0.4.253".to_string())
        ]
    );
    assert!(registry
        .list_by_owners(OwnerKind::ServiceRole, &[])
        .await
        .expect("list_by_owners with no owners")
        .is_empty());
}

/// Publishers re-run on every route reload and periodic reconcile with the
/// same records. Only a publish that changes something may move the
/// generation: each bump makes every node's resolver fetch a full snapshot.
#[tokio::test]
async fn republishing_unchanged_records_does_not_bump_generation() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());
    let records = [
        draft("app.temps.local", "10.88.0.1", 501),
        draft("app.temps.local", "10.88.1.1", 501),
    ];
    let owned_ids = || async {
        let mut ids: Vec<i64> = registry
            .list_by_owner(OwnerKind::ServiceMember, 501)
            .await
            .expect("list")
            .iter()
            .map(|r| r.id)
            .collect();
        ids.sort();
        ids
    };

    let g1 = registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, 501, &records)
        .await
        .expect("first publish");
    let ids_before = owned_ids().await;

    // The same records, in either order, many times: nothing moves.
    for _ in 0..4 {
        let again = registry
            .replace_endpoints_for_owner(OwnerKind::ServiceMember, 501, &records)
            .await
            .expect("same publish");
        assert_eq!(
            again, g1,
            "an unchanged publish returns the current generation"
        );
        let reversed = [records[1].clone(), records[0].clone()];
        let again = registry
            .replace_endpoints_for_owner(OwnerKind::ServiceMember, 501, &reversed)
            .await
            .expect("same publish, other order");
        assert_eq!(again, g1, "draft order is not a change");
    }
    assert_eq!(
        generation(&db).await,
        g1,
        "the stored generation did not move"
    );
    assert_eq!(
        ids_before,
        owned_ids().await,
        "an unchanged publish rewrites no row"
    );

    // A changed TTL is a change.
    let mut longer = records.clone();
    longer[0].ttl = 60;
    let g2 = registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, 501, &longer)
        .await
        .expect("ttl change");
    assert!(g2 > g1, "a changed TTL bumps: {g1} → {g2}");

    // So is a dropped address.
    let g3 = registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, 501, &longer[..1])
        .await
        .expect("drop one address");
    assert!(g3 > g2, "a removed record bumps: {g2} → {g3}");
    assert_eq!(owned_ids().await.len(), 1);

    // A leftover row of another owner under the name (written before claims
    // existed) is cleaned up by the next publish even though this owner's
    // own records are unchanged, and that removal is a change.
    db.execute(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        format!(
            "INSERT INTO service_endpoints (fqdn, record_type, target_ip, target_port, ttl, \
             owner_kind, owner_id, generation, created_at, updated_at) \
             VALUES ('app.temps.local', 'A', '10.88.9.9', 5432, 30, 'service_member', 777, \
             {g3}, now(), now())"
        ),
    ))
    .await
    .expect("insert a leftover row");
    let g4 = registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, 501, &longer[..1])
        .await
        .expect("publish over a leftover");
    assert!(g4 > g3, "removing a leftover bumps: {g3} → {g4}");
    assert_eq!(
        text_rows(
            &db,
            "SELECT id FROM service_endpoints WHERE owner_id = 777".to_string()
        )
        .await,
        0,
        "the leftover is gone"
    );
    let g5 = registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, 501, &longer[..1])
        .await
        .expect("publish again");
    assert_eq!(g5, g4, "and after that the publish is unchanged again");

    // An owner with nothing to publish and nothing published is no change.
    let empty = registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, 502, &[])
        .await
        .expect("empty publish");
    assert_eq!(empty, g4);
}

#[tokio::test]
async fn delete_by_owner_only_bumps_generation_when_something_changes() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());

    // Seed.
    let g1 = registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            7,
            &[draft("a.temps.local", "172.20.5.7", 7)],
        )
        .await
        .unwrap();

    // Real delete bumps generation.
    let removed = registry
        .delete_by_owner(OwnerKind::ServiceMember, 7)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let snap_after = registry.get_full_zone().await.unwrap();
    assert!(
        snap_after.generation > g1,
        "delete that removed rows must bump generation: {} → {}",
        g1,
        snap_after.generation
    );

    // No-op delete (owner gone) does NOT bump generation.
    let g_before = snap_after.generation;
    let removed2 = registry
        .delete_by_owner(OwnerKind::ServiceMember, 7)
        .await
        .unwrap();
    assert_eq!(removed2, 0);
    let snap_again = registry.get_full_zone().await.unwrap();
    assert_eq!(
        snap_again.generation, g_before,
        "no-op delete must not bump generation"
    );
}

#[tokio::test]
async fn get_changes_since_returns_authoritative_snapshot_after_change() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());

    let _g1 = registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            1,
            &[draft("x.temps.local", "1.1.1.1", 1)],
        )
        .await
        .unwrap();
    let g2 = registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            2,
            &[draft("y.temps.local", "2.2.2.2", 2)],
        )
        .await
        .unwrap();

    // since=0 → snapshot.
    let snap = registry.get_changes_since(0).await.unwrap();
    assert!(snap.full_snapshot);
    assert_eq!(snap.generation, g2);
    assert!(snap.records.iter().any(|r| r.fqdn == "x.temps.local"));
    assert!(snap.records.iter().any(|r| r.fqdn == "y.temps.local"));

    // since=g2 → empty diff (caller is up to date).
    let nothing = registry.get_changes_since(g2).await.unwrap();
    assert!(!nothing.full_snapshot);
    assert!(nothing.records.is_empty());
    assert_eq!(nothing.generation, g2);

    // since=g2-1 → full snapshot. Replacements delete old row IDs, and
    // without deletion tombstones an incremental response would leave stale
    // records in every worker resolver.
    let changed = registry.get_changes_since(g2 - 1).await.unwrap();
    assert!(changed.full_snapshot);
    assert_eq!(changed.generation, g2);
    assert!(changed.records.iter().any(|r| r.fqdn == "x.temps.local"));
    assert!(changed.records.iter().any(|r| r.fqdn == "y.temps.local"));
}

#[tokio::test]
async fn ack_applied_persists_state_and_rejects_future_generations() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());

    let node_id = insert_node(&db, "worker-ack", "tokenhash-ack").await;

    // Seed a record so generation > 0.
    let g = registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            100,
            &[draft("z.temps.local", "3.3.3.3", 100)],
        )
        .await
        .unwrap();

    // Valid ACK is accepted and persisted.
    let state = registry.ack_applied(node_id, g).await.unwrap();
    assert_eq!(state.applied_generation, g);
    assert!(state.last_sync_at.is_some());
    assert_eq!(state.health, "healthy");

    // Idempotent: re-ACK with lower number doesn't roll back.
    let state2 = registry.ack_applied(node_id, g - 1).await.unwrap();
    assert_eq!(
        state2.applied_generation, g,
        "ACK lower than current must not regress applied_generation"
    );

    // ACK higher than server is rejected.
    let bogus = registry.ack_applied(node_id, g + 999).await;
    assert!(
        bogus.is_err(),
        "ACK above server generation must be rejected"
    );
}

#[tokio::test]
async fn unique_index_rejects_duplicate_fqdn_type_ip_across_owners() {
    // Two different owners trying to claim the same A record must collide
    // at the unique index — proves the schema invariant the service relies on.
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());

    registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            10,
            &[draft("dup.temps.local", "5.5.5.5", 10)],
        )
        .await
        .unwrap();

    let dup = registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            11,
            &[draft("dup.temps.local", "5.5.5.5", 11)],
        )
        .await;
    assert!(
        dup.is_err(),
        "duplicate (fqdn, type, ip) for a different owner must be rejected"
    );
}

#[tokio::test]
async fn gc_orphan_records_removes_records_for_missing_members() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());

    // Insert a parent external_services row first — service_members.service_id
    // has a FK to it.
    db.execute(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "INSERT INTO external_services \
         (name, service_type, status, topology, created_at, updated_at) \
         VALUES ('gc-test-svc', 'postgres', 'running', 'cluster', now(), now())"
            .to_string(),
    ))
    .await
    .expect("insert external_service");
    let svc_id: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM external_services WHERE name = 'gc-test-svc'".to_string(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "id")
        .unwrap();

    db.execute(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        format!(
            "INSERT INTO service_members \
             (service_id, role, container_name, status, ordinal, created_at, updated_at) \
             VALUES ({svc_id}, 'primary', 'gc-test-member', 'running', 0, now(), now())"
        ),
    ))
    .await
    .expect("insert member");
    let member_id_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM service_members WHERE container_name = 'gc-test-member'".to_string(),
        ))
        .await
        .unwrap()
        .unwrap();
    let member_id: i32 = member_id_row.try_get("", "id").unwrap();

    registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceMember,
            member_id as i64,
            &[draft(
                "gc-member.temps.local",
                "172.20.5.99",
                member_id as i64,
            )],
        )
        .await
        .unwrap();

    // First GC pass: nothing orphaned, should be a no-op.
    let removed_first = registry.gc_orphan_records().await.unwrap();
    assert_eq!(removed_first, 0, "no orphans before member is deleted");

    // Now delete the member out from under the record.
    db.execute(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        format!("DELETE FROM service_members WHERE id = {member_id}"),
    ))
    .await
    .unwrap();

    // Second GC pass: should reap the orphan.
    let removed_second = registry.gc_orphan_records().await.unwrap();
    assert_eq!(removed_second, 1, "exactly one orphan record reaped");

    // The record is gone.
    let snap = registry.get_full_zone().await.unwrap();
    assert!(
        !snap
            .records
            .iter()
            .any(|r| r.fqdn == "gc-member.temps.local"),
        "orphan record must be deleted"
    );
}

#[tokio::test]
async fn list_stale_resolvers_returns_lagging_nodes() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());

    // Two nodes: one fresh (ACK'd just now), one stale (last_sync_at long ago).
    let fresh_id = insert_node(&db, "fresh-resolver", "tok-fresh").await;
    let stale_id = insert_node(&db, "stale-resolver", "tok-stale").await;

    // Bump the generation so we have something for the resolvers to be
    // behind on. Use OwnerKind::Static for the anchor — there's no member
    // table to satisfy and we just need any record.
    let static_anchor = EndpointDraft {
        fqdn: "anchor.temps.local".into(),
        record_type: RecordType::A,
        target_ip: Some("10.0.0.99".into()),
        target_port: None,
        ttl: 30,
        owner_kind: OwnerKind::Static,
        owner_id: 999,
        node_id: None,
    };
    let _ = registry
        .replace_endpoints_for_owner(OwnerKind::Static, 999, &[static_anchor])
        .await
        .unwrap();

    // Fresh: ACK now.
    let g_now = registry.get_full_zone().await.unwrap().generation;
    registry.ack_applied(fresh_id, g_now).await.unwrap();

    // Stale: insert state row and backdate last_sync_at to 5 minutes ago.
    db.execute(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        format!(
            "INSERT INTO node_dns_state (node_id, applied_generation, last_sync_at, health) \
             VALUES ({stale_id}, 0, now() - interval '5 minutes', 'unknown')"
        ),
    ))
    .await
    .unwrap();

    // Threshold: 60s. Should pick up `stale_id` only.
    let stale = registry.list_stale_resolvers(60).await.unwrap();
    let stale_ids: Vec<i32> = stale.iter().map(|s| s.node_id).collect();
    assert!(
        stale_ids.contains(&stale_id),
        "stale node must appear in the report, got: {stale_ids:?}"
    );
    assert!(
        !stale_ids.contains(&fresh_id),
        "freshly-ACK'd node must NOT appear in the report, got: {stale_ids:?}"
    );

    // The reported lag matches what we expect.
    let stale_row = stale.iter().find(|s| s.node_id == stale_id).unwrap();
    assert!(stale_row.lag() > 0, "stale resolver must have positive lag");
    assert_eq!(stale_row.applied_generation, 0);

    // Validation: zero / negative thresholds rejected.
    assert!(registry.list_stale_resolvers(0).await.is_err());
}

async fn scalar_i64(db: &DatabaseConnection, sql: String) -> i64 {
    db.query_one(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        sql,
    ))
    .await
    .expect("query")
    .expect("row")
    .try_get("", "v")
    .expect("v column")
}

async fn text(db: &DatabaseConnection, sql: String) -> Option<String> {
    db.query_one(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        sql,
    ))
    .await
    .expect("query")
    .expect("row")
    .try_get("", "v")
    .expect("v column")
}

async fn insert_member(
    db: &DatabaseConnection,
    service_id: i64,
    node_id: i32,
    name: &str,
    compute_ip: Option<&str>,
    ordinal: i32,
) -> i64 {
    let ip = compute_ip.map_or("NULL".to_string(), |ip| format!("'{ip}'"));
    scalar_i64(
        db,
        format!(
            "INSERT INTO service_members \
             (service_id, role, container_name, status, ordinal, node_id, compute_ip, \
              created_at, updated_at) \
             VALUES ({service_id}, 'replica', '{name}', 'running', {ordinal}, {node_id}, {ip}, \
                     now(), now()) RETURNING id::bigint AS v"
        ),
    )
    .await
}

/// A Docker restart reshuffles dynamic overlay addresses. The node's report
/// of what its containers hold now must move the members and their A
/// records, swaps included, and touch nothing else.
#[tokio::test]
async fn follow_member_addresses_moves_drifted_members_and_their_records() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());
    let node = insert_node(db.as_ref(), "drift-node", "drift-hash").await;
    let other_node = insert_node(db.as_ref(), "drift-other", "drift-other-hash").await;
    let service = scalar_i64(
        db.as_ref(),
        "INSERT INTO external_services (name, service_type, status, topology, created_at, \
         updated_at) VALUES ('drift-svc', 'postgres', 'running', 'cluster', now(), now()) \
         RETURNING id::bigint AS v"
            .to_string(),
    )
    .await;

    let alpha = insert_member(db.as_ref(), service, node, "drift-a", Some("10.20.30.2"), 0).await;
    let beta = insert_member(db.as_ref(), service, node, "drift-b", Some("10.20.30.3"), 1).await;
    let steady = insert_member(db.as_ref(), service, node, "drift-c", Some("10.20.30.4"), 2).await;
    let never = insert_member(db.as_ref(), service, node, "drift-d", None, 3).await;
    // Same container name on another node: not this report's to move.
    let elsewhere = insert_member(
        db.as_ref(),
        service,
        other_node,
        "drift-a",
        Some("10.20.31.2"),
        4,
    )
    .await;
    for (member, ip, on) in [
        (alpha, "10.20.30.2", node),
        (beta, "10.20.30.3", node),
        (steady, "10.20.30.4", node),
        (elsewhere, "10.20.31.2", other_node),
    ] {
        let mut record = draft(&format!("m{member}.drift-svc.temps.local"), ip, member);
        record.node_id = Some(on);
        registry
            .replace_endpoints_for_owner(OwnerKind::ServiceMember, member, &[record])
            .await
            .expect("publish member record");
    }
    let before = scalar_i64(
        db.as_ref(),
        "SELECT current AS v FROM dns_generation WHERE id = 1".to_string(),
    )
    .await;

    // alpha and beta swapped addresses; steady kept its own; never has one
    // now but never had one recorded.
    let observed = [
        ("drift-a".to_string(), "10.20.30.3".parse().unwrap()),
        ("drift-b".to_string(), "10.20.30.2".parse().unwrap()),
        ("drift-c".to_string(), "10.20.30.4".parse().unwrap()),
        ("drift-d".to_string(), "10.20.30.9".parse().unwrap()),
    ];
    let moved = registry
        .follow_member_addresses(Some(node), &observed)
        .await
        .expect("follow addresses");
    assert_eq!(moved.moved, 2, "only the two swapped members moved");
    assert_eq!(moved.withdrawn, 0, "every member is running");

    let member_ip =
        |id: i64| format!("SELECT compute_ip AS v FROM service_members WHERE id = {id}");
    let record_ip = |id: i64| {
        format!(
            "SELECT target_ip AS v FROM service_endpoints \
             WHERE owner_kind = 'service_member' AND owner_id = {id}"
        )
    };
    assert_eq!(
        text(db.as_ref(), member_ip(alpha)).await.as_deref(),
        Some("10.20.30.3")
    );
    assert_eq!(
        text(db.as_ref(), member_ip(beta)).await.as_deref(),
        Some("10.20.30.2")
    );
    assert_eq!(
        text(db.as_ref(), record_ip(alpha)).await.as_deref(),
        Some("10.20.30.3")
    );
    assert_eq!(
        text(db.as_ref(), record_ip(beta)).await.as_deref(),
        Some("10.20.30.2")
    );
    assert_eq!(
        text(db.as_ref(), member_ip(steady)).await.as_deref(),
        Some("10.20.30.4")
    );
    assert_eq!(text(db.as_ref(), member_ip(never)).await, None);
    assert_eq!(
        text(db.as_ref(), member_ip(elsewhere)).await.as_deref(),
        Some("10.20.31.2"),
        "another node's member keeps its address"
    );
    assert_eq!(
        text(db.as_ref(), record_ip(elsewhere)).await.as_deref(),
        Some("10.20.31.2")
    );
    let after = scalar_i64(
        db.as_ref(),
        "SELECT current AS v FROM dns_generation WHERE id = 1".to_string(),
    )
    .await;
    assert_eq!(
        after,
        before + 1,
        "resolvers see the move as one generation"
    );

    // The same report again changes nothing and bumps nothing.
    let again = registry
        .follow_member_addresses(Some(node), &observed)
        .await
        .expect("follow addresses again");
    assert_eq!(again, temps_dns::MemberFollow::default());
    let unchanged = scalar_i64(
        db.as_ref(),
        "SELECT current AS v FROM dns_generation WHERE id = 1".to_string(),
    )
    .await;
    assert_eq!(unchanged, after);
}

async fn insert_cluster(db: &DatabaseConnection, name: &str) -> i64 {
    scalar_i64(
        db,
        format!(
            "INSERT INTO external_services (name, service_type, status, topology, created_at, \
             updated_at) VALUES ('{name}', 'postgres', 'running', 'cluster', now(), now()) \
             RETURNING id::bigint AS v"
        ),
    )
    .await
}

/// A member on the control plane: no node.
async fn insert_cp_member(
    db: &DatabaseConnection,
    service_id: i64,
    name: &str,
    compute_ip: &str,
    ordinal: i32,
    port: i32,
    status: &str,
) -> i64 {
    scalar_i64(
        db,
        format!(
            "INSERT INTO service_members \
             (service_id, role, container_name, status, ordinal, node_id, compute_ip, port, \
              created_at, updated_at) \
             VALUES ({service_id}, 'monitor', '{name}', '{status}', {ordinal}, NULL, \
                     '{compute_ip}', {port}, now(), now()) RETURNING id::bigint AS v"
        ),
    )
    .await
}

async fn publish_member(registry: &DnsRegistry, member: i64, fqdn: &str, ip: &str, port: i32) {
    let mut record = draft(fqdn, ip, member);
    record.target_port = Some(port);
    registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, member, &[record])
        .await
        .expect("publish member record");
}

async fn generation(db: &DatabaseConnection) -> i64 {
    scalar_i64(
        db,
        "SELECT current AS v FROM dns_generation WHERE id = 1".to_string(),
    )
    .await
}

fn seen(entries: &[(&str, &str)]) -> Vec<(String, std::net::IpAddr)> {
    entries
        .iter()
        .map(|(name, ip)| (name.to_string(), ip.parse().unwrap()))
        .collect()
}

fn record_of(member: i64) -> String {
    format!(
        "SELECT target_ip AS v FROM service_endpoints \
         WHERE owner_kind = 'service_member' AND owner_id = {member}"
    )
}

/// Regression for a control-plane reboot: the monitor of an HA cluster runs
/// on the control plane (no node, no heartbeat) and came back on another
/// overlay address while an application replica of another project took its
/// old one. Following the control plane moves the monitor's record and
/// `compute_ip` to its new address, moves its cluster's role record with it,
/// and leaves the replica's own record alone.
#[tokio::test]
async fn control_plane_member_follows_its_new_address() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());
    let service = insert_cluster(db.as_ref(), "cpha").await;
    let monitor = insert_cp_member(
        db.as_ref(),
        service,
        "postgres-cpha-monitor",
        "10.20.255.2",
        0,
        6010,
        "running",
    )
    .await;
    let monitor_fqdn = cluster_member_fqdn("cpha", 0);
    publish_member(&registry, monitor, &monitor_fqdn, "10.20.255.2", 6010).await;
    // The cluster's role record naming the old address, and another
    // project's record for the replica that holds that address now.
    let mut role = draft("monitor.cpha.temps.local", "10.20.255.2", service);
    role.owner_kind = OwnerKind::ServiceRole;
    registry
        .replace_endpoints_for_owner(OwnerKind::ServiceRole, service, &[role])
        .await
        .expect("publish role record");
    let mut replica = draft("production.other.temps.local", "10.20.255.2", 4242);
    replica.owner_kind = OwnerKind::Static;
    registry
        .replace_endpoints_for_owner(OwnerKind::Static, 4242, &[replica])
        .await
        .expect("publish the replica's record");
    let before = generation(db.as_ref()).await;

    let observed = seen(&[
        ("app-other-replica-3", "10.20.255.2"),
        ("postgres-cpha-monitor", "10.20.255.4"),
    ]);
    let follow = registry
        .follow_member_addresses(None, &observed)
        .await
        .expect("follow the control plane");
    assert_eq!(follow.moved, 1);
    assert_eq!(
        follow.records_moved, 2,
        "the member's record and its role record"
    );
    assert_eq!(follow.withdrawn, 0);
    assert_eq!(follow.republished, 0);
    assert_eq!(
        text(
            db.as_ref(),
            format!("SELECT compute_ip AS v FROM service_members WHERE id = {monitor}")
        )
        .await
        .as_deref(),
        Some("10.20.255.4")
    );
    assert_eq!(
        text(db.as_ref(), record_of(monitor)).await.as_deref(),
        Some("10.20.255.4")
    );
    assert_eq!(
        text(
            db.as_ref(),
            "SELECT target_ip AS v FROM service_endpoints \
             WHERE fqdn = 'monitor.cpha.temps.local'"
                .to_string()
        )
        .await
        .as_deref(),
        Some("10.20.255.4")
    );
    assert_eq!(
        text(
            db.as_ref(),
            "SELECT target_ip AS v FROM service_endpoints \
             WHERE fqdn = 'production.other.temps.local'"
                .to_string()
        )
        .await
        .as_deref(),
        Some("10.20.255.2"),
        "another workload's record is never moved"
    );
    assert_eq!(generation(db.as_ref()).await, before + 1);

    // Nothing changed: nothing written, no generation bump.
    let again = registry
        .follow_member_addresses(None, &observed)
        .await
        .expect("follow again");
    assert_eq!(again, MemberFollow::default());
    assert_eq!(generation(db.as_ref()).await, before + 1);

    // A worker's report never touches a control-plane member.
    let node = insert_node(db.as_ref(), "cp-follow-worker", "cp-follow-hash").await;
    let worker = registry
        .follow_member_addresses(Some(node), &seen(&[("postgres-cpha-monitor", "10.20.1.9")]))
        .await
        .expect("follow a worker");
    assert_eq!(worker, MemberFollow::default());
    assert_eq!(
        text(db.as_ref(), record_of(monitor)).await.as_deref(),
        Some("10.20.255.4")
    );
}

/// While a member's container is not running, Docker may hand its address
/// to another container. Its record is withdrawn rather than left naming
/// that container, its name stays claimed, and once the member runs again
/// its record comes back on the address it holds then. A record is never
/// published on an address another container holds.
#[tokio::test]
async fn an_address_another_container_took_is_never_published_for_the_member() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());
    let service = insert_cluster(db.as_ref(), "cpdb").await;
    let monitor = insert_cp_member(
        db.as_ref(),
        service,
        "postgres-cpdb-monitor",
        "10.20.255.2",
        0,
        6020,
        "running",
    )
    .await;
    let fqdn = cluster_member_fqdn("cpdb", 0);
    publish_member(&registry, monitor, &fqdn, "10.20.255.2", 6020).await;
    // A member still being provisioned: its records are the provisioning
    // path's, even while its container is not up yet.
    let provisioning = insert_cp_member(
        db.as_ref(),
        service,
        "postgres-cpdb-1",
        "10.20.255.3",
        1,
        6021,
        "creating",
    )
    .await;
    publish_member(
        &registry,
        provisioning,
        &cluster_member_fqdn("cpdb", 1),
        "10.20.255.3",
        6021,
    )
    .await;

    // After a reboot the monitor did not come back; a replica of another
    // project holds its address.
    let before = generation(db.as_ref()).await;
    let squatted = seen(&[("app-other-replica-3", "10.20.255.2")]);
    let follow = registry
        .follow_member_addresses(None, &squatted)
        .await
        .expect("follow the control plane");
    assert_eq!(follow.withdrawn, 1);
    assert_eq!(follow.moved, 0);
    assert_eq!(follow.republished, 0);
    assert_eq!(text_rows(db.as_ref(), record_of(monitor)).await, 0);
    assert_eq!(
        text(db.as_ref(), record_of(provisioning)).await.as_deref(),
        Some("10.20.255.3"),
        "a member being provisioned keeps its record"
    );
    assert_eq!(
        scalar_i64(
            db.as_ref(),
            format!(
                "SELECT count(*) AS v FROM dns_name_claims \
                 WHERE fqdn = '{fqdn}' AND owner_kind = 'service_member' \
                   AND owner_id = {monitor}"
            )
        )
        .await,
        1,
        "the member keeps its name while it is withdrawn"
    );
    assert_eq!(generation(db.as_ref()).await, before + 1);
    assert_eq!(
        registry
            .follow_member_addresses(None, &squatted)
            .await
            .expect("follow again"),
        MemberFollow::default(),
        "a withdrawn record stays withdrawn without churn"
    );

    // The monitor is started again, on a new address.
    let back = seen(&[
        ("app-other-replica-3", "10.20.255.2"),
        ("postgres-cpdb-monitor", "10.20.255.5"),
    ]);
    let follow = registry
        .follow_member_addresses(None, &back)
        .await
        .expect("follow the restarted member");
    assert_eq!(follow.moved, 1);
    assert_eq!(follow.republished, 1);
    assert_eq!(
        text(db.as_ref(), record_of(monitor)).await.as_deref(),
        Some("10.20.255.5")
    );
    assert_eq!(
        scalar_i64(
            db.as_ref(),
            format!(
                "SELECT target_port::bigint AS v FROM service_endpoints \
                 WHERE owner_kind = 'service_member' AND owner_id = {monitor} \
                   AND fqdn = '{fqdn}'"
            )
        )
        .await,
        6020
    );
    assert_eq!(
        scalar_i64(
            db.as_ref(),
            "SELECT count(*) AS v FROM service_endpoints \
             WHERE target_ip = '10.20.255.2' AND owner_kind = 'service_member'"
                .to_string()
        )
        .await,
        0,
        "no member record names the address the replica holds"
    );
    assert_eq!(
        registry
            .follow_member_addresses(None, &back)
            .await
            .expect("follow again"),
        MemberFollow::default()
    );
}

/// Worker members go through the same rules from the heartbeat: a member
/// that stopped while another container took its address is withdrawn and
/// comes back when it runs again.
#[tokio::test]
async fn worker_member_is_withdrawn_and_republished_from_the_heartbeat() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());
    let node = insert_node(db.as_ref(), "wk-follow", "wk-follow-hash").await;
    let service = insert_cluster(db.as_ref(), "wkdb").await;
    let member = insert_member(
        db.as_ref(),
        service,
        node,
        "postgres-wkdb-2",
        Some("10.20.1.254"),
        2,
    )
    .await;
    db.execute(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        format!("UPDATE service_members SET port = 6032 WHERE id = {member}"),
    ))
    .await
    .expect("set port");
    let fqdn = cluster_member_fqdn("wkdb", 2);
    let mut record = draft(&fqdn, "10.20.1.254", member);
    record.node_id = Some(node);
    record.target_port = Some(6032);
    registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, member, &[record])
        .await
        .expect("publish");

    let follow = registry
        .follow_member_addresses(Some(node), &seen(&[("app-replica-1", "10.20.1.254")]))
        .await
        .expect("heartbeat while stopped");
    assert_eq!(follow.withdrawn, 1);
    assert_eq!(text_rows(db.as_ref(), record_of(member)).await, 0);

    let follow = registry
        .follow_member_addresses(
            Some(node),
            &seen(&[
                ("app-replica-1", "10.20.1.254"),
                ("postgres-wkdb-2", "10.20.1.253"),
            ]),
        )
        .await
        .expect("heartbeat once it runs");
    assert_eq!(follow.moved, 1);
    assert_eq!(follow.republished, 1);
    assert_eq!(
        text(db.as_ref(), record_of(member)).await.as_deref(),
        Some("10.20.1.253")
    );
    assert_eq!(
        scalar_i64(
            db.as_ref(),
            format!(
                "SELECT node_id::bigint AS v FROM service_endpoints \
                 WHERE owner_kind = 'service_member' AND owner_id = {member}"
            )
        )
        .await,
        i64::from(node)
    );
}

/// A member whose container was reported running with an address the
/// caller does not trust (outside its node's subnet) is running: a report
/// that also names another container in the subnet neither withdraws its
/// record nor moves it, and the generation does not move.
#[tokio::test]
async fn an_unverified_member_keeps_its_record_in_a_mixed_report() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());
    let node = insert_node(db.as_ref(), "wk-mixed", "wk-mixed-hash").await;
    let service = insert_cluster(db.as_ref(), "mixdb").await;
    let member = insert_member(
        db.as_ref(),
        service,
        node,
        "postgres-mixdb-1",
        Some("10.20.1.250"),
        1,
    )
    .await;
    db.execute(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        format!("UPDATE service_members SET port = 6032, status = 'running' WHERE id = {member}"),
    ))
    .await
    .expect("set port");
    let fqdn = cluster_member_fqdn("mixdb", 1);
    let mut record = draft(&fqdn, "10.20.1.250", member);
    record.node_id = Some(node);
    record.target_port = Some(6032);
    registry
        .replace_endpoints_for_owner(OwnerKind::ServiceMember, member, &[record])
        .await
        .expect("publish");
    let before = generation(db.as_ref()).await;

    let follow = registry
        .follow_member_addresses_with_unverified(
            Some(node),
            &seen(&[("app-replica-1", "10.20.1.249")]),
            &["postgres-mixdb-1".to_string()],
        )
        .await
        .expect("mixed heartbeat");
    assert_eq!(follow, temps_dns::MemberFollow::default());
    assert_eq!(
        text(db.as_ref(), record_of(member)).await.as_deref(),
        Some("10.20.1.250")
    );
    assert_eq!(generation(db.as_ref()).await, before);

    // The same report without it: the member is not running.
    let follow = registry
        .follow_member_addresses_with_unverified(
            Some(node),
            &seen(&[("app-replica-1", "10.20.1.249")]),
            &[],
        )
        .await
        .expect("heartbeat without the member");
    assert_eq!(follow.withdrawn, 1);
}

async fn text_rows(db: &DatabaseConnection, sql: String) -> usize {
    db.query_all(Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        sql,
    ))
    .await
    .expect("query")
    .len()
}

/// The second half of a reported failure: after a database's container was
/// recreated on another address, its record still named the old one, and
/// the next service created on that node was given it. Every address a
/// record or member on the node names, except the asking service's own, is
/// reported so the agent never hands one out.
#[tokio::test]
async fn addresses_named_on_host_lists_every_other_owners_addresses_on_that_node() {
    let Some(db) = boot_db().await else { return };
    let registry = DnsRegistry::new(db.clone());
    let node = insert_node(db.as_ref(), "named-node", "named-hash").await;
    let other_node = insert_node(db.as_ref(), "named-other", "named-other-hash").await;
    let insert_service = |name: &'static str, topology: &'static str| {
        let db = db.clone();
        async move {
            scalar_i64(
                db.as_ref(),
                format!(
                    "INSERT INTO external_services (name, service_type, status, topology, \
                     node_id, created_at, updated_at) VALUES ('{name}', 'postgres', 'running', \
                     '{topology}', {node}, now(), now()) RETURNING id::bigint AS v"
                ),
            )
            .await
        }
    };
    let appdb = insert_service("named-appdb", "standalone").await;
    let other = insert_service("named-other", "standalone").await;
    let cluster = insert_service("named-cluster", "cluster").await;

    let publish = |owner: i64, fqdn: &str, ip: &str, on: i32| {
        let mut record = draft(fqdn, ip, owner);
        record.owner_kind = OwnerKind::ServiceRole;
        record.node_id = Some(on);
        record
    };
    registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceRole,
            appdb,
            &[publish(
                appdb,
                "named-appdb.temps.local",
                "10.40.0.254",
                node,
            )],
        )
        .await
        .expect("publish appdb");
    registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceRole,
            other,
            &[publish(
                other,
                "named-other.temps.local",
                "10.40.0.253",
                node,
            )],
        )
        .await
        .expect("publish other");
    // Another node's records are that node's business.
    let elsewhere = insert_service("named-elsewhere", "standalone").await;
    registry
        .replace_endpoints_for_owner(
            OwnerKind::ServiceRole,
            elsewhere,
            &[publish(
                elsewhere,
                "named-elsewhere.temps.local",
                "10.40.1.254",
                other_node,
            )],
        )
        .await
        .expect("publish elsewhere");
    // A stopped cluster member whose record was withdrawn still names its
    // address through its row.
    insert_member(
        db.as_ref(),
        cluster,
        node,
        "named-cluster-1",
        Some("10.40.0.250"),
        1,
    )
    .await;

    let named = registry
        .addresses_named_on_host(Some(node), (OwnerKind::ServiceRole, appdb))
        .await
        .expect("read named addresses");
    let named: Vec<String> = named.iter().map(|ip| ip.to_string()).collect();
    assert_eq!(named, vec!["10.40.0.250", "10.40.0.253"]);

    // The cluster asking for its own members' addresses gets the others.
    let named = registry
        .addresses_named_on_host(Some(node), (OwnerKind::ServiceRole, cluster))
        .await
        .expect("read named addresses");
    let named: Vec<String> = named.iter().map(|ip| ip.to_string()).collect();
    assert_eq!(named, vec!["10.40.0.253", "10.40.0.254"]);
}
