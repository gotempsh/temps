// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The feed stays cheap on an account with a long history.
//!
//! Every open console tab polls it, so these tests pin what each request may
//! read, not how long it takes: no walk over a whole history table, and a
//! badge that only touches work in flight.

use super::equivalence_tests::{all_access, statement, test_database};
use super::*;
use sea_orm::ConnectionTrait;
use serde_json::Value as Json;

const HISTORY: i32 = 20_000;

/// Rows of each table inside the recency window: one every 20 minutes.
const IN_WINDOW: i64 = OPERATIONS_RECENCY_WINDOW_DAYS * 24 * 3;

/// A long, mostly old history in every table the feed reads, two operations
/// in flight, and the indexes a server builds after boot.
async fn seed_history(db: &DatabaseConnection) {
    for sql in [
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, \
             preset, is_deleted, created_at, updated_at) \
         SELECT id, 'project-' || id, 'project-' || id, 'repo', 'owner', '.', 'main', 'nixpacks', \
             false, now(), now() FROM generate_series(901, 950) id"
            .to_string(),
        "INSERT INTO environments (id, name, slug, subdomain, host, upstreams, created_at, \
             updated_at, project_id) \
         SELECT id, 'env-' || id, 'env-' || id, 'env-' || id, 'env-' || id || '.example.test', \
             '[]', now(), now(), id FROM generate_series(901, 950) id"
            .to_string(),
        format!(
            "INSERT INTO deployments (project_id, environment_id, slug, state, metadata, \
                 created_at, updated_at) \
             SELECT 901 + n % 50, 901 + n % 50, 'deployment-' || n, \
                 CASE WHEN n IN (5, 15000) THEN 'running' ELSE 'completed' END, '{{}}', \
                 now() - n * interval '20 minutes', now() \
             FROM generate_series(1, {HISTORY}) n"
        ),
        "INSERT INTO external_services (id, name, service_type, status, created_at, updated_at) \
         SELECT id, 'service-' || id, 'postgres', 'running', now(), now() \
         FROM generate_series(901, 950) id"
            .to_string(),
        "INSERT INTO project_services (project_id, service_id, created_at, updated_at) \
         SELECT id, id, now(), now() FROM generate_series(901, 950) id"
            .to_string(),
        "INSERT INTO s3_sources (id, name, bucket_name, bucket_path, region, access_key_id, \
             secret_key, created_at, updated_at) \
         VALUES (901, 'primary', 'bucket', '/', 'us-east-1', 'k', 's', now(), now())"
            .to_string(),
        format!(
            "INSERT INTO backups (id, name, backup_id, backup_type, state, started_at, \
                 s3_source_id, s3_location, metadata, compression_type, tags) \
             SELECT n, 'backup', 'uuid-' || n, 'full', 'completed', \
                 now() - n * interval '20 minutes', 901, 's3://bucket/x', '{{}}', 'gzip', '[]' \
             FROM generate_series(1, {HISTORY}) n"
        ),
        "INSERT INTO external_service_backups (service_id, backup_id, backup_type, state, \
             started_at, s3_location, metadata, compression_type) \
         SELECT 901 + id % 50, id, 'full', 'completed', started_at, 's3://bucket/x', '{}', 'gzip' \
         FROM backups"
            .to_string(),
        format!(
            "INSERT INTO agent_runs (project_id, trigger_type, status, created_at) \
             SELECT 901 + n % 50, 'autofixer', 'completed', now() - n * interval '20 minutes' \
             FROM generate_series(1, {HISTORY}) n"
        ),
    ] {
        db.execute(statement(&sql, Vec::new()))
            .await
            .unwrap_or_else(|error| panic!("seed statement failed: {error}\n{sql}"));
    }
    temps_schema::run_post_migration_indexes(db)
        .await
        .expect("the post-boot indexes build");
    // VACUUM also fills the visibility map, as autovacuum does on a server.
    for table in HISTORY_TABLES {
        db.execute_unprepared(&format!("VACUUM ANALYZE {table}"))
            .await
            .expect("vacuum");
    }
}

const HISTORY_TABLES: [&str; 4] = [
    "deployments",
    "backups",
    "external_service_backups",
    "agent_runs",
];

/// What running a statement read.
struct Cost {
    /// Tables read from start to end.
    full_scans: Vec<String>,
    /// 8 kB pages visited.
    pages: i64,
    plan: String,
}

async fn cost(db: &DatabaseConnection, sql: &str, values: Vec<Value>) -> Cost {
    let row = db
        .query_one(statement(
            &format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {sql}"),
            values,
        ))
        .await
        .expect("explain")
        .expect("a plan");
    let explained: Json = row.try_get_by_index(0).expect("a JSON plan");
    let root = &explained[0]["Plan"];
    let mut full_scans = Vec::new();
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        if node["Node Type"] == "Seq Scan" {
            full_scans.extend(node["Relation Name"].as_str().map(str::to_string));
        }
        nodes.extend(node["Plans"].as_array().into_iter().flatten());
    }
    let pages = |key: &str| root[key].as_i64().expect("a buffer count");
    Cost {
        full_scans,
        pages: pages("Shared Hit Blocks") + pages("Shared Read Blocks"),
        plan: serde_json::to_string_pretty(root).expect("a printable plan"),
    }
}

#[tokio::test]
async fn no_request_walks_a_whole_history_table() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let db = test_db.db.as_ref();
    seed_history(db).await;

    let window_start = Utc::now() - Duration::days(OPERATIONS_RECENCY_WINDOW_DAYS);
    for scope in [
        OperationsScope::Instance,
        OperationsScope::Projects {
            hidden_project_ids: vec![901, 902],
        },
    ] {
        for (status, count_pages, page_pages) in [
            // The badge: bounded by the work in flight.
            (OperationStatusFilter::Running, 60, 120),
            (OperationStatusFilter::Waiting, 60, 60),
            // Bounded by the page, and for the count by the window (who may
            // see a backup takes a few index lookups per backup).
            (OperationStatusFilter::Finished, IN_WINDOW * 20, 1_500),
            (OperationStatusFilter::All, IN_WINDOW * 20, 1_500),
        ] {
            let query = OperationsQuery::normalize(None, None, Some(status), None, None);
            let built = build_operations_query(&query, &scope, all_access(), window_start)
                .expect("builds")
                .expect("sources");
            let (page_sql, page_values) = built.page.expect("a page statement");
            for (what, sql, values, most) in [
                ("count", built.count_sql, built.count_values, count_pages),
                ("page", page_sql, page_values, page_pages),
            ] {
                let cost = cost(db, &sql, values).await;
                for table in HISTORY_TABLES {
                    assert!(
                        !cost.full_scans.iter().any(|scanned| scanned == table),
                        "{status:?} {what} for {scope:?} reads all of {table}:\n{}",
                        cost.plan
                    );
                }
                println!("{status:?} {what} {scope:?}: {} pages", cost.pages);
                assert!(
                    cost.pages <= most,
                    "{status:?} {what} for {scope:?} visits {} pages, more than {most}:\n{}",
                    cost.pages,
                    cost.plan
                );
            }
        }
    }
}
