// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Real-ClickHouse integration tests for the line index (ADR-047).
//!
//! Spins up one shared `clickhouse/clickhouse-server:25.3` testcontainer for
//! the whole file (via a `tokio::sync::OnceCell`), connects
//! `ClickHouseLineIndex` against it, and exercises the writer
//! (`LineIndexSink::index_chunk`/`forget_chunks`/`set_retention_days`) and
//! the reader (`LogAnalytics`) end to end — no mocks, real SQL against a
//! real server. If Docker is not reachable the tests skip gracefully (per
//! CLAUDE.md: Docker tests must NEVER be `#[ignore]`d).
//!
//! `ClickHouseLineIndex::connect` already issues
//! `CREATE DATABASE IF NOT EXISTS` as the first step of `apply_migrations`
//! (see `temps-clickhouse/src/migrations.rs`), and the container image is
//! also started with `CLICKHOUSE_DB` set — so this file does not create the
//! database itself over HTTP; doing so would just be a third, redundant
//! path to the same `CREATE DATABASE IF NOT EXISTS`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]
use std::sync::Arc;

use chrono::{Duration, Utc};
use serde_json::json;

use temps_clickhouse::ClickHouseConfig;
use temps_log_aggregator::chunk::ChunkLabels;
use temps_log_aggregator::index::analytics::{
    AttrOp, AttrPredicate, GroupKey, LogAnalytics, Metric,
};
use temps_log_aggregator::index::clickhouse::{ClickHouseLineIndex, LineIndexTarget};
use temps_log_aggregator::index::{IndexOutcome, LineIndexSink};
use temps_log_aggregator::store::{FacetField, LogAccessScope, LogQuery, LogSourceKind};
use temps_log_aggregator::types::{LogLevel, LogLine, LogStream};

// ── Shared container ────────────────────────────────────────────────────

/// Start the one ClickHouse container this file shares across every test,
/// or return `None` when Docker is unavailable so callers can skip.
async fn start_container() -> Option<ClickHouseConfig> {
    use testcontainers::{
        core::{wait::HttpWaitStrategy, ContainerPort, WaitFor},
        runners::AsyncRunner,
        GenericImage, ImageExt,
    };

    let image = GenericImage::new("clickhouse/clickhouse-server", "25.3")
        .with_exposed_port(ContainerPort::Tcp(8123))
        // The clickhouse-server image writes "Ready for connections" only to
        // its in-container log file, never to stdout/stderr, so a
        // log-message wait always times out and silently skips. Wait on the
        // HTTP /ping endpoint (200 "Ok." once the server accepts queries).
        .with_wait_for(WaitFor::http(
            HttpWaitStrategy::new("/ping")
                .with_port(ContainerPort::Tcp(8123))
                .with_expected_status_code(200u16),
        ))
        .with_env_var("CLICKHOUSE_DB", "temps_test")
        // Do NOT set CLICKHOUSE_USER=default (the image's user-init then
        // rejects the pre-existing default user) and do NOT use an empty
        // password (an empty CLICKHOUSE_PASSWORD leaves `default`
        // unauthenticatable).
        .with_env_var("CLICKHOUSE_PASSWORD", "test");

    let container = match image.start().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Skipping ClickHouse line-index test: cannot start container ({e})");
            return None;
        }
    };

    let host_port = match container.get_host_port_ipv4(8123).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Skipping ClickHouse line-index test: cannot get host port ({e})");
            return None;
        }
    };

    // Leak the container handle for the lifetime of this test binary: one
    // shared container for the whole file, torn down (by testcontainers'
    // reaper) when the process exits.
    Box::leak(Box::new(container));

    let url = format!("http://127.0.0.1:{host_port}");
    let probe = temps_clickhouse::build_client(
        &url,
        "temps_test",
        "default",
        "test",
        temps_clickhouse::ClickHouseCompression::Lz4,
    );

    let mut last_err = String::new();
    for _ in 0..30 {
        match probe.query("SELECT 1").execute().await {
            Ok(_) => {
                last_err.clear();
                break;
            }
            Err(e) => {
                last_err = e.to_string();
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
    if !last_err.is_empty() {
        eprintln!("Skipping ClickHouse line-index test: server never became ready ({last_err})");
        return None;
    }

    Some(ClickHouseConfig::new(url, "temps_test", "default", "test"))
}

/// Get (or lazily start) the shared container's config. `None` means Docker
/// is unavailable and the caller should skip.
///
/// Tests share the container, and a reclaim pass works on every tombstone
/// in it, not only its own test's: the tests that forget chunks or reclaim
/// run one at a time (`serial(clickhouse_tombstones)`), each on chunk seqs
/// no other test uses.
async fn shared_config() -> Option<&'static ClickHouseConfig> {
    static CELL: tokio::sync::OnceCell<Option<ClickHouseConfig>> =
        tokio::sync::OnceCell::const_new();
    CELL.get_or_init(start_container).await.as_ref()
}

// ── Fixtures ─────────────────────────────────────────────────────────────

fn labels(
    project_id: i32,
    service: &str,
    env: &str,
    container_id: &str,
    deploy_id: i32,
) -> ChunkLabels {
    let now = Utc::now();
    ChunkLabels {
        project_id,
        external_service_id: None,
        env: env.into(),
        service: service.into(),
        container_id: container_id.into(),
        deploy_id: Some(deploy_id),
        node_id: None,
        node_name: None,
        started_at: now,
        ended_at: now,
        line_count: 0,
        level_mask: 0,
        level_counts: [0; 5],
    }
}

/// A log line carrying the canonical `request_id`/`status_code`/`duration_ms`
/// attributes plus the dynamic `worker`/`cache` attributes exercised by the
/// facet/attribute-key tests below.
#[allow(clippy::too_many_arguments)]
fn mkline(
    ts: chrono::DateTime<Utc>,
    level: LogLevel,
    worker: &str,
    cache: &str,
    request_id: &str,
    status_code: u64,
    duration_ms: f64,
) -> LogLine {
    LogLine {
        ts,
        stream: LogStream::Stdout,
        level,
        msg: "line".into(),
        fields: Some(json!({
            "worker": worker,
            "cache": cache,
            "request_id": request_id,
            "status_code": status_code,
            "duration_ms": duration_ms,
        })),
        container_id: "unused".into(),
        service: "unused".into(),
        env: "unused".into(),
        project_id: 0,
        external_service_id: None,
        deploy_id: None,
        node_id: None,
        node_name: None,
    }
}

fn scoped_query(project_ids: Vec<i32>) -> LogQuery {
    LogQuery {
        scope: LogAccessScope::Allowed {
            project_ids,
            external_service_ids: vec![],
        },
        start_time: Utc::now() - Duration::hours(1),
        end_time: Utc::now() + Duration::hours(1),
        source: LogSourceKind::Collected,
        selection: None,
        levels: vec![],
        envs: vec![],
        services: vec![],
        container_ids: vec![],
        node_ids: vec![],
        deploy_id: None,
        text: None,
        before: None,
        limit: 100,
        context_lines: 0,
        attrs: vec![],
        chunk_seqs: None,
    }
}

#[derive(::clickhouse::Row, serde::Deserialize)]
struct CountRow {
    n: u64,
}

async fn row_count(idx: &ClickHouseLineIndex, where_clause: &str) -> u64 {
    idx.client()
        .expect("a local target owns its client")
        .query(&format!(
            "SELECT count() AS n FROM log_lines_index WHERE {where_clause}"
        ))
        .fetch_one::<CountRow>()
        .await
        .expect("row count query")
        .n
}

async fn table_count(idx: &ClickHouseLineIndex, table: &str, where_clause: &str) -> u64 {
    idx.client()
        .expect("a local target owns its client")
        .query(&format!(
            "SELECT count() AS n FROM {table} FINAL WHERE {where_clause}"
        ))
        .fetch_one::<CountRow>()
        .await
        .expect("table count query")
        .n
}

// ── 1. connect: migration + idempotency ─────────────────────────────────

#[tokio::test]
async fn connect_applies_migration_and_is_idempotent() {
    let Some(cfg) = shared_config().await else {
        eprintln!("Skipping: Docker unavailable");
        return;
    };

    let idx = ClickHouseLineIndex::connect(LineIndexTarget::Local(cfg.clone()))
        .await
        .expect("first connect should apply migration 0001 and version-gate the server");
    let version = idx
        .version()
        .expect("a local target probes the server version");
    assert!(
        version.at_least(25, 3),
        "container reports {version}, expected >= 25.3"
    );

    let tracked_after_first = idx
        .client()
        .expect("a local target owns its client")
        .query(
            "SELECT count() AS n FROM _temps_ch_log_index_migrations \
             WHERE name = '0001_log_lines_index'",
        )
        .fetch_one::<CountRow>()
        .await
        .expect("query tracking table")
        .n;
    assert_eq!(
        tracked_after_first, 1,
        "migration 0001 recorded exactly once"
    );

    // Second connect against the same server must be idempotent: no
    // re-application, no duplicate tracking row (the "skipped=1" path).
    let idx2 = ClickHouseLineIndex::connect(LineIndexTarget::Local(cfg.clone()))
        .await
        .expect("second connect should be idempotent");
    assert_eq!(idx2.version(), idx.version());

    let tracked_after_second = idx2
        .client()
        .expect("a local target owns its client")
        .query(
            "SELECT count() AS n FROM _temps_ch_log_index_migrations \
             WHERE name = '0001_log_lines_index'",
        )
        .fetch_one::<CountRow>()
        .await
        .expect("query tracking table again")
        .n;
    assert_eq!(
        tracked_after_second, 1,
        "second connect must not duplicate the tracking row"
    );
}

// ── 2 & 3. index_chunk + analytics over the indexed data ────────────────

#[tokio::test]
async fn index_chunk_and_analytics_over_real_clickhouse() {
    let Some(cfg) = shared_config().await else {
        eprintln!("Skipping: Docker unavailable");
        return;
    };
    let idx = ClickHouseLineIndex::connect(LineIndexTarget::Local(cfg.clone()))
        .await
        .expect("connect");

    let base = Utc::now();

    let labels_checkout = labels(9101, "checkout", "prod", "ch-checkout", 11);
    let lines_checkout = vec![
        mkline(base, LogLevel::Info, "1", "hit", "", 200, 12.5),
        mkline(
            base + Duration::milliseconds(1),
            LogLevel::Info,
            "2",
            "miss",
            "",
            200,
            20.0,
        ),
        mkline(
            base + Duration::milliseconds(2),
            LogLevel::Error,
            "3",
            "hit",
            "req-unique-777",
            500,
            99.9,
        ),
    ];

    let labels_worker = labels(9102, "worker-svc", "prod", "ch-worker", 12);
    let lines_worker = vec![
        mkline(
            base + Duration::milliseconds(3),
            LogLevel::Info,
            "4",
            "miss",
            "",
            200,
            5.0,
        ),
        mkline(
            base + Duration::milliseconds(4),
            LogLevel::Info,
            "5",
            "hit",
            "",
            200,
            8.0,
        ),
    ];

    let labels_api = labels(9103, "api", "staging", "ch-api", 13);
    let lines_api = vec![mkline(
        base + Duration::milliseconds(5),
        LogLevel::Warn,
        "6",
        "miss",
        "",
        404,
        3.0,
    )];

    let seg_checkout = Arc::new(lines_checkout);
    let seg_worker = Arc::new(lines_worker);
    let seg_api = Arc::new(lines_api);

    let out = idx
        .index_chunk(501, &labels_checkout, std::slice::from_ref(&seg_checkout))
        .await
        .expect("index chunk A");
    assert_eq!(out, IndexOutcome::Indexed);
    let out = idx
        .index_chunk(502, &labels_worker, std::slice::from_ref(&seg_worker))
        .await
        .expect("index chunk B");
    assert_eq!(out, IndexOutcome::Indexed);
    let out = idx
        .index_chunk(503, &labels_api, std::slice::from_ref(&seg_api))
        .await
        .expect("index chunk C");
    assert_eq!(out, IndexOutcome::Indexed);

    let total = row_count(&idx, "project_id IN (9101, 9102, 9103)").await;
    assert_eq!(total, 6, "row count must equal the number of lines indexed");

    // Re-index chunk A (the seal pipeline is idempotent, so this happens on
    // retry): duplicate rows must collapse away on merge, never double-count.
    let out = idx
        .index_chunk(501, &labels_checkout, std::slice::from_ref(&seg_checkout))
        .await
        .expect("reindex chunk A");
    assert_eq!(out, IndexOutcome::Indexed);

    idx.client()
        .expect("a local target owns its client")
        .query("OPTIMIZE TABLE log_lines_index FINAL")
        .execute()
        .await
        .expect("optimize table");

    let chunk_a_count = row_count(&idx, "chunk_seq = 501").await;
    assert_eq!(
        chunk_a_count, 3,
        "re-indexing the same chunk must not double its rows after a merge"
    );
    let total_after = row_count(&idx, "project_id IN (9101, 9102, 9103)").await;
    assert_eq!(
        total_after, 6,
        "total row count must stay at 6 after the merge"
    );

    // ── Analytics ────────────────────────────────────────────────────
    let query = scoped_query(vec![9101, 9102, 9103]);

    // Attribute-key counts are batched in memory; write them out first.
    let written = idx.flush_rollups().await.expect("flush_rollups");
    assert!(
        written > 0,
        "indexed lines with attributes must produce key counts"
    );

    let keys = idx
        .attribute_keys(&query, 50)
        .await
        .expect("attribute_keys");
    let key_names: Vec<&str> = keys.iter().map(|k| k.value.as_str()).collect();
    assert!(
        key_names.contains(&"worker"),
        "dynamic key 'worker' must be listed: {key_names:?}"
    );
    assert!(
        key_names.contains(&"cache"),
        "dynamic key 'cache' must be listed: {key_names:?}"
    );
    for canonical in [
        "request_id",
        "status_code",
        "duration_ms",
        "trace_id",
        "span_id",
        "http_method",
        "http_route",
    ] {
        assert!(
            !key_names.contains(&canonical),
            "canonical key {canonical:?} must not appear in attribute_keys: {key_names:?}"
        );
    }

    let facets = idx
        .facets(
            &query,
            &[],
            &[
                GroupKey::Attr("worker".into()),
                GroupKey::Label(FacetField::Service),
            ],
            50,
        )
        .await
        .expect("facets");
    let worker_values = facets.get("worker").expect("worker facet present");
    assert_eq!(
        worker_values.iter().map(|v| v.count).sum::<i64>(),
        6,
        "worker facet counts must sum to the indexed line count: {worker_values:?}"
    );
    let service_values = facets.get("service").expect("service facet present");
    let service_names: std::collections::BTreeSet<&str> =
        service_values.iter().map(|v| v.value.as_str()).collect();
    assert_eq!(
        service_names,
        ["api", "checkout", "worker-svc"].into_iter().collect(),
        "service facet must list every indexed service"
    );

    let hist = idx
        .histogram(&query, &[], 3600, None, 5)
        .await
        .expect("histogram");
    let hist_total: i64 = hist.iter().map(|b| b.count).sum();
    assert_eq!(
        hist_total, 6,
        "histogram bucket counts must sum to the indexed line count"
    );

    let p95 = idx
        .aggregate(
            &query,
            &[],
            &[GroupKey::Label(FacetField::Service)],
            &Metric::P95("duration_ms".into()),
            10,
        )
        .await
        .expect("p95 aggregate");
    assert!(!p95.is_empty(), "p95 must return one row per service");
    assert!(
        p95.iter().all(|r| r.value.is_finite()),
        "p95(duration_ms) must be finite for every service: {p95:?}"
    );

    let pointers = idx
        .search_pointers(
            &query,
            &[AttrPredicate {
                key: "request_id".into(),
                op: AttrOp::Eq,
                value: Some("req-unique-777".into()),
            }],
        )
        .await
        .expect("search_pointers");
    assert_eq!(
        pointers.len(),
        1,
        "exactly one line carries this request_id: {pointers:?}"
    );
    assert_eq!(pointers[0].chunk_seq, 501);

    let matches = idx
        .matching_chunks(
            &query,
            &[AttrPredicate {
                key: "worker".into(),
                op: AttrOp::Eq,
                value: Some("3".into()),
            }],
            10,
        )
        .await
        .expect("matching_chunks");
    assert_eq!(
        matches,
        vec![501],
        "only chunk A has a line with worker = 3"
    );

    // An empty allow-list must never leak data, no matter how it is scoped.
    let denied = scoped_query(vec![]);
    let denied_matches = idx
        .matching_chunks(&denied, &[], 10)
        .await
        .expect("denied matching_chunks");
    assert!(
        denied_matches.is_empty(),
        "empty allow-list must yield no chunks"
    );
    let denied_pointers = idx
        .search_pointers(&denied, &[])
        .await
        .expect("denied search_pointers");
    assert!(
        denied_pointers.is_empty(),
        "empty allow-list must yield no pointers"
    );
}

// ── 4a. a tombstone without a chunk-day entry keeps masking ─────────────

/// `log_chunk_days` expires at `day + retention`, before the lines of that
/// day do (`ts + retention`, and later still under `ttl_only_drop_parts`).
/// A reclaim pass must not read "no chunk-day entry" as "no rows": it clears
/// only the tombstones of chunks whose rows it deleted itself.
#[tokio::test]
#[serial_test::serial(clickhouse_tombstones)]
async fn reclaim_keeps_a_tombstone_whose_chunk_day_entry_expired() {
    let Some(cfg) = shared_config().await else {
        eprintln!("Skipping: Docker unavailable");
        return;
    };
    let idx = ClickHouseLineIndex::connect(LineIndexTarget::Local(cfg.clone()))
        .await
        .expect("connect");

    let chunk_labels = labels(9202, "tmp-svc", "prod", "ch-ttl", 22);
    let seg = Arc::new(vec![mkline(
        Utc::now(),
        LogLevel::Info,
        "x",
        "hit",
        "",
        200,
        1.0,
    )]);
    idx.index_chunk(602, &chunk_labels, std::slice::from_ref(&seg))
        .await
        .expect("index chunk");
    idx.forget_chunks(&[602]).await.expect("forget_chunks");

    // What the chunk-day TTL does before the lines' TTL catches up.
    idx.client()
        .expect("a local target owns its client")
        .query("DELETE FROM log_chunk_days WHERE chunk_seq = 602")
        .execute()
        .await
        .expect("expire the chunk-day entry");

    idx.reclaim_forgotten().await.expect("reclaim_forgotten");

    assert_eq!(
        row_count(&idx, "chunk_seq = 602").await,
        1,
        "the pass had no partition to reclaim the rows from"
    );
    assert_eq!(
        table_count(&idx, "log_forgotten_chunks", "chunk_seq = 602").await,
        1,
        "the tombstone must stay while its rows exist"
    );
    let visible = idx
        .matching_chunks(&scoped_query(vec![9202]), &[], 100)
        .await
        .expect("matching chunks");
    assert!(
        !visible.contains(&602),
        "the forgotten chunk must stay invisible: {visible:?}"
    );
}

// ── 4b. a tombstone written during a reclaim pass survives it ───────────

/// A forget written while a reclaim pass runs (a late reindex write was
/// found to belong to a withdrawn chunk) masks rows that landed after the
/// pass deleted the chunk's rows: the pass clears only the tombstones that
/// existed when it started, even once the chunk has no chunk-day entry left.
#[tokio::test]
#[serial_test::serial(clickhouse_tombstones)]
async fn reclaim_keeps_a_tombstone_written_after_the_pass_started() {
    let Some(cfg) = shared_config().await else {
        eprintln!("Skipping: Docker unavailable");
        return;
    };
    let idx = ClickHouseLineIndex::connect(LineIndexTarget::Local(cfg.clone()))
        .await
        .expect("connect");

    let chunk_labels = labels(9203, "tmp-svc", "prod", "ch-late", 23);
    let seg = Arc::new(vec![mkline(
        Utc::now(),
        LogLevel::Info,
        "x",
        "hit",
        "",
        200,
        1.0,
    )]);
    idx.index_chunk(603, &chunk_labels, std::slice::from_ref(&seg))
        .await
        .expect("index chunk");
    // Stamped after any moment the pass can start at, as a forget written
    // while it runs would be.
    idx.client()
        .expect("a local target owns its client")
        .query(
            "INSERT INTO log_forgotten_chunks (chunk_seq, forgotten_at) \
             VALUES (603, now64(3, 'UTC') + INTERVAL 1 HOUR)",
        )
        .execute()
        .await
        .expect("write a tombstone newer than the pass");

    idx.reclaim_forgotten().await.expect("reclaim_forgotten");

    assert_eq!(
        row_count(&idx, "chunk_seq = 603").await,
        0,
        "the pass reclaimed the chunk's rows"
    );
    assert_eq!(
        table_count(&idx, "log_chunk_days", "chunk_seq = 603").await,
        0,
        "and its chunk-day entry"
    );
    assert_eq!(
        table_count(&idx, "log_forgotten_chunks", "chunk_seq = 603").await,
        1,
        "a tombstone newer than the pass stays"
    );
}

// ── 4. forget_chunks + set_retention_days ────────────────────────────────

#[tokio::test]
#[serial_test::serial(clickhouse_tombstones)]
async fn forget_chunks_and_retention_over_real_clickhouse() {
    let Some(cfg) = shared_config().await else {
        eprintln!("Skipping: Docker unavailable");
        return;
    };
    let idx = ClickHouseLineIndex::connect(LineIndexTarget::Local(cfg.clone()))
        .await
        .expect("connect");

    let base = Utc::now();
    let chunk_labels = labels(9201, "tmp-svc", "prod", "ch-tmp", 21);
    let lines = vec![
        mkline(base, LogLevel::Info, "x", "hit", "", 200, 1.0),
        mkline(
            base + Duration::milliseconds(1),
            LogLevel::Info,
            "y",
            "miss",
            "",
            200,
            2.0,
        ),
    ];
    let seg = Arc::new(lines);
    let out = idx
        .index_chunk(601, &chunk_labels, std::slice::from_ref(&seg))
        .await
        .expect("index chunk");
    assert_eq!(out, IndexOutcome::Indexed);

    let before = row_count(&idx, "chunk_seq = 601").await;
    assert_eq!(before, 2, "chunk must be indexed before forgetting it");

    // The view filled the chunk -> day-partition map in the same insert.
    let days = table_count(&idx, "log_chunk_days", "chunk_seq = 601").await;
    assert!(
        days >= 1,
        "indexed chunk must have its day partition recorded"
    );

    idx.forget_chunks(&[601]).await.expect("forget_chunks");

    // A forget is a tombstone, not a table-wide mutation: the rows stay
    // until the reclaim pass, but no read can see them any more.
    assert_eq!(
        table_count(&idx, "log_forgotten_chunks", "chunk_seq = 601").await,
        1,
        "forget_chunks must write a tombstone"
    );
    let visible = idx
        .matching_chunks(&scoped_query(vec![9201]), &[], 100)
        .await
        .expect("matching chunks");
    assert!(
        !visible.contains(&601),
        "a forgotten chunk must be invisible to reads before it is reclaimed: {visible:?}"
    );

    // Reclaim deletes the rows partition by partition and then clears both
    // bookkeeping tables.
    let reclaimed = idx.reclaim_forgotten().await.expect("reclaim_forgotten");
    assert!(reclaimed >= 1, "the forgotten chunk must be reclaimed");
    let after = row_count(&idx, "chunk_seq = 601").await;
    assert_eq!(after, 0, "reclaim must remove the forgotten chunk's rows");
    assert_eq!(
        table_count(&idx, "log_chunk_days", "chunk_seq = 601").await,
        0,
        "reclaimed chunk days must be cleared"
    );
    assert_eq!(
        table_count(&idx, "log_forgotten_chunks", "chunk_seq = 601").await,
        0,
        "a tombstone whose rows are gone must be cleared"
    );
    // Rate-limited: a second pass right away does nothing.
    assert_eq!(idx.reclaim_forgotten().await.expect("second reclaim"), 0);

    // A forgotten chunk that never existed is a no-op, not an error.
    idx.forget_chunks(&[999_999])
        .await
        .expect("forget_chunks on unknown seq");
    idx.forget_chunks(&[])
        .await
        .expect("forget_chunks on empty list");

    // Retention: MODIFY TTL is applied, and re-applying the same value is a
    // metadata-only no-op (in-process short circuit).
    idx.set_retention_days(7).await.expect("set_retention_days");
    idx.set_retention_days(7)
        .await
        .expect("set_retention_days must be idempotent");

    #[derive(::clickhouse::Row, serde::Deserialize)]
    struct EngineRow {
        engine_full: String,
    }
    let engine = idx
        .client()
        .expect("a local target owns its client")
        .query(
            "SELECT engine_full FROM system.tables \
             WHERE database = 'temps_test' AND name = 'log_lines_index'",
        )
        .fetch_one::<EngineRow>()
        .await
        .expect("query system.tables");
    assert!(
        engine.engine_full.contains("toIntervalDay(7)"),
        "TTL must be aligned to the new retention (7 days): {}",
        engine.engine_full
    );
    // Tombstones outlive the lines by a day: a forgotten line can survive
    // until its whole day part expires.
    let tombstones = idx
        .client()
        .expect("a local target owns its client")
        .query(
            "SELECT engine_full FROM system.tables \
             WHERE database = 'temps_test' AND name = 'log_forgotten_chunks'",
        )
        .fetch_one::<EngineRow>()
        .await
        .expect("query system.tables");
    assert!(
        tombstones.engine_full.contains("toIntervalDay(8)"),
        "tombstone TTL must be retention + 1 day (8 days): {}",
        tombstones.engine_full
    );
}

// ── Unfinished merges ───────────────────────────────────────────────────

/// A merge that stopped between indexing the merged chunk and retiring its
/// sources leaves the lines of both in the index. Finishing it, or purging
/// what it was merged from, leaves each line in the index once or not at all.
#[tokio::test]
#[serial_test::serial(clickhouse_tombstones)]
async fn a_stopped_merge_leaves_no_line_twice_in_the_index() {
    use temps_log_aggregator::chunk::cache::ChunkCache;
    use temps_log_aggregator::services::{attribute_page, CompactorService};
    use temps_log_aggregator::store::chunk_store::{ChunkStore, NoHeads};
    use temps_log_aggregator::store::manifest::ManifestRepo;
    use temps_log_aggregator::{
        ChunkWriterService, FilesystemStorage, LogMetadataService, LogStorage, RetentionService,
    };

    let Some(cfg) = shared_config().await else {
        eprintln!("Skipping: Docker unavailable");
        return;
    };
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) if temps_test_utils::is_container_runtime_unavailable(&e.to_string()) => {
            eprintln!("Skipping: no database ({e})");
            return;
        }
        Err(e) => panic!("test database: {e}"),
    };
    let idx = ClickHouseLineIndex::connect(LineIndexTarget::Local(cfg.clone()))
        .await
        .expect("connect");
    // Chunk seqs no other test of this file uses.
    db.execute_sql("SELECT setval(pg_get_serial_sequence('log_chunks', 'seq'), 940000)")
        .await
        .expect("move the chunk seqs");
    let dir = tempfile::tempdir().unwrap();
    let storage: Arc<dyn LogStorage> =
        Arc::new(FilesystemStorage::new(dir.path().join("store")).unwrap());
    let manifests = Arc::new(ManifestRepo::new(db.connection_arc()));
    let writer = ChunkWriterService::open_with_index(
        storage.clone(),
        manifests.clone(),
        Some(dir.path().join("wal")),
        None,
        idx.clone(),
    )
    .await
    .expect("open the writer");
    let compactor = CompactorService::new(manifests.clone(), storage.clone(), None)
        .with_line_index(idx.clone());
    let cache = ChunkCache::open(Some(dir.path().join("cache")), 8 * 1024 * 1024)
        .await
        .expect("open the cache");
    let store = ChunkStore::new(
        ManifestRepo::new(db.connection_arc()),
        storage.clone(),
        cache,
        Arc::new(NoHeads),
    );
    let attrs = [AttrPredicate {
        key: "worker".into(),
        op: AttrOp::Exists,
        value: None,
    }];
    let (start, end) = (
        Utc::now() - Duration::minutes(30),
        Utc::now() + Duration::minutes(1),
    );

    for (project_id, purged) in [(9401, false), (9402, true)] {
        let container = format!("ch-stopped-merge-{project_id}");
        let mut ts = Utc::now() - Duration::minutes(10);
        for _ in 0..4 {
            for _ in 0..10 {
                ts += Duration::milliseconds(3);
                let line = LogLine {
                    project_id,
                    container_id: container.clone(),
                    ..mkline(ts, LogLevel::Info, "x", "hit", "", 200, 1.0)
                };
                writer.write_line(line).await.expect("write a line");
            }
            writer.flush_all().await;
        }
        // The swap can neither retire the sources nor withdraw the merge, as
        // when the process stops right there.
        db.execute_sql(
            "CREATE OR REPLACE FUNCTION stop_the_swap() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'test: stopped'; END $$",
        )
        .await
        .unwrap();
        db.execute_sql(
            "CREATE TRIGGER stop_the_swap BEFORE UPDATE ON log_chunks FOR EACH ROW \
             WHEN (NEW.deleted_at IS DISTINCT FROM OLD.deleted_at) \
             EXECUTE FUNCTION stop_the_swap()",
        )
        .await
        .unwrap();
        compactor.compact_window(start, end).await;
        db.execute_sql("DROP TRIGGER stop_the_swap ON log_chunks")
            .await
            .unwrap();
        let indexed = |idx: Arc<ClickHouseLineIndex>| async move {
            let mut seqs = idx
                .matching_chunks(&scoped_query(vec![project_id]), &[], 100)
                .await
                .expect("matching chunks");
            seqs.sort_unstable();
            seqs
        };
        let live = manifests
            .for_container_window(&container, start, end)
            .await
            .unwrap();
        assert_eq!(live.len(), 4, "the merged chunk is not live yet: {live:?}");
        let before = indexed(idx.clone()).await;
        assert_eq!(before.len(), 5, "the merged chunk is indexed: {before:?}");
        // Every line is in the index twice, the copy that is not live first. A
        // search by attribute shows the live one, also when it asks for a
        // single line.
        let mut query = scoped_query(vec![project_id]);
        let scope = query.scope.clone();
        query.limit = 1;
        let hidden = idx.search_pointers(&query, &attrs).await.unwrap().remove(0);
        assert!(live.iter().all(|m| m.seq != hidden.chunk_seq));
        for limit in [1, 7, 200] {
            query.limit = limit;
            query.before = None;
            let mut seen = Vec::new();
            loop {
                let page = attribute_page(idx.as_ref(), &store, query.clone(), &attrs, &scope)
                    .await
                    .expect("search by attribute");
                assert!(page.stopped_at.is_none());
                assert!(page.next.is_none() || page.records.len() == limit as usize);
                seen.extend(
                    page.records
                        .iter()
                        .map(|r| r.key().chunk_position().unwrap()),
                );
                match page.next {
                    Some(next) => query.before = Some(next),
                    None => break,
                }
            }
            assert!(seen
                .iter()
                .all(|(seq, _)| live.iter().any(|m| m.seq == *seq)));
            let lines = seen.len();
            seen.sort_unstable();
            seen.dedup();
            assert_eq!((lines, seen.len()), (40, 40), "page size {limit}");
        }

        if purged {
            let result = RetentionService::new(
                manifests.clone(),
                Arc::new(LogMetadataService::new(db.connection_arc())),
            )
            .with_line_index(idx.clone())
            .manual_purge(project_id, Utc::now())
            .await
            .expect("purge");
            assert_eq!(result.chunks_failed, 0);
            assert!(
                indexed(idx.clone()).await.is_empty(),
                "neither the sources' lines nor the merged chunk's"
            );
            continue;
        }
        let report = compactor.compact_window(start, end).await;
        assert_eq!(report.failed, 0, "{report:?}");
        let live = manifests
            .for_container_window(&container, start, end)
            .await
            .unwrap();
        assert_eq!(live.len(), 1, "{live:?}");
        assert_eq!(indexed(idx.clone()).await, [live[0].seq]);
        assert_eq!(
            row_count(&idx, &format!("chunk_seq = {}", live[0].seq)).await,
            40
        );
    }
}
