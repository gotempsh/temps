// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The release list when spans, metrics and logs are stored in ClickHouse,
//! against a real ClickHouse and a real TimescaleDB.

use super::*;
use sea_orm::{ActiveModelTrait, Set};
use std::collections::BTreeMap;
use temps_entities::projects;
use temps_otel::storage::clickhouse::{migrations, ClickHouseOtelConfig, ClickHouseOtelStorage};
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
    _container: Box<dyn std::any::Any + Send>,
}

impl Stores {
    async fn start() -> Option<Self> {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            eprintln!("Skipping: Docker-backed TestDatabase unavailable");
            return None;
        };
        let (config, container) = clickhouse().await?;
        let postgres = Arc::new(TimescaleDbStorage::new(test_db.connection_arc(), None));
        let clickhouse = Arc::new(ClickHouseOtelStorage::new(
            config,
            postgres.clone(),
            Arc::new(temps_core::FixedRetentionResolver),
            None,
        ));
        Some(Self {
            test_db,
            postgres,
            clickhouse,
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

#[tokio::test]
async fn one_release_adds_up_across_old_and_new_stores_without_counting_copies() {
    let Some(stores) = Stores::start().await else {
        return;
    };
    let db = stores.test_db.connection_arc();
    let project_id = project(db.as_ref()).await;
    // From before ClickHouse was turned on: two logs, which only PostgreSQL
    // has, and a span that the backfill copied to ClickHouse.
    stores
        .postgres
        .store_logs(vec![
            log(project_id, "v1", Duration::days(2)),
            log(project_id, "v1", Duration::days(1)),
        ])
        .await
        .unwrap();
    let copied = span(project_id, "v1", 1);
    stores
        .postgres
        .store_spans(vec![copied.clone()])
        .await
        .unwrap();
    stores.clickhouse.store_spans(vec![copied]).await.unwrap();
    stores
        .clickhouse
        .store_logs(vec![log(project_id, "v1", Duration::zero())])
        .await
        .unwrap();

    let page = stores
        .releases()
        .list(project_id, None, 7, 1, 20)
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    let release = &page.items[0];
    assert_eq!((release.logs, release.spans), (3, 1));
    assert!(release.first_seen < Utc::now() - Duration::hours(47));
    assert!(release.last_seen > Utc::now() - Duration::hours(1));
}
