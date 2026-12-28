// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The release list when spans, metrics and logs are stored in ClickHouse,
//! against a real ClickHouse and a real TimescaleDB.

use super::*;
use sea_orm::{ActiveModelTrait, Set};
use std::collections::BTreeMap;
use temps_entities::projects;
use temps_otel::storage::clickhouse::{
    migrations, ChSpanRow, ClickHouseOtelConfig, ClickHouseOtelStorage,
};
use temps_otel::storage::timescaledb::TimescaleDbStorage;
use temps_otel::storage::OtelStorage;
use temps_otel::types::{
    LogRecord, LogSeverity, MetricPoint, MetricType, ResourceInfo, SpanKind, SpanRecord,
    SpanStatusCode,
};

const DATABASE: &str = "temps_release_test";

/// A real ClickHouse with the OTel schema, or `None` without Docker.
async fn clickhouse() -> Option<(ClickHouseOtelConfig, Box<dyn std::any::Any + Send>)> {
    use temps_test_containers::TestContainerExt;
    use testcontainers::{
        core::{wait::HttpWaitStrategy, ContainerPort, WaitFor},
        runners::AsyncRunner,
        GenericImage, ImageExt,
    };
    let container = match GenericImage::new("clickhouse/clickhouse-server", "26.2.5")
        .with_exposed_port(ContainerPort::Tcp(8123))
        .with_wait_for(WaitFor::http(
            HttpWaitStrategy::new("/ping")
                .with_port(ContainerPort::Tcp(8123))
                .with_expected_status_code(200u16),
        ))
        .with_env_var("CLICKHOUSE_DB", DATABASE)
        .with_env_var("CLICKHOUSE_PASSWORD", "test")
        .with_startup_timeout(std::time::Duration::from_secs(120))
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            let error = error.to_string();
            assert!(
                temps_test_utils::is_container_runtime_unavailable(&error),
                "ClickHouse did not start: {error}"
            );
            eprintln!("Skipping ClickHouse release test: no Docker ({error})");
            return None;
        }
    };
    let port = container.get_host_port_ipv4(8123).await.unwrap();
    let config = ClickHouseOtelConfig::new(
        format!("http://127.0.0.1:{port}"),
        DATABASE,
        "default",
        "test",
    );
    migrations::apply_migrations(&config.client(), DATABASE)
        .await
        .expect("ClickHouse migrations apply");
    Some((config, Box::new(container)))
}

async fn project(db: &DatabaseConnection) -> i32 {
    projects::ActiveModel {
        name: Set("Synthetic release project".into()),
        slug: Set(format!("synthetic-release-{}", uuid::Uuid::new_v4())),
        repo_name: Set("synthetic".into()),
        repo_owner: Set("synthetic".into()),
        directory: Set("/synthetic".into()),
        main_branch: Set("main".into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

fn resource(release: &str) -> ResourceInfo {
    ResourceInfo {
        service_name: "synthetic-api".into(),
        service_version: Some(release.into()),
        ..Default::default()
    }
}

fn span(project_id: i32, release: &str, n: u32) -> SpanRecord {
    let now = Utc::now();
    SpanRecord {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: resource(release),
        trace_id: format!("{n:032x}"),
        span_id: format!("{n:016x}"),
        parent_span_id: None,
        name: "GET /".into(),
        kind: SpanKind::Server,
        start_time: now,
        end_time: now,
        duration_ms: 1.0,
        status_code: SpanStatusCode::Ok,
        status_message: String::new(),
        attributes: BTreeMap::new(),
        events: vec![],
    }
}

fn metric(project_id: i32, release: &str) -> MetricPoint {
    MetricPoint {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: resource(release),
        metric_name: "synthetic.requests".into(),
        metric_type: MetricType::Sum,
        unit: "1".into(),
        description: None,
        timestamp: Utc::now(),
        start_time: None,
        temporality: None,
        is_monotonic: None,
        flags: 0,
        value: Some(1.0),
        histogram_count: None,
        histogram_sum: None,
        histogram_min: None,
        histogram_max: None,
        histogram_bounds: None,
        histogram_bucket_counts: None,
        exp_scale: None,
        exp_zero_count: None,
        exp_zero_threshold: None,
        exp_positive_offset: None,
        exp_positive_counts: None,
        exp_negative_offset: None,
        exp_negative_counts: None,
        summary_quantiles: None,
        exemplars: vec![],
        attributes: BTreeMap::new(),
    }
}

fn log(project_id: i32, release: &str, age: Duration) -> LogRecord {
    let timestamp = Utc::now() - age;
    LogRecord {
        ingest_identity: None,
        project_id: Some(project_id),
        deployment_id: None,
        workload: None,
        resource: resource(release),
        timestamp,
        observed_timestamp: timestamp,
        severity: LogSeverity::Info,
        severity_text: "INFO".into(),
        body: "synthetic".into(),
        trace_id: Some(format!("{project_id:032x}")),
        span_id: None,
        attributes: BTreeMap::new(),
        attribute_types: BTreeMap::new(),
    }
}

/// Both databases, or `None` without Docker.
struct Stores {
    test_db: temps_test_utils::TestDatabase,
    postgres: Arc<TimescaleDbStorage>,
    clickhouse: Arc<ClickHouseOtelStorage>,
    config: ClickHouseOtelConfig,
    _container: Box<dyn std::any::Any + Send>,
}

impl Stores {
    async fn start() -> Option<Self> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                let error = format!("{error:#}");
                assert!(
                    temps_test_utils::is_container_runtime_unavailable(&error),
                    "TimescaleDB did not start: {error}"
                );
                eprintln!("Skipping: no TimescaleDB for the test ({error})");
                return None;
            }
        };
        let (config, container) = clickhouse().await?;
        let postgres = Arc::new(TimescaleDbStorage::new(test_db.connection_arc(), None));
        let clickhouse = Arc::new(ClickHouseOtelStorage::new(
            config.clone(),
            postgres.clone(),
            Arc::new(temps_core::FixedRetentionResolver),
            None,
        ));
        Some(Self {
            test_db,
            postgres,
            clickhouse,
            config,
            _container: container,
        })
    }

    fn releases(&self) -> ReleaseService {
        let db = self.test_db.connection_arc();
        ReleaseService::new(db.clone(), telemetry_over(db, self.clickhouse.clone()))
    }
}

#[tokio::test]
async fn releases_seen_only_in_clickhouse_telemetry_are_listed() {
    let Some(stores) = Stores::start().await else {
        return;
    };
    let db = stores.test_db.connection_arc();
    let project_id = project(db.as_ref()).await;
    let neighbour = project(db.as_ref()).await;
    let clickhouse = &stores.clickhouse;
    clickhouse
        .store_spans(vec![span(project_id, "spans-only", 1)])
        .await
        .unwrap();
    clickhouse
        .store_metrics(vec![metric(project_id, "metrics-only")])
        .await
        .unwrap();
    clickhouse
        .store_logs(vec![
            log(project_id, "logs-only", Duration::zero()),
            log(neighbour, "someone-elses", Duration::zero()),
        ])
        .await
        .unwrap();

    let service = stores.releases();
    let page = service.list(project_id, None, 7, 1, 20).await.unwrap();
    let mut seen: Vec<_> = page
        .items
        .iter()
        .map(|r| (r.release.as_str(), r.spans, r.metric_points, r.logs))
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        [
            ("logs-only", 0, 0, 1),
            ("metrics-only", 0, 1, 0),
            ("spans-only", 1, 0, 0),
        ]
    );
    assert_eq!(page.total, 3);

    let of = |name: &str| page.items.iter().find(|r| r.release == name).unwrap();
    assert_eq!(
        of("spans-only").example_trace_id.as_deref(),
        Some("00000000000000000000000000000001")
    );
    assert_eq!(
        of("metrics-only").example_metric_name.as_deref(),
        Some("synthetic.requests")
    );
    assert!(of("logs-only").example_log_trace_id.is_some());

    // The other project sees its own release and nothing else.
    let other = service.list(neighbour, None, 7, 1, 20).await.unwrap();
    assert_eq!(other.total, 1);
    assert_eq!(other.items[0].release, "someone-elses");

    // The release filter and the page window reach ClickHouse's releases too.
    let one = service
        .list(project_id, Some("spans-only".into()), 7, 1, 20)
        .await
        .unwrap();
    assert_eq!((one.total, one.items.len()), (1, 1));
    let second = service.list(project_id, None, 7, 2, 2).await.unwrap();
    assert_eq!((second.total, second.items.len()), (3, 1));
}

/// As `temps backfill clickhouse --domain traces` writes it.
async fn backfill_span(config: &ClickHouseOtelConfig, span: &SpanRecord) {
    let mut row = ChSpanRow::from_span_with_facets(span, &[None; 20]);
    row._version = ChSpanRow::copied_version(row.start_time);
    let client = config.client();
    let mut insert = client.insert::<ChSpanRow>("spans").await.unwrap();
    insert.write(&row).await.unwrap();
    insert.end().await.unwrap();
}

#[tokio::test]
async fn one_release_adds_up_across_old_and_new_stores_without_counting_copies() {
    let Some(stores) = Stores::start().await else {
        return;
    };
    let db = stores.test_db.connection_arc();
    let project_id = project(db.as_ref()).await;
    let neighbour = project(db.as_ref()).await;
    let days_ago = |days: i64, mut span: SpanRecord| {
        span.start_time -= Duration::days(days);
        span.end_time = span.start_time;
        span
    };
    // From before ClickHouse was turned on, and only in PostgreSQL: two logs,
    // a metric point and a span, and a release nothing newer was sent for.
    stores
        .postgres
        .store_logs(vec![
            log(project_id, "v1", Duration::days(2)),
            log(project_id, "v1", Duration::days(1)),
        ])
        .await
        .unwrap();
    stores
        .postgres
        .store_metrics(vec![metric(project_id, "v1"), metric(neighbour, "v1")])
        .await
        .unwrap();
    // In both: a span the backfill copied. Another copy is all that is left
    // of a span that retention has already removed from PostgreSQL.
    let copied = days_ago(2, span(project_id, "v1", 1));
    stores
        .postgres
        .store_spans(vec![
            copied.clone(),
            days_ago(1, span(project_id, "v1", 2)),
            days_ago(1, span(project_id, "v0", 3)),
            days_ago(1, span(neighbour, "v1", 4)),
        ])
        .await
        .unwrap();
    backfill_span(&stores.config, &copied).await;
    backfill_span(&stores.config, &days_ago(5, span(project_id, "v1", 5))).await;
    // Since then: one of each, only in ClickHouse.
    let clickhouse = &stores.clickhouse;
    clickhouse
        .store_spans(vec![span(project_id, "v1", 6)])
        .await
        .unwrap();
    clickhouse
        .store_metrics(vec![metric(project_id, "v1")])
        .await
        .unwrap();
    clickhouse
        .store_logs(vec![log(project_id, "v1", Duration::zero())])
        .await
        .unwrap();

    let service = stores.releases();
    let counts = |page: &TelemetryReleasePage| -> Vec<_> {
        page.items
            .iter()
            .map(|r| (r.release.clone(), r.logs, r.spans, r.metric_points))
            .collect()
    };
    let page = service.list(project_id, None, 7, 1, 20).await.unwrap();
    assert_eq!(page.total, 2);
    assert_eq!(
        counts(&page),
        [("v1".to_string(), 3, 4, 2), ("v0".to_string(), 0, 1, 0)]
    );
    assert!(page.items[0].first_seen < Utc::now() - Duration::hours(119));
    assert!(page.items[0].last_seen > Utc::now() - Duration::hours(1));

    // Retention empties PostgreSQL: the copies are now the only ones and
    // count, and PostgreSQL is not read for these signals any more.
    for table in ["otel_spans", "otel_metrics"] {
        db.execute_unprepared(&format!("DELETE FROM {table}"))
            .await
            .unwrap();
    }
    let page = service.list(project_id, None, 7, 1, 20).await.unwrap();
    assert_eq!(counts(&page), [("v1".to_string(), 3, 3, 1)]);
    stores
        .postgres
        .store_metrics(vec![metric(project_id, "v1")])
        .await
        .unwrap();
    let page = service.list(project_id, None, 7, 1, 20).await.unwrap();
    assert_eq!(counts(&page), [("v1".to_string(), 3, 3, 1)]);
}

#[tokio::test]
async fn too_many_releases_are_refused_rather_than_cut_off() {
    let Some(stores) = Stores::start().await else {
        return;
    };
    let db = stores.test_db.connection_arc();
    let project_id = project(db.as_ref()).await;
    let add = |from: u32, count: u32| {
        stores
            .config
            .client()
            .query(&format!(
                "INSERT INTO spans (project_id, trace_id, span_id, service_name, \
                 service_version, start_time) SELECT {project_id}, toString(number), \
                 toString(number), 'synthetic-api', concat('r', toString(number)), now64(3) \
                 FROM numbers({from}, {count})"
            ))
            .execute()
    };
    add(0, 10_000).await.unwrap();
    let service = stores.releases();
    let page = service.list(project_id, None, 7, 1, 20).await.unwrap();
    assert_eq!((page.total, page.items.len()), (10_000, 20));

    add(10_000, 1).await.unwrap();
    match service.list(project_id, None, 7, 1, 20).await {
        Err(ErrorTrackingError::Validation(message)) => {
            assert!(message.contains("fewer days"), "{message}")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    // One release can still be looked up.
    let one = service
        .list(project_id, Some("r7".into()), 7, 1, 20)
        .await
        .unwrap();
    assert_eq!(one.total, 1);
}

/// The cause of a failed read names the store. A client is told what to do.
#[test]
fn an_unreadable_store_is_a_503_that_does_not_show_the_cause() {
    use axum::response::IntoResponse;
    let error = || ErrorTrackingError::ReleaseTelemetryUnavailable {
        project_id: 7,
        source: OtelError::Validation {
            message: "table synthetic_table on synthetic-host".into(),
        },
    };
    let problem = temps_core::problemdetails::Problem::from(error());
    let shown = format!("{:?}", problem.body);
    assert!(shown.contains("project 7"), "{shown}");
    assert!(!shown.contains("synthetic"), "{shown}");
    assert_eq!(problem.status_code.as_u16(), 503);
    assert_eq!(error().into_response().status().as_u16(), 503);
}
