// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Real-ClickHouse integration test for the OTel metrics storage path.
//!
//! Spins up a `clickhouse/clickhouse-server` testcontainer, runs the OTel CH
//! migrations (which create the `metrics` table via `0003_metrics.sql`), then
//! round-trips a Gauge and a Histogram `MetricPoint` through the native
//! `ClickHouseOtelStorage` metric methods:
//!
//!   store_metrics -> query_metrics + list_metric_names
//!
//! If Docker is not reachable the test skips gracefully (per CLAUDE.md: Docker
//! tests must NEVER be `#[ignore]`d — they detect unavailability at runtime and
//! return).
//!
//! The inner `TimescaleDbStorage` is wired to a sea-orm `MockDatabase` because
//! the metric methods under test (`store_metrics`, `query_metrics`,
//! `list_metric_names`) read/write only ClickHouse and never touch the inner
//! Postgres storage. No Postgres container is required.

// Test-only helpers outside `#[test]` fns (fixtures, mock servers, setup):
// a panic there is the test failure, which is what we want.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{Duration, Utc};
use sea_orm::{DatabaseBackend, MockDatabase};

use temps_otel::storage::clickhouse::{ClickHouseOtelConfig, ClickHouseOtelStorage};
use temps_otel::storage::timescaledb::TimescaleDbStorage;
use temps_otel::storage::OtelStorage;
use temps_otel::types::{
    AggregationTemporality, LogQuery, LogRecord, LogSeverity, MetricAggregation, MetricPoint,
    MetricQuery, MetricType, ResourceInfo, SpanKind, SpanRecord, SpanStatusCode,
};

#[derive(::clickhouse::Row, serde::Deserialize)]
struct ChTypeNameRow {
    type_name: String,
}

/// Start a real ClickHouse testcontainer, wait for it to accept queries, and
/// apply the OTel CH migrations. Returns the connected config + container
/// handle, or `None` when Docker is unavailable (test should skip).
async fn start_ch_container() -> Option<(ClickHouseOtelConfig, Box<dyn std::any::Any + Send>)> {
    use testcontainers::{
        core::{wait::HttpWaitStrategy, ContainerPort, WaitFor},
        runners::AsyncRunner,
        GenericImage, ImageExt,
    };

    // This storage suite exercises the production-generation ClickHouse used
    // by the schema benchmarks. decode_to_store_test remains pinned to 24.8,
    // so together they cover both ends of the supported server range. Newer
    // ClickHouse versions expose bare empty arrays as Array(Nothing).
    let image = GenericImage::new("clickhouse/clickhouse-server", "26.2.5")
        .with_exposed_port(ContainerPort::Tcp(8123))
        // The clickhouse-server image writes "Ready for connections" only to its
        // in-container log file — never to stdout/stderr — so a log-message wait
        // always times out and the test silently skips. Wait on the HTTP /ping
        // endpoint (returns 200 "Ok." once the server accepts queries) instead.
        .with_wait_for(WaitFor::http(
            HttpWaitStrategy::new("/ping")
                .with_port(ContainerPort::Tcp(8123))
                .with_expected_status_code(200u16),
        ))
        .with_env_var("CLICKHOUSE_DB", "temps_otel_test")
        // Do NOT set CLICKHOUSE_USER=default (the image's user-init then rejects
        // the pre-existing default user) and do NOT use an empty password (an
        // empty CLICKHOUSE_PASSWORD leaves `default` unauthenticatable).
        .with_env_var("CLICKHOUSE_PASSWORD", "test");

    let container = match image.start().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Skipping ClickHouse OTel metrics test: cannot start container ({e})");
            return None;
        }
    };

    let host_port = match container.get_host_port_ipv4(8123).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Skipping ClickHouse OTel metrics test: cannot get host port ({e})");
            return None;
        }
    };

    let url = format!("http://127.0.0.1:{host_port}");
    let config = ClickHouseOtelConfig::new(&url, "temps_otel_test", "default", "test");

    // A bare client for the migration runner + readiness probe.
    let probe = temps_clickhouse::build_client(
        &url,
        "temps_otel_test",
        "default",
        "test",
        temps_clickhouse::ClickHouseCompression::Lz4,
    );

    // Wait until the HTTP listener actually accepts queries.
    let mut last_err = String::new();
    for _ in 0..30 {
        match probe.query("SELECT 1").execute().await {
            Ok(_) => {
                last_err.clear();
                break;
            }
            Err(e) => {
                last_err = format!("{e}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
    if !last_err.is_empty() {
        eprintln!("Skipping ClickHouse OTel metrics test: server never became ready ({last_err})");
        return None;
    }

    // Prove this test server exposes the production failure mode. A regression
    // to a bare [] projection will therefore fail when the clickhouse client
    // parses the Array(Nothing) response header into a typed Vec<T> field.
    let empty_array_type = probe
        .query("SELECT toTypeName([]) AS type_name")
        .fetch_one::<ChTypeNameRow>()
        .await
        .expect("query empty-array ClickHouse type");
    assert_eq!(empty_array_type.type_name, "Array(Nothing)");

    // Apply OTel CH migrations (spans + metrics). This MUST succeed — it is the
    // entire reason for the test. Assert loudly on failure.
    temps_otel::storage::clickhouse::migrations::apply_migrations(&probe, "temps_otel_test")
        .await
        .expect("apply_migrations failed against testcontainer ClickHouse");

    Some((config, Box::new(container)))
}

/// Container handle + a connected `ClickHouseOtelStorage`. Returns `None` when
/// Docker is unavailable so the test can skip without failing CI.
async fn setup() -> Option<(ClickHouseOtelStorage, Box<dyn std::any::Any + Send>)> {
    let (config, container) = start_ch_container().await?;

    // The inner Timescale storage is never exercised by the metric methods under
    // test; a MockDatabase satisfies the constructor without a Postgres server.
    // The trace-refs test IS an exception: `get_trace_ref_projects` unions the
    // ClickHouse rows with the inner Postgres table, so a stack of empty query
    // results is queued for those lookups (unused results are harmless to the
    // metric tests, which never touch the mock).
    let empty_pg_result = || Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new();
    let mock_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(std::iter::repeat_with(empty_pg_result).take(8))
        .into_connection();
    let inner = Arc::new(TimescaleDbStorage::new(Arc::new(mock_db), None));

    let storage = ClickHouseOtelStorage::new(
        config,
        inner,
        Arc::new(temps_core::FixedRetentionResolver),
        None,
    );
    Some((storage, container))
}

/// Same as [`setup`], but the inner `TimescaleDbStorage` is configured with a
/// real per-project quota limit (`quota_bytes_per_project`), and its
/// `MockDatabase` answers that PostgreSQL still holds logs from before
/// ClickHouse was turned on (asked once), then has one queued response to
/// `hypertable_bytes_for_project("otel_log_events", ...)` per
/// `get_storage_quota`/`check_quota` call the test makes. Used by the
/// storage-quota regression test below, which needs `get_storage_quota` to
/// take its real (non-early-exit) path.
async fn setup_with_quota(
    limit_bytes: u64,
    logs_bytes_per_call: i64,
    calls: usize,
) -> Option<(ClickHouseOtelStorage, Box<dyn std::any::Any + Send>)> {
    let (config, container) = start_ch_container().await?;

    let log_row =
        move || BTreeMap::from([("total_bytes", sea_orm::Value::from(logs_bytes_per_call))]);
    let old_logs = BTreeMap::from([
        ("oldest", sea_orm::Value::from(Utc::now())),
        ("newest", sea_orm::Value::from(Utc::now())),
    ]);
    let mock_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![old_logs]])
        .append_query_results(std::iter::repeat_with(move || vec![log_row()]).take(calls))
        .into_connection();
    let inner = Arc::new(TimescaleDbStorage::with_config(
        Arc::new(mock_db),
        None,
        Some(limit_bytes),
        None,
    ));

    let storage = ClickHouseOtelStorage::new(
        config,
        inner,
        Arc::new(temps_core::FixedRetentionResolver),
        None,
    );
    Some((storage, container))
}

fn gauge_point() -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        101,
        Some(9),
        ResourceInfo {
            service_name: "checkout".into(),
            service_version: Some("2.0.0".into()),
            deployment_environment: Some("production".into()),
            attributes: BTreeMap::new(),
        },
        "http.server.active_requests".into(),
        MetricType::Gauge,
        "1".into(),
        Utc::now(),
        {
            let mut m = BTreeMap::new();
            m.insert("http.method".into(), "POST".into());
            m
        },
    );
    p.value = Some(7.0);
    p
}

fn histogram_point() -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        101,
        Some(9),
        ResourceInfo {
            service_name: "checkout".into(),
            service_version: Some("2.0.0".into()),
            deployment_environment: Some("production".into()),
            attributes: BTreeMap::new(),
        },
        "http.server.duration".into(),
        MetricType::Histogram,
        "ms".into(),
        Utc::now(),
        BTreeMap::new(),
    );
    p.histogram_count = Some(4);
    p.histogram_sum = Some(400.0);
    p.histogram_min = Some(10.0);
    p.histogram_max = Some(200.0);
    p.histogram_bounds = Some(vec![0.0, 50.0, 100.0]);
    p.histogram_bucket_counts = Some(vec![1, 1, 1, 1]);
    // Synthetic scalar value (mean) so query_metrics has a number to aggregate.
    p.value = Some(100.0);
    p
}

#[tokio::test]
async fn metrics_roundtrip_store_query_list() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };

    // 1. Store a Gauge + Histogram point.
    let stored = storage
        .store_metrics(vec![gauge_point(), histogram_point()])
        .await
        .expect("store_metrics should succeed");
    assert_eq!(stored, 2, "both points should be written");

    // 2. list_metric_names returns both distinct names, sorted.
    let names = storage
        .list_metric_names(101)
        .await
        .expect("list_metric_names should succeed");
    assert_eq!(
        names,
        vec![
            "http.server.active_requests".to_string(),
            "http.server.duration".to_string(),
        ],
        "distinct metric names should round-trip, sorted"
    );

    // A different project sees nothing.
    let other = storage
        .list_metric_names(999)
        .await
        .expect("list_metric_names for empty project should succeed");
    assert!(other.is_empty(), "other project must see no metrics");

    // 3. query_metrics on the gauge returns a bucket with the stored value.
    let buckets = storage
        .query_metrics(MetricQuery {
            project_id: 101,
            metric_name: Some("http.server.active_requests".into()),
            bucket_interval: Some("1 hour".into()),
            ..Default::default()
        })
        .await
        .expect("query_metrics should succeed");
    assert_eq!(buckets.len(), 1, "one gauge point -> one bucket");
    let b = &buckets[0];
    assert_eq!(b.count, 1);
    assert!((b.avg_value - 7.0).abs() < f64::EPSILON);
    assert!((b.min_value - 7.0).abs() < f64::EPSILON);
    assert!((b.max_value - 7.0).abs() < f64::EPSILON);
}

/// A gauge for `request.latency` carrying a single `http.method` label and a
/// scalar value, used to exercise group_by / label_filters / aggregation.
fn labelled_gauge(project_id: i32, method: &str, value: f64) -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        project_id,
        Some(9),
        ResourceInfo {
            service_name: "api".into(),
            service_version: Some("1.0.0".into()),
            deployment_environment: Some("production".into()),
            attributes: BTreeMap::new(),
        },
        "request.latency".into(),
        MetricType::Gauge,
        "ms".into(),
        Utc::now(),
        {
            let mut m = BTreeMap::new();
            m.insert("http.method".into(), method.to_string());
            m
        },
    );
    p.value = Some(value);
    p
}

#[tokio::test]
async fn query_metrics_aggregation_group_by_and_label_filter() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };

    // GET: values 10, 30 (avg 20, max 30); POST: value 100.
    // Give each point a distinct millisecond timestamp: the two GET points share a
    // series (project+metric+service+labels), so without distinct timestamps the
    // ReplacingMergeTree series key (… , timestamp, attributes_hash) would treat
    // them as one and keep only the latest. All three stay within the same hour
    // bucket, so the grouped query still yields exactly two series.
    let base = Utc::now();
    let mut points = vec![
        labelled_gauge(2002, "GET", 10.0),
        labelled_gauge(2002, "GET", 30.0),
        labelled_gauge(2002, "POST", 100.0),
    ];
    points[0].timestamp = base;
    points[1].timestamp = base + chrono::Duration::milliseconds(1);
    points[2].timestamp = base + chrono::Duration::milliseconds(2);
    let stored = storage
        .store_metrics(points)
        .await
        .expect("store_metrics should succeed");
    assert_eq!(stored, 3);

    // 1. max aggregation, no grouping → single bucket, max across all = 100.
    let buckets = storage
        .query_metrics(MetricQuery {
            project_id: 2002,
            metric_name: Some("request.latency".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Max,
            ..Default::default()
        })
        .await
        .expect("max query should succeed");
    assert_eq!(buckets.len(), 1, "one time bucket");
    assert!(
        (buckets[0].value - 100.0).abs() < f64::EPSILON,
        "max value should be 100, got {}",
        buckets[0].value
    );

    // 2. avg aggregation grouped by http.method → two series.
    let grouped = storage
        .query_metrics(MetricQuery {
            project_id: 2002,
            metric_name: Some("request.latency".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            group_by: vec!["http.method".into()],
            ..Default::default()
        })
        .await
        .expect("grouped query should succeed");
    assert_eq!(grouped.len(), 2, "one series per distinct method");
    for b in &grouped {
        let key = b
            .series_key
            .as_ref()
            .expect("grouped bucket must carry a series_key");
        assert_eq!(key.len(), 1);
        assert_eq!(key[0].0, "http.method");
        match key[0].1.as_str() {
            "GET" => assert!((b.value - 20.0).abs() < 1e-9, "GET avg should be 20"),
            "POST" => assert!((b.value - 100.0).abs() < 1e-9, "POST avg should be 100"),
            other => panic!("unexpected method label: {other}"),
        }
    }

    // 3. label_filters narrows to GET only → avg 20 over a single ungrouped series.
    let filtered = storage
        .query_metrics(MetricQuery {
            project_id: 2002,
            metric_name: Some("request.latency".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            label_filters: vec![("http.method".into(), "GET".into())],
            ..Default::default()
        })
        .await
        .expect("filtered query should succeed");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].count, 2, "only the two GET points");
    assert!((filtered[0].value - 20.0).abs() < 1e-9);

    // 4. p95 quantile aggregation populates the quantiles vec.
    let quant = storage
        .query_metrics(MetricQuery {
            project_id: 2002,
            metric_name: Some("request.latency".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Quantile(0.95),
            ..Default::default()
        })
        .await
        .expect("quantile query should succeed");
    assert_eq!(quant.len(), 1);
    assert_eq!(quant[0].quantiles.len(), 1, "one (q, value) pair");
    assert!((quant[0].quantiles[0].0 - 0.95).abs() < f64::EPSILON);
}

#[tokio::test]
async fn query_metrics_rejects_disallowed_label_key() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };

    // A group_by key with forbidden characters must be rejected before SQL.
    let err = storage
        .query_metrics(MetricQuery {
            project_id: 2002,
            group_by: vec!["evil key; DROP".into()],
            ..Default::default()
        })
        .await;
    assert!(err.is_err(), "disallowed label key must be rejected");
}

#[tokio::test]
async fn store_metrics_drops_disallowed_name() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };

    // A metric whose name contains a SQL-injection payload must be dropped at
    // the trust boundary and never written.
    let mut bad = gauge_point();
    bad.metric_name = "evil'; DROP TABLE metrics; --".into();
    bad.project_id = 555;

    let stored = storage
        .store_metrics(vec![bad])
        .await
        .expect("store_metrics should not error on a dropped point");
    assert_eq!(stored, 0, "the disallowed-name point must be dropped");

    let names = storage
        .list_metric_names(555)
        .await
        .expect("list_metric_names should succeed");
    assert!(names.is_empty(), "nothing should have been written");
}

/// A Sum (counter) point with an explicit temporality + scalar value.
fn counter_point(
    project_id: i32,
    metric_name: &str,
    temporality: AggregationTemporality,
    value: f64,
    ts: chrono::DateTime<Utc>,
) -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        project_id,
        Some(9),
        ResourceInfo {
            service_name: "api".into(),
            service_version: Some("1.0.0".into()),
            deployment_environment: Some("production".into()),
            attributes: BTreeMap::new(),
        },
        metric_name.into(),
        MetricType::Sum,
        "1".into(),
        ts,
        BTreeMap::new(),
    );
    p.value = Some(value);
    p.temporality = Some(temporality);
    p.is_monotonic = Some(true);
    p
}

#[tokio::test]
async fn query_metrics_rate_respects_temporality() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };

    let base = Utc::now();
    // Cumulative counter: raw running total 100 -> 130 within one hour; the
    // per-second rate is the within-bucket increase (130 - 100) / 3600.
    // Delta counter: per-interval increments 10 and 20; the rate is the SUM
    // (10 + 20) / 3600 — NOT max-min (which would be 10/3600). This is the
    // discriminating case that proves temporality is honoured.
    let points = vec![
        counter_point(
            3003,
            "cumulative.req",
            AggregationTemporality::Cumulative,
            100.0,
            base,
        ),
        counter_point(
            3003,
            "cumulative.req",
            AggregationTemporality::Cumulative,
            130.0,
            base + chrono::Duration::milliseconds(1),
        ),
        counter_point(3003, "delta.req", AggregationTemporality::Delta, 10.0, base),
        counter_point(
            3003,
            "delta.req",
            AggregationTemporality::Delta,
            20.0,
            base + chrono::Duration::milliseconds(1),
        ),
    ];
    assert_eq!(storage.store_metrics(points).await.expect("store"), 4);

    let secs = 3600.0;
    let rate_query = |name: &str| MetricQuery {
        project_id: 3003,
        metric_name: Some(name.into()),
        bucket_interval: Some("1 hour".into()),
        aggregation: MetricAggregation::RatePerSec,
        ..Default::default()
    };

    let cumulative = storage
        .query_metrics(rate_query("cumulative.req"))
        .await
        .expect("cumulative rate query");
    assert_eq!(cumulative.len(), 1);
    assert!(
        (cumulative[0].value - 30.0 / secs).abs() < 1e-9,
        "cumulative rate should be (130-100)/3600, got {}",
        cumulative[0].value
    );

    let delta = storage
        .query_metrics(rate_query("delta.req"))
        .await
        .expect("delta rate query");
    assert_eq!(delta.len(), 1);
    assert!(
        (delta[0].value - 30.0 / secs).abs() < 1e-9,
        "delta rate should be (10+20)/3600 (sum, not max-min), got {}",
        delta[0].value
    );
}

#[tokio::test]
async fn query_metrics_histogram_summary_aggregates_buckets() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };

    let base = Utc::now();
    let mk = |count: u64, sum: f64, buckets: Vec<u64>, ts: chrono::DateTime<Utc>| {
        let mut p = MetricPoint::skeleton(
            4004,
            Some(9),
            ResourceInfo {
                service_name: "api".into(),
                service_version: Some("1.0.0".into()),
                deployment_environment: Some("production".into()),
                attributes: BTreeMap::new(),
            },
            "http.server.duration".into(),
            MetricType::Histogram,
            "ms".into(),
            ts,
            BTreeMap::new(),
        );
        p.histogram_count = Some(count);
        p.histogram_sum = Some(sum);
        p.histogram_min = Some(1.0);
        p.histogram_max = Some(240.0);
        p.histogram_bounds = Some(vec![10.0, 100.0, 250.0]);
        p.histogram_bucket_counts = Some(buckets);
        p.value = Some(sum / count as f64); // synthetic mean
        p
    };
    // Two histogram points for the same series within one hour, same bounds.
    let stored = storage
        .store_metrics(vec![
            mk(4, 100.0, vec![1, 1, 1, 1], base),
            mk(
                6,
                200.0,
                vec![1, 2, 3, 0],
                base + chrono::Duration::milliseconds(1),
            ),
        ])
        .await
        .expect("store");
    assert_eq!(stored, 2);

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id: 4004,
            metric_name: Some("http.server.duration".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            ..Default::default()
        })
        .await
        .expect("histogram query");
    assert_eq!(buckets.len(), 1);
    let hs = buckets[0]
        .histogram_summary
        .as_ref()
        .expect("histogram_summary must be populated for a histogram metric");
    assert_eq!(hs.count, 10, "observation counts summed across the window");
    assert!((hs.sum - 300.0).abs() < f64::EPSILON);
    assert_eq!(hs.bounds, vec![10.0, 100.0, 250.0]);
    assert_eq!(
        hs.bucket_counts,
        vec![2, 3, 4, 1],
        "bucket counts summed element-wise"
    );
    assert_eq!(hs.min, Some(1.0));
    assert_eq!(hs.max, Some(240.0));
}

#[tokio::test]
async fn query_metrics_cumulative_histogram_uses_latest_not_sum() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };

    let base = Utc::now();
    let mk = |method: &str, count: u64, buckets: Vec<u64>, ts: chrono::DateTime<Utc>| {
        let mut p = MetricPoint::skeleton(
            5005,
            Some(9),
            ResourceInfo {
                service_name: "api".into(),
                service_version: Some("1.0.0".into()),
                deployment_environment: Some("production".into()),
                attributes: BTreeMap::new(),
            },
            "http.server.duration".into(),
            MetricType::Histogram,
            "ms".into(),
            ts,
            {
                let mut m = BTreeMap::new();
                m.insert("http.method".into(), method.to_string());
                m
            },
        );
        p.temporality = Some(AggregationTemporality::Cumulative);
        p.histogram_count = Some(count);
        p.histogram_sum = Some(count as f64 * 10.0);
        p.histogram_min = Some(1.0);
        p.histogram_max = Some(99.0);
        p.histogram_bounds = Some(vec![10.0, 100.0]); // 3 buckets incl +Inf
        p.histogram_bucket_counts = Some(buckets);
        p.value = Some(10.0);
        p
    };

    // CUMULATIVE histograms re-exported within one window (counts are running
    // totals). GET grows 10 -> 20 -> 30 across three exports; POST grows 25 -> 50
    // across two. A correct read must take each series' LATEST snapshot — never
    // sum the re-exports — then sum across the two series.
    let stored = storage
        .store_metrics(vec![
            mk("GET", 10, vec![4, 4, 2], base),
            mk(
                "GET",
                20,
                vec![8, 8, 4],
                base + chrono::Duration::milliseconds(1),
            ),
            mk(
                "GET",
                30,
                vec![12, 12, 6],
                base + chrono::Duration::milliseconds(2),
            ),
            mk(
                "POST",
                25,
                vec![10, 10, 5],
                base + chrono::Duration::milliseconds(1),
            ),
            mk(
                "POST",
                50,
                vec![20, 20, 10],
                base + chrono::Duration::milliseconds(3),
            ),
        ])
        .await
        .expect("store");
    assert_eq!(stored, 5);

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id: 5005,
            metric_name: Some("http.server.duration".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            ..Default::default()
        })
        .await
        .expect("histogram query");
    assert_eq!(buckets.len(), 1);
    let hs = buckets[0]
        .histogram_summary
        .as_ref()
        .expect("histogram_summary populated");
    // GET latest count 30 + POST latest count 50 = 80 (NOT 10+20+30+25+50=135).
    assert_eq!(
        hs.count, 80,
        "cumulative re-exports must collapse to per-series latest, then sum series"
    );
    // GET latest [12,12,6] + POST latest [20,20,10] = [32,32,16].
    assert_eq!(
        hs.bucket_counts,
        vec![32, 32, 16],
        "per-series latest buckets summed across series"
    );
}

/// Round-trip for the ADR-027 cross-project trace ref index on the ClickHouse
/// backend (`0006_trace_refs.sql`): record refs, re-record the same pair
/// (must dedupe, not duplicate), and look them up per trace_id. The lookup
/// unions with the inner Postgres storage — the queued-empty MockDatabase in
/// `setup()` stands in for a drained legacy table.
#[tokio::test]
async fn trace_refs_roundtrip_record_and_lookup() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };

    let t1 = "4bf92f3577b34da6a3ce929d0e0e4736".to_string();
    let t2 = "abcdef1234567890abcdef1234567890".to_string();

    storage
        .record_trace_refs(&[t1.clone(), t2.clone()], 1)
        .await
        .expect("record refs for project 1");
    // Re-recording an existing (trace_id, project_id) pair must be a no-op
    // at read time (GROUP BY + ReplacingMergeTree dedup).
    storage
        .record_trace_refs(std::slice::from_ref(&t1), 1)
        .await
        .expect("re-record same pair");
    storage
        .record_trace_refs(std::slice::from_ref(&t1), 2)
        .await
        .expect("record ref for project 2");

    let refs = storage
        .get_trace_ref_projects(&t1)
        .await
        .expect("lookup shared trace");
    let mut projects: Vec<i32> = refs.iter().map(|r| r.project_id).collect();
    projects.sort_unstable();
    assert_eq!(projects, vec![1, 2], "one entry per project, no duplicates");
    for r in &refs {
        // Sanity: first_seen decoded from DateTime64(3) into a real timestamp.
        assert!(r.first_seen.timestamp() > 1_500_000_000);
    }

    let refs_t2 = storage
        .get_trace_ref_projects(&t2)
        .await
        .expect("lookup single-project trace");
    assert_eq!(refs_t2.len(), 1);
    assert_eq!(refs_t2[0].project_id, 1);

    // Unknown trace_id resolves to an empty list, never an error.
    let none = storage
        .get_trace_ref_projects("00000000000000000000000000000000")
        .await
        .expect("lookup unknown trace");
    assert!(none.is_empty());
}

// ── Storage quota (ClickHouse-native span/metric accounting) ───────────────

/// Cheap xorshift64-based pseudo-random hex string generator. Used to give
/// each test span's attribute values high entropy (unlike a fixed repeated
/// filler string, which ZSTD — the codec ClickHouse compresses these parts
/// with — collapses to a near-zero footprint regardless of row count,
/// making it useless for asserting on real on-disk bytes).
fn pseudo_random_hex(seed: u64, len: usize) -> String {
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut out = String::with_capacity(len + 16);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push_str(&format!("{state:016x}"));
    }
    out.truncate(len);
    out
}

/// Build a sample SpanRecord with a sizeable, high-entropy `attributes`
/// payload, so a batch of these produces real, measurable (not
/// compressed-away) ClickHouse part bytes.
fn quota_test_span(project_id: i32, index: u32) -> SpanRecord {
    let start = Utc::now() - Duration::milliseconds(10);
    let mut attributes = BTreeMap::new();
    for key_idx in 0..20u32 {
        let seed = (index as u64) * 1000 + key_idx as u64;
        attributes.insert(
            format!("attribute.key.number.{key_idx}"),
            pseudo_random_hex(seed, 200),
        );
    }
    SpanRecord {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: ResourceInfo {
            service_name: "quota-test-service".into(),
            service_version: Some("1.0.0".into()),
            deployment_environment: Some("test".into()),
            attributes: BTreeMap::new(),
        },
        trace_id: format!("{index:032x}"),
        span_id: format!("{index:016x}"),
        parent_span_id: None,
        name: "quota-load-span".into(),
        kind: SpanKind::Internal,
        start_time: start,
        end_time: start + Duration::milliseconds(10),
        duration_ms: 10.0,
        status_code: SpanStatusCode::Ok,
        status_message: String::new(),
        attributes,
        events: vec![],
    }
}

/// Regression test for the ClickHouse-backed storage-quota gap: before this
/// fix, `ClickHouseOtelStorage::get_storage_quota`/`check_quota` delegated
/// straight to the inner `TimescaleDbStorage`, which sums Postgres
/// `otel_spans`/`otel_metrics`/`otel_log_events` hypertables — tables a
/// ClickHouse-enabled install never writes span/metric rows into (`spans`
/// and `metrics` are ClickHouse-native; see `store_spans`/`store_metrics`).
/// Quota enforcement was therefore silently inert for every CH-backed
/// project regardless of real ingested volume.
///
/// This test proves the fix against a REAL ClickHouse testcontainer: insert
/// real span rows via `store_spans` (the production ingest path, not a
/// synthetic byte count), and assert `get_storage_quota`/`check_quota`
/// actually track that ClickHouse-native volume.
#[tokio::test]
async fn test_storage_quota_tracks_real_clickhouse_span_volume() {
    let project_id = 777;

    // 4 get_storage_quota/check_quota calls below each consume one queued
    // mock logs-share response (see setup_with_quota): the empty-project
    // check, the post-ingest get_storage_quota, check_quota's internal
    // get_storage_quota, and the unrelated-project check.
    let Some((storage, _container)) = setup_with_quota(300 * 1024, 0, 4).await else {
        return; // Docker unavailable — skip gracefully.
    };

    // ── Phase 1: before any data, with a quota configured, usage is zero. ──
    let empty_quota = storage
        .get_storage_quota(project_id)
        .await
        .expect("get_storage_quota on empty project");
    assert_eq!(
        empty_quota.total_bytes, 0,
        "no spans/metrics ingested yet for this project"
    );

    // ── Phase 2: insert real span volume, then a tiny limit must trip. ──
    // Each span carries ~4KB of high-entropy (pseudo-random) attributes (20
    // keys x 200 bytes) -- unlike a repeated filler string, this survives
    // ZSTD compression well enough that ~500 of them push real ClickHouse
    // part bytes comfortably past the 300KB test limit below.
    // `logs_bytes_per_call` is mocked to 0 (see `setup_with_quota`) so every
    // byte this test observes comes from the ClickHouse-native
    // spans/metrics accounting under test, not the inner Postgres delegate.
    let spans: Vec<SpanRecord> = (0..500u32)
        .map(|i| quota_test_span(project_id, i))
        .collect();
    let stored = storage
        .store_spans(spans)
        .await
        .expect("store_spans should succeed");
    assert_eq!(stored, 500);

    let quota = storage
        .get_storage_quota(project_id)
        .await
        .expect("get_storage_quota after real ingest");
    assert!(
        quota.total_bytes > 300 * 1024,
        "expected ClickHouse-native total_bytes to exceed the 300KB test limit after \
         inserting ~500 spans with ~4KB of high-entropy attributes each (got {} bytes) -- \
         this is exactly the regression this fix protects against: a plain delegation to \
         the inner TimescaleDbStorage would report ~0 bytes here, since the \
         ClickHouse-backed Postgres otel_spans table never receives these rows",
        quota.total_bytes
    );
    assert!(
        quota.usage_pct >= 100.0,
        "usage_pct should have crossed 100% of the 300KB limit, got {}",
        quota.usage_pct
    );

    let exceeded = storage
        .check_quota(project_id)
        .await
        .expect("check_quota after real ingest");
    assert!(
        exceeded,
        "check_quota must trip once real ClickHouse-ingested span volume exceeds the \
         configured limit"
    );

    // A different, unrelated project sees none of this volume.
    let other_quota = storage
        .get_storage_quota(999_999)
        .await
        .expect("get_storage_quota for unrelated project");
    assert_eq!(
        other_quota.total_bytes, 0,
        "an unrelated project must not see this project's ClickHouse-ingested bytes"
    );
}

// ── observability_retention on ClickHouse ────────────────────────────────

#[derive(::clickhouse::Row, serde::Deserialize, Debug, PartialEq)]
struct RetentionRow {
    project_id: i32,
    retention_days: u16,
}

fn retention_settings(spans: u32, metrics: u32) -> temps_core::ObservabilityRetentionSettings {
    temps_core::ObservabilityRetentionSettings {
        otel_spans_days: spans,
        otel_metrics_days: metrics,
        ..Default::default()
    }
}

/// Same as [`setup`], with a settings-driven resolver the test can update.
async fn setup_with_settings_resolver(
    settings: &temps_core::ObservabilityRetentionSettings,
) -> Option<(
    ClickHouseOtelStorage,
    Arc<temps_core::SettingsRetentionResolver>,
    Box<dyn std::any::Any + Send>,
)> {
    let (config, container) = start_ch_container().await?;
    let mock_db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
    let inner = Arc::new(TimescaleDbStorage::new(Arc::new(mock_db), None));
    let resolver = Arc::new(temps_core::SettingsRetentionResolver::from_settings(
        settings,
    ));
    let storage = ClickHouseOtelStorage::new(
        config,
        inner,
        Arc::new(temps_core::RetentionResolverSlot::with_default(
            resolver.clone(),
        )),
        None,
    );
    Some((storage, resolver, container))
}

fn gauge_at(project_id: i32, at: chrono::DateTime<Utc>) -> MetricPoint {
    let mut p = gauge_point();
    p.project_id = project_id;
    p.timestamp = at;
    p
}

/// Regression: `otel_metrics_days` / `otel_spans_days` only drove the
/// TimescaleDB policies. ClickHouse rows were always stamped with 90 days
/// (spans) and the metrics table had a fixed 90-day TTL.
#[tokio::test]
async fn rows_are_stamped_from_observability_retention() {
    let Some((storage, resolver, _container)) =
        setup_with_settings_resolver(&retention_settings(7, 14)).await
    else {
        return; // Docker unavailable — skip gracefully.
    };

    storage
        .store_metrics(vec![gauge_at(401, Utc::now())])
        .await
        .expect("store_metrics");
    storage
        .store_spans(vec![quota_test_span(401, 1)])
        .await
        .expect("store_spans");

    // A settings change applies to rows ingested afterwards, including a
    // window above the old fixed 90 days.
    resolver.apply(&retention_settings(365, 400));
    storage
        .store_metrics(vec![gauge_at(402, Utc::now())])
        .await
        .expect("store_metrics");
    storage
        .store_spans(vec![quota_test_span(402, 2)])
        .await
        .expect("store_spans");

    let ch = storage.ch_client();
    let metrics = ch
        .query("SELECT project_id, retention_days FROM metrics WHERE project_id IN (401, 402) ORDER BY project_id")
        .fetch_all::<RetentionRow>()
        .await
        .expect("read metric retention_days");
    assert_eq!(
        metrics,
        vec![
            RetentionRow {
                project_id: 401,
                retention_days: 14
            },
            RetentionRow {
                project_id: 402,
                retention_days: 400
            },
        ]
    );

    let spans = ch
        .query("SELECT project_id, retention_days FROM spans WHERE project_id IN (401, 402) ORDER BY project_id")
        .fetch_all::<RetentionRow>()
        .await
        .expect("read span retention_days");
    assert_eq!(
        spans,
        vec![
            RetentionRow {
                project_id: 401,
                retention_days: 7
            },
            RetentionRow {
                project_id: 402,
                retention_days: 365
            },
        ]
    );
}

/// The metrics TTL must read the per-row column: a 10-day-old point expires
/// under a 5-day window and survives under a 30-day one.
#[tokio::test]
async fn metrics_ttl_follows_the_stamped_retention() {
    let Some((storage, resolver, _container)) =
        setup_with_settings_resolver(&retention_settings(90, 5)).await
    else {
        return; // Docker unavailable — skip gracefully.
    };

    let ten_days_ago = Utc::now() - Duration::days(10);
    storage
        .store_metrics(vec![gauge_at(501, ten_days_ago)])
        .await
        .expect("store_metrics");
    resolver.apply(&retention_settings(90, 30));
    storage
        .store_metrics(vec![gauge_at(502, ten_days_ago)])
        .await
        .expect("store_metrics");

    let ch = storage.ch_client();
    // Force a merge, which applies TTL deletes.
    ch.query("OPTIMIZE TABLE metrics FINAL")
        .execute()
        .await
        .expect("optimize metrics");

    let remaining = ch
        .query("SELECT project_id, retention_days FROM metrics WHERE project_id IN (501, 502) ORDER BY project_id")
        .fetch_all::<RetentionRow>()
        .await
        .expect("read metrics");
    assert_eq!(
        remaining,
        vec![RetentionRow {
            project_id: 502,
            retention_days: 30
        }],
        "the 5-day row must have expired and the 30-day row must remain"
    );
}

/// One cumulative snapshot of a latency histogram series that started at
/// `start`, with bounds (0,10] (10,100] (100,500] (500,+Inf).
fn ch_cumulative_snapshot(
    project_id: i32,
    start: chrono::DateTime<Utc>,
    at: chrono::DateTime<Utc>,
    counts: [u64; 4],
    attributes: &[(&str, &str)],
) -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        project_id,
        Some(9),
        ResourceInfo {
            service_name: "api".into(),
            service_version: Some("1.0.0".into()),
            deployment_environment: Some("production".into()),
            attributes: BTreeMap::new(),
        },
        "http.server.duration".into(),
        MetricType::Histogram,
        "ms".into(),
        at,
        attributes
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    );
    let count: u64 = counts.iter().sum();
    let sum = counts[0] as f64 * 5.0 + counts[1] as f64 * 50.0 + counts[2] as f64 * 300.0;
    p.start_time = Some(start);
    p.temporality = Some(AggregationTemporality::Cumulative);
    p.histogram_count = Some(count);
    p.histogram_sum = Some(sum);
    p.histogram_min = Some(1.0);
    p.histogram_max = Some(450.0);
    p.histogram_bounds = Some(vec![10.0, 100.0, 500.0]);
    p.histogram_bucket_counts = Some(counts.to_vec());
    p.value = Some(sum / count as f64);
    p
}

/// DELTA histogram points with different bucket layouts in one bucket are
/// all counted, on the bounds they share; a histogram without bounds is read
/// as a histogram; and a limited query reads every layout of the buckets it
/// returns (see the TimescaleDB twin of this test).
#[tokio::test]
async fn query_metrics_delta_histograms_with_different_bounds_are_all_counted() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let t0 = ch_window_origin();
    let point = |minute: i64, bounds: Vec<f64>, counts: Vec<u64>, sum: f64| {
        let mut p = ch_cumulative_snapshot(7010, t0, t0 + Duration::minutes(minute), [0; 4], &[]);
        p.temporality = Some(AggregationTemporality::Delta);
        p.histogram_count = Some(counts.iter().sum());
        p.histogram_sum = Some(sum);
        p.histogram_min = None;
        p.histogram_max = None;
        p.histogram_bounds = Some(bounds);
        p.histogram_bucket_counts = Some(counts);
        p.value = None;
        p
    };
    storage
        .store_metrics(vec![
            point(1, vec![10.0, 100.0], vec![3, 0, 1], 200.0),
            point(2, vec![10.0, 50.0, 100.0], vec![2, 1, 1, 0], 150.0),
            point(6, Vec::new(), vec![4], 40.0),
        ])
        .await
        .expect("store");

    let query = MetricQuery {
        project_id: 7010,
        metric_name: Some("http.server.duration".into()),
        start_time: Some(t0),
        end_time: Some(t0 + Duration::minutes(10)),
        bucket_interval: Some("5 minutes".into()),
        aggregation: MetricAggregation::Count,
        ..Default::default()
    };
    let buckets = storage
        .query_metrics(query.clone())
        .await
        .expect("count query");
    assert_eq!(buckets.len(), 2, "{buckets:?}");
    let first = &buckets[0];
    assert_eq!((first.count, first.value), (8, 8.0));
    let summary = first
        .histogram_summary
        .as_ref()
        .expect("a histogram window");
    assert_eq!(summary.sum, 350.0);
    assert_eq!(summary.bounds, vec![10.0, 100.0]);
    assert_eq!(summary.bucket_counts, vec![5, 2, 1]);
    assert_eq!((summary.min, summary.max), (None, None));
    let no_bounds = buckets[1]
        .histogram_summary
        .as_ref()
        .expect("a histogram window");
    assert_eq!(buckets[1].count, 4);
    assert_eq!(
        (no_bounds.bounds.clone(), no_bounds.bucket_counts.clone()),
        (Vec::<f64>::new(), vec![4])
    );

    let limited = storage
        .query_metrics(MetricQuery {
            limit: Some(1),
            ..query
        })
        .await
        .expect("limited count query");
    assert_eq!(limited.len(), 1, "{limited:?}");
    assert_eq!(limited[0].count, 8);
}

/// A DELTA histogram without a sum reports a mean inside its buckets, a
/// pre-start snapshot is the baseline of the start bucket, and the row limit
/// keeps one group whole across temporalities (see the TimescaleDB twins).
#[tokio::test]
async fn query_metrics_missing_sums_pre_start_baselines_and_limited_groups() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let t0 = ch_window_origin();
    let started = t0 - Duration::hours(1);
    let query = |project_id: i32, from: i64, to: i64, aggregation| MetricQuery {
        project_id,
        metric_name: Some("http.server.duration".into()),
        start_time: Some(t0 + Duration::minutes(from)),
        end_time: Some(t0 + Duration::minutes(to)),
        bucket_interval: Some("5 minutes".into()),
        aggregation,
        ..Default::default()
    };

    // Missing delta sum: two observations in (-20, -10], mean -15.
    let mut no_sum = ch_cumulative_snapshot(7011, t0, t0 + Duration::minutes(1), [0; 4], &[]);
    no_sum.temporality = Some(AggregationTemporality::Delta);
    no_sum.histogram_count = Some(2);
    no_sum.histogram_sum = None;
    no_sum.histogram_min = None;
    no_sum.histogram_max = None;
    no_sum.histogram_bounds = Some(vec![-20.0, -10.0]);
    no_sum.histogram_bucket_counts = Some(vec![0, 2, 0]);
    no_sum.value = None;
    storage.store_metrics(vec![no_sum]).await.expect("store");
    let b = storage
        .query_metrics(query(7011, 0, 5, MetricAggregation::Avg))
        .await
        .expect("avg query");
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!((b[0].count, b[0].avg_value), (2, -15.0));

    // Pre-start baseline: 90 at 4, 100 at 6, 110 at 9; query from 7.
    let snap = |minutes: i64, fast: u64| {
        ch_cumulative_snapshot(
            7012,
            started,
            t0 + Duration::minutes(minutes),
            [fast, 0, 0, 0],
            &[],
        )
    };
    storage
        .store_metrics(vec![snap(4, 90), snap(6, 100), snap(9, 110)])
        .await
        .expect("store");
    let got: Vec<_> = storage
        .query_metrics(query(7012, 7, 15, MetricAggregation::Count))
        .await
        .expect("count query")
        .into_iter()
        .map(|b| (b.bucket, b.count))
        .collect();
    assert_eq!(got, vec![(t0 + Duration::minutes(5), 10)]);

    // Limited groups: "" (no label) and "z", each with both temporalities.
    let mut points = Vec::new();
    for attrs in [&[][..], &[("tenant", "z")][..]] {
        let mut delta =
            ch_cumulative_snapshot(7013, t0, t0 + Duration::minutes(1), [5, 0, 0, 0], attrs);
        delta.temporality = Some(AggregationTemporality::Delta);
        points.push(delta);
        points.push(ch_cumulative_snapshot(
            7013,
            started,
            t0 - Duration::minutes(1),
            [10, 0, 0, 0],
            attrs,
        ));
        points.push(ch_cumulative_snapshot(
            7013,
            started,
            t0 + Duration::minutes(2),
            [17, 0, 0, 0],
            attrs,
        ));
    }
    storage.store_metrics(points).await.expect("store");
    let limited = storage
        .query_metrics(MetricQuery {
            group_by: vec!["tenant".into()],
            limit: Some(1),
            ..query(7013, 0, 5, MetricAggregation::Count)
        })
        .await
        .expect("limited query");
    assert_eq!(limited.len(), 1, "{limited:?}");
    // `[""]` orders first; 5 delta + 7 cumulative.
    assert_eq!(
        limited[0].series_key,
        Some(vec![("tenant".to_string(), String::new())])
    );
    assert_eq!(limited[0].count, 12);
}

/// A gauge row and a histogram window with the same bucket and group (a
/// query without `metric_name`) are both returned (see the TimescaleDB twin).
#[tokio::test]
async fn query_metrics_returns_a_gauge_and_a_histogram_sharing_a_bucket() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let t0 = ch_window_origin();
    let gauge = gauge_at(7014, t0 + Duration::minutes(1));
    let mut histogram =
        ch_cumulative_snapshot(7014, t0, t0 + Duration::minutes(2), [3, 0, 0, 0], &[]);
    histogram.temporality = Some(AggregationTemporality::Delta);
    histogram.metric_name = "app.job.duration".into();
    storage
        .store_metrics(vec![gauge, histogram])
        .await
        .expect("store");
    let buckets = storage
        .query_metrics(MetricQuery {
            project_id: 7014,
            start_time: Some(t0),
            end_time: Some(t0 + Duration::minutes(5)),
            bucket_interval: Some("5 minutes".into()),
            aggregation: MetricAggregation::Count,
            ..Default::default()
        })
        .await
        .expect("count query");
    let got: Vec<_> = buckets
        .iter()
        .map(|b| (b.bucket, b.count, b.histogram_summary.is_some()))
        .collect();
    assert_eq!(got, vec![(t0, 1, false), (t0, 3, true)]);
}

/// Distribution samples stored one per point (no bounds, one observation,
/// `value` = the sample, as Sentry metrics are) stay scalar rows (see the
/// TimescaleDB twin).
#[tokio::test]
async fn query_metrics_keeps_single_sample_points_without_bounds_scalar() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let t0 = ch_window_origin();
    let points = [1.0, 3.0, 5.0, 7.0, 9.0]
        .into_iter()
        .enumerate()
        .map(|(i, sample)| {
            let mut p = ch_cumulative_snapshot(
                7016,
                t0,
                t0 + Duration::minutes(i as i64),
                [1, 0, 0, 0],
                &[],
            );
            p.temporality = Some(AggregationTemporality::Delta);
            p.metric_name = "app.request.size".into();
            p.value = Some(sample);
            p.histogram_count = Some(1);
            p.histogram_sum = Some(sample);
            p.histogram_min = Some(sample);
            p.histogram_max = Some(sample);
            p.histogram_bounds = Some(Vec::new());
            p.histogram_bucket_counts = Some(vec![1]);
            p
        })
        .collect();
    storage.store_metrics(points).await.expect("store");
    let query = |aggregation| MetricQuery {
        project_id: 7016,
        metric_name: Some("app.request.size".into()),
        start_time: Some(t0),
        end_time: Some(t0 + Duration::minutes(5)),
        bucket_interval: Some("5 minutes".into()),
        aggregation,
        ..Default::default()
    };
    for (aggregation, expected) in [
        (MetricAggregation::Count, 5.0),
        (MetricAggregation::Sum, 25.0),
        (MetricAggregation::Avg, 5.0),
    ] {
        let buckets = storage
            .query_metrics(query(aggregation))
            .await
            .expect("query");
        assert_eq!(buckets.len(), 1, "{buckets:?}");
        assert!(buckets[0].histogram_summary.is_none(), "{buckets:?}");
        assert_eq!(buckets[0].value, expected, "{buckets:?}");
    }
}

/// The row limit counts (bucket, group) keys in one group order: scalar
/// groups come back in order, and a key with both a scalar row and a
/// histogram window keeps both (see the TimescaleDB twin).
#[tokio::test]
async fn query_metrics_limit_counts_keys_in_one_group_order() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let t0 = ch_window_origin();
    let mut points = Vec::new();
    for t in ["z", "a"] {
        let mut gauge = gauge_at(7015, t0 + Duration::minutes(1));
        gauge.attributes = BTreeMap::from([("tenant".to_string(), t.to_string())]);
        points.push(gauge);
    }
    let mut histogram = ch_cumulative_snapshot(
        7015,
        t0,
        t0 + Duration::minutes(2),
        [3, 0, 0, 0],
        &[("tenant", "a")],
    );
    histogram.temporality = Some(AggregationTemporality::Delta);
    histogram.metric_name = "app.job.duration".into();
    points.push(histogram);
    storage.store_metrics(points).await.expect("store");
    let got: Vec<_> = storage
        .query_metrics(MetricQuery {
            project_id: 7015,
            start_time: Some(t0),
            end_time: Some(t0 + Duration::minutes(5)),
            bucket_interval: Some("5 minutes".into()),
            aggregation: MetricAggregation::Count,
            group_by: vec!["tenant".into()],
            limit: Some(1),
            ..Default::default()
        })
        .await
        .expect("limited query")
        .into_iter()
        .map(|b| (b.series_key, b.count, b.histogram_summary.is_some()))
        .collect();
    let a = Some(vec![("tenant".to_string(), "a".to_string())]);
    assert_eq!(got, vec![(a.clone(), 1, false), (a, 3, true)]);
}

/// A five-minute-aligned instant two hours back.
fn ch_window_origin() -> chrono::DateTime<Utc> {
    use chrono::{DurationRound, TimeDelta};
    Utc::now()
        .duration_trunc(TimeDelta::minutes(5))
        .expect("truncating now to five minutes")
        - Duration::hours(2)
}

/// The p95 of a 5-minute bucket of a CUMULATIVE histogram comes from the
/// observations made in that bucket, not the series' lifetime distribution
/// (see the TimescaleDB twin of this test).
#[tokio::test]
async fn query_metrics_cumulative_histogram_p95_is_per_window() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let t0 = ch_window_origin();
    let started = t0 - Duration::hours(1);
    let snap = |minutes: i64, counts: [u64; 4]| {
        ch_cumulative_snapshot(7007, started, t0 + Duration::minutes(minutes), counts, &[])
    };
    storage
        .store_metrics(vec![
            snap(-1, [1000, 0, 0, 0]),
            snap(4, [1100, 0, 0, 0]),
            snap(9, [1100, 0, 100, 0]),
            snap(14, [1100, 100, 100, 0]),
        ])
        .await
        .expect("store");

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id: 7007,
            metric_name: Some("http.server.duration".into()),
            start_time: Some(t0),
            end_time: Some(t0 + Duration::minutes(15)),
            bucket_interval: Some("5 minutes".into()),
            aggregation: MetricAggregation::Quantile(0.95),
            ..Default::default()
        })
        .await
        .expect("p95 query");
    let got: Vec<(chrono::DateTime<Utc>, f64, i64)> = buckets
        .iter()
        .map(|b| (b.bucket, b.value, b.count))
        .collect();
    let want = [
        (t0, 9.5),
        (t0 + Duration::minutes(5), 480.0),
        (t0 + Duration::minutes(10), 95.5),
    ];
    assert_eq!(got.len(), 3, "{got:?}");
    for ((bucket, p95, count), (want_bucket, want_p95)) in got.iter().zip(want) {
        assert_eq!(*bucket, want_bucket);
        assert!(
            (p95 - want_p95).abs() < 0.01,
            "{bucket}: {p95} != {want_p95} ({got:?})"
        );
        assert_eq!(*count, 100);
    }
}

/// Valid OpenTelemetry instrument names may contain `/`; ClickHouse stores
/// them like any other name, and `list_metric_names` lists them.
#[tokio::test]
async fn store_metrics_keeps_instrument_names_with_a_slash() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let mut counter = MetricPoint::skeleton(
        7008,
        Some(9),
        ResourceInfo {
            service_name: "api".into(),
            service_version: None,
            deployment_environment: None,
            attributes: BTreeMap::new(),
        },
        "app/auth.failures".into(),
        MetricType::Sum,
        "1".into(),
        Utc::now(),
        BTreeMap::new(),
    );
    counter.temporality = Some(AggregationTemporality::Cumulative);
    counter.is_monotonic = Some(true);
    counter.value = Some(4.0);

    assert_eq!(
        storage.store_metrics(vec![counter]).await.expect("store"),
        1
    );
    assert_eq!(
        storage.list_metric_names(7008).await.expect("names"),
        vec!["app/auth.failures".to_string()]
    );
}

/// `http.method` and `http.request.method` are one label under two
/// semantic-convention versions: grouping or filtering by either sees both.
#[tokio::test]
async fn query_metrics_resolves_http_semconv_renames() {
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let now = Utc::now() - Duration::seconds(30);
    let point = |attrs: &[(&str, &str)], value: f64| {
        let mut p = MetricPoint::skeleton(
            7009,
            Some(9),
            ResourceInfo {
                service_name: "api".into(),
                service_version: None,
                deployment_environment: None,
                attributes: BTreeMap::new(),
            },
            "http.server.requests".into(),
            MetricType::Gauge,
            "1".into(),
            now,
            attrs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        );
        p.value = Some(value);
        p
    };
    storage
        .store_metrics(vec![
            point(&[("http.method", "GET"), ("http.status_code", "200")], 1.0),
            point(
                &[
                    ("http.request.method", "GET"),
                    ("http.response.status_code", "200"),
                ],
                3.0,
            ),
            point(
                &[
                    ("http.request.method", "POST"),
                    ("http.response.status_code", "500"),
                ],
                5.0,
            ),
        ])
        .await
        .expect("store");
    let base = MetricQuery {
        project_id: 7009,
        metric_name: Some("http.server.requests".into()),
        bucket_interval: Some("1 hour".into()),
        aggregation: MetricAggregation::Sum,
        ..Default::default()
    };
    for key in ["http.method", "http.request.method"] {
        let mut series: Vec<(String, f64)> = storage
            .query_metrics(MetricQuery {
                group_by: vec![key.into()],
                ..base.clone()
            })
            .await
            .expect("grouped query")
            .into_iter()
            .map(|b| (b.series_key.expect("series key")[0].1.clone(), b.value))
            .collect();
        series.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            series,
            vec![("GET".to_string(), 4.0), ("POST".to_string(), 5.0)],
            "{key}"
        );
    }
    for key in ["http.status_code", "http.response.status_code"] {
        let buckets = storage
            .query_metrics(MetricQuery {
                label_filters: vec![(key.into(), "200".into())],
                ..base.clone()
            })
            .await
            .expect("filtered query");
        assert_eq!(buckets.len(), 1, "{key}");
        assert_eq!(buckets[0].value, 4.0, "{key}");
    }
}

// ── logs ─────────────────────────────────────────────────────────────────

fn log_at(project_id: i32, at: chrono::DateTime<Utc>, body: String) -> LogRecord {
    LogRecord {
        ingest_identity: None,
        project_id: Some(project_id),
        deployment_id: None,
        workload: None,
        resource: ResourceInfo {
            service_name: "synthetic-api".into(),
            ..Default::default()
        },
        timestamp: at,
        observed_timestamp: at,
        severity: LogSeverity::Info,
        severity_text: "INFO".into(),
        body,
        trace_id: None,
        span_id: None,
        attributes: BTreeMap::new(),
        attribute_types: BTreeMap::new(),
    }
}

fn logs_of(project_id: i32) -> LogQuery {
    LogQuery {
        project_id,
        ..Default::default()
    }
}

/// `otel_logs_days` is stamped on each row, and the table's TTL reads it.
#[tokio::test]
async fn logs_expire_after_the_retention_they_were_stored_with() {
    let days = |logs| temps_core::ObservabilityRetentionSettings {
        otel_logs_days: logs,
        ..Default::default()
    };
    let Some((storage, resolver, _container)) = setup_with_settings_resolver(&days(5)).await else {
        return; // Docker unavailable — skip gracefully.
    };
    let ten_days_ago = Utc::now() - Duration::days(10);
    storage
        .store_logs(vec![log_at(601, ten_days_ago, "short".into())])
        .await
        .expect("store_logs");
    resolver.apply(&days(30));
    storage
        .store_logs(vec![log_at(602, ten_days_ago, "long".into())])
        .await
        .expect("store_logs");

    storage
        .ch_client()
        .query("OPTIMIZE TABLE log_events FINAL")
        .execute()
        .await
        .expect("merge applies the TTL");
    let rows = storage
        .ch_client()
        .query("SELECT project_id, retention_days FROM log_events ORDER BY project_id")
        .fetch_all::<RetentionRow>()
        .await
        .expect("read log retention_days");
    assert_eq!(
        rows,
        [RetentionRow {
            project_id: 602,
            retention_days: 30
        }]
    );
}

/// PostgreSQL is asked once whether it holds old logs, and never again when
/// it holds none: the mock has one answer, and a second question is an error.
#[tokio::test]
async fn logs_are_read_without_postgres_once_it_holds_none() {
    let Some((config, _container)) = start_ch_container().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let mock_db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<BTreeMap<&str, sea_orm::Value>>::new()])
        .into_connection();
    let storage = ClickHouseOtelStorage::new(
        config,
        Arc::new(TimescaleDbStorage::new(Arc::new(mock_db), None)),
        Arc::new(temps_core::FixedRetentionResolver),
        None,
    );
    let batch = (0..3)
        .map(|n| log_at(1, Utc::now(), format!("log {n}")))
        .collect();
    storage.store_logs(batch).await.expect("store_logs");
    for _ in 0..3 {
        assert_eq!(storage.query_logs(logs_of(1)).await.unwrap().len(), 3);
        assert_eq!(storage.count_logs(logs_of(1)).await.unwrap(), 3);
        let deeper = LogQuery {
            offset: Some(2),
            ..logs_of(1)
        };
        assert_eq!(storage.query_logs(deeper).await.unwrap().len(), 1);
    }
}

#[derive(::clickhouse::Row, serde::Deserialize)]
struct ReadRow {
    read_rows: u64,
}

/// A page and a text search read a small part of a large table.
#[tokio::test]
async fn a_log_page_reads_a_small_part_of_the_table() {
    const ROWS: u64 = 1_000_000;
    let Some((storage, _container)) = setup().await else {
        return; // Docker unavailable — skip gracefully.
    };
    let ch = storage.ch_client();
    ch.query(
        "INSERT INTO log_events (project_id, service_name, timestamp, observed_timestamp, \
             severity, severity_text, body, record_id, batch_index, _version, retention_days) \
         SELECT 1 + number % 2, 'synthetic-api', \
             now64(6) - toIntervalMillisecond(number) AS at, at, 'INFO', 'INFO', \
             concat('request ', hex(sipHash64(number)), \
                    if(number = 700001, ' needle in the haystack', '')), \
             number, 0, 1, 90 \
         FROM numbers(1000000)",
    )
    .execute()
    .await
    .expect("fill log_events");

    let page = storage.query_logs(logs_of(2)).await.unwrap();
    assert_eq!(page.len(), 100);
    let search = LogQuery {
        search: Some("Needle in the haystack".into()),
        ..logs_of(2)
    };
    assert_eq!(storage.query_logs(search).await.unwrap().len(), 1);

    ch.query("SYSTEM FLUSH LOGS").execute().await.unwrap();
    let read = ch
        .query(
            "SELECT read_rows FROM system.query_log \
             WHERE type = 'QueryFinish' AND query_kind = 'Select' \
               AND has(tables, concat(currentDatabase(), '.log_events')) \
             ORDER BY event_time_microseconds",
        )
        .fetch_all::<ReadRow>()
        .await
        .expect("read query_log");
    let read: Vec<u64> = read.iter().map(|row| row.read_rows).collect();
    assert_eq!(read.len(), 2);
    assert!(read[0] < ROWS / 10, "a page read {} rows", read[0]);
    assert!(read[1] < ROWS / 5, "a search read {} rows", read[1]);
}
