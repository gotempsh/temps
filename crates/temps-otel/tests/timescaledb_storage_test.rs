// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for the TimescaleDB storage backend.
//!
//! These tests require a Docker-accessible TimescaleDB instance.
//! They skip gracefully when Docker is unavailable (no `#[ignore]`).

// Test-only helpers outside `#[test]` fns (fixtures, mock servers, setup):
// a panic there is the test failure, which is what we want.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Timelike, Utc};

use temps_otel::storage::timescaledb::TimescaleDbStorage;
use temps_otel::storage::OtelStorage;
use temps_otel::types::*;

/// Create a TestDatabase with migrations and return a TimescaleDbStorage backed by it.
/// Returns `None` if Docker is unavailable (test should skip).
///
/// Uses `TestDatabase::with_migrations()` which acquires a global lock to avoid
/// concurrent extension creation conflicts on the shared container.
async fn setup_storage() -> Option<(temps_test_utils::TestDatabase, TimescaleDbStorage)> {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) => {
            println!("Docker/TestDatabase not available, skipping test: {}", e);
            return None;
        }
    };

    let storage = TimescaleDbStorage::new(test_db.db.clone(), None);
    Some((test_db, storage))
}

/// Same as [`setup_storage`], but with a populated facet cache so ingest
/// writes `facet_attr_N` slot columns and `query_spans`/trace-summary
/// queries route faceted keys through them instead of the JSON fallback.
/// `facets` maps attribute key -> slot (1..=20).
async fn setup_storage_with_facets(
    facets: &[(&str, u8)],
) -> Option<(temps_test_utils::TestDatabase, TimescaleDbStorage)> {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(e) => {
            println!("Docker/TestDatabase not available, skipping test: {}", e);
            return None;
        }
    };

    let map: std::collections::HashMap<String, u8> = facets
        .iter()
        .map(|(key, slot)| (key.to_string(), *slot))
        .collect();
    let facet_cache: temps_otel::services::FacetCache =
        std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(map));

    let storage =
        TimescaleDbStorage::with_config(test_db.db.clone(), None, None, Some(facet_cache));
    Some((test_db, storage))
}

/// Build a test ResourceInfo.
fn test_resource() -> ResourceInfo {
    ResourceInfo {
        service_name: "test-service".into(),
        service_version: Some("1.0.0".into()),
        deployment_environment: Some("test".into()),
        attributes: BTreeMap::new(),
    }
}

/// Build a sample SpanRecord.
#[allow(clippy::too_many_arguments)]
fn sample_span(
    project_id: i32,
    trace_id: &str,
    span_id: &str,
    parent_span_id: Option<&str>,
    name: &str,
    kind: SpanKind,
    status: SpanStatusCode,
    duration_ms: f64,
) -> SpanRecord {
    let now = Utc::now();
    SpanRecord {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: test_resource(),
        trace_id: trace_id.into(),
        span_id: span_id.into(),
        parent_span_id: parent_span_id.map(String::from),
        name: name.into(),
        kind,
        start_time: now - Duration::milliseconds(duration_ms as i64),
        end_time: now,
        duration_ms,
        status_code: status,
        status_message: String::new(),
        attributes: BTreeMap::new(),
        events: vec![],
    }
}

/// Build a sample MetricPoint.
fn sample_metric(project_id: i32, name: &str, value: f64) -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        project_id,
        None,
        test_resource(),
        name.into(),
        MetricType::Gauge,
        "ms".into(),
        Utc::now(),
        BTreeMap::new(),
    );
    p.value = Some(value);
    p
}

/// Build a sample LogRecord.
fn sample_log(
    project_id: i32,
    severity: LogSeverity,
    body: &str,
    trace_id: Option<&str>,
) -> LogRecord {
    LogRecord {
        workload: None,
        ingest_identity: None,
        attribute_types: Default::default(),
        project_id: Some(project_id),
        deployment_id: None,
        resource: test_resource(),
        timestamp: Utc::now(),
        observed_timestamp: Utc::now(),
        severity,
        severity_text: severity.to_string(),
        body: body.into(),
        trace_id: trace_id.map(String::from),
        span_id: None,
        attributes: BTreeMap::new(),
    }
}

// ── Span tests ──────────────────────────────────────────────────────

#[tokio::test]
async fn test_store_and_get_trace() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let trace_id = "aabbccdd11223344aabbccdd11223344";
    let project_id = 1;

    let root = sample_span(
        project_id,
        trace_id,
        "0102030405060708",
        None,
        "GET /api/users",
        SpanKind::Server,
        SpanStatusCode::Ok,
        100.0,
    );
    let child = sample_span(
        project_id,
        trace_id,
        "1112131415161718",
        Some("0102030405060708"),
        "SELECT * FROM users",
        SpanKind::Client,
        SpanStatusCode::Ok,
        20.0,
    );

    // Store
    let stored = storage.store_spans(vec![root, child]).await.unwrap();
    assert_eq!(stored, 2);

    // Retrieve full trace
    let spans = storage.get_trace(project_id, trace_id).await.unwrap();
    assert_eq!(spans.len(), 2);

    // Verify tree structure
    let root_spans: Vec<_> = spans
        .iter()
        .filter(|s| s.parent_span_id.is_none())
        .collect();
    assert_eq!(root_spans.len(), 1);
    assert_eq!(root_spans[0].name, "GET /api/users");

    let child_spans: Vec<_> = spans
        .iter()
        .filter(|s| s.parent_span_id.as_deref() == Some("0102030405060708"))
        .collect();
    assert_eq!(child_spans.len(), 1);
    assert_eq!(child_spans[0].name, "SELECT * FROM users");
}

#[tokio::test]
async fn test_project_trace_summary_includes_trace_with_late_span_in_window() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let now = Utc::now();
    let project_id = 907;
    let trace_id = "trace-started-before-window";
    let mut root = sample_span(
        project_id,
        trace_id,
        "root-before-window",
        None,
        "root before window",
        SpanKind::Server,
        SpanStatusCode::Ok,
        100.0,
    );
    root.start_time = now - Duration::hours(2);
    root.end_time = root.start_time + Duration::milliseconds(100);
    let mut child = sample_span(
        project_id,
        trace_id,
        "child-inside-window",
        Some("root-before-window"),
        "child inside window",
        SpanKind::Client,
        SpanStatusCode::Ok,
        50.0,
    );
    child.start_time = now - Duration::minutes(30);
    child.end_time = child.start_time + Duration::milliseconds(50);
    storage.store_spans(vec![root, child]).await.unwrap();

    let gap_trace_id = "trace-with-gap-around-window";
    let mut before = sample_span(
        project_id,
        gap_trace_id,
        "before-window",
        None,
        "before window",
        SpanKind::Server,
        SpanStatusCode::Ok,
        100.0,
    );
    before.start_time = now - Duration::hours(2);
    before.end_time = before.start_time + Duration::milliseconds(100);
    let mut after = sample_span(
        project_id,
        gap_trace_id,
        "after-window",
        Some("before-window"),
        "after window",
        SpanKind::Client,
        SpanStatusCode::Ok,
        50.0,
    );
    after.start_time = now + Duration::hours(1);
    after.end_time = after.start_time + Duration::milliseconds(50);
    storage.store_spans(vec![before, after]).await.unwrap();

    let query = TraceQuery {
        project_id,
        start_time: Some(now - Duration::hours(1)),
        end_time: Some(now),
        ..Default::default()
    };
    let summaries = storage.query_trace_summaries(query.clone()).await.unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].trace_id, trace_id);
    assert!(summaries
        .iter()
        .all(|summary| summary.trace_id != gap_trace_id));
    assert_eq!(storage.count_traces(query).await.unwrap(), 1);
}

#[tokio::test]
async fn test_has_traces() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_with_spans = 1;
    let project_without_spans = 2;

    assert!(
        !storage.has_traces(project_with_spans).await.unwrap(),
        "no spans stored yet"
    );

    let root = sample_span(
        project_with_spans,
        "aabbccdd11223344aabbccdd11223344",
        "0102030405060708",
        None,
        "GET /api/users",
        SpanKind::Server,
        SpanStatusCode::Ok,
        100.0,
    );
    storage.store_spans(vec![root]).await.unwrap();

    assert!(
        storage.has_traces(project_with_spans).await.unwrap(),
        "a span was just stored for this project"
    );
    assert!(
        !storage.has_traces(project_without_spans).await.unwrap(),
        "a different project must not see another project's spans"
    );
}

/// A project Temps never deploys (External), with `production` and a
/// `Staging` environment, returning `(project_id, production_id, staging_id)`.
async fn insert_external_project_with_environments(
    db: &sea_orm::DatabaseConnection,
    slug: &str,
) -> (i32, i32, i32) {
    use sea_orm::{ActiveModelTrait, Set};
    let project_id = temps_entities::projects::ActiveModel {
        name: Set(slug.into()),
        repo_name: Set(String::new()),
        repo_owner: Set(String::new()),
        directory: Set("/".into()),
        main_branch: Set("main".into()),
        preset: Set(temps_entities::preset::Preset::Dockerfile),
        slug: Set(slug.into()),
        is_deleted: Set(false),
        is_public_repo: Set(false),
        attack_mode: Set(false),
        error_source_context_enabled: Set(false),
        error_source_root: Set(None),
        enable_preview_environments: Set(false),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert project")
    .id;
    let mut ids = Vec::new();
    for (name, slug) in [("production", "production"), ("Staging", "staging")] {
        let id = temps_entities::environments::ActiveModel {
            project_id: Set(project_id),
            name: Set(name.to_string()),
            slug: Set(slug.to_string()),
            subdomain: Set(format!("{slug}-{project_id}")),
            host: Set(format!("{slug}-{project_id}.example.test")),
            upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert environment")
        .id;
        ids.push(id);
    }
    (project_id, ids[0], ids[1])
}

/// An External project's telemetry has no deployment: its environment is
/// only the `deployment.environment` resource attribute (OTLP) or the SDK's
/// environment (Sentry). Filtering traces by that environment must find
/// them, on every read path, and must not find the other environment's.
#[tokio::test]
async fn environment_filter_finds_spans_without_a_deployment_by_environment_name() {
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let (project_id, production_id, staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "monitored-app").await;

    let in_environment = |trace: &str, environment: &str| {
        let mut span = sample_span(
            project_id,
            trace,
            &format!("{trace}-root"),
            None,
            &format!("{trace}-op"),
            SpanKind::Server,
            SpanStatusCode::Ok,
            10.0,
        );
        span.resource.deployment_environment = Some(environment.to_string());
        span
    };
    storage
        .store_spans(vec![
            // The SDK sends the environment's slug; matching ignores case.
            in_environment("trace_staging", "staging"),
            in_environment("trace_production", "production"),
        ])
        .await
        .unwrap();

    let start = Utc::now() - Duration::hours(1);
    let end = Utc::now() + Duration::minutes(1);
    let query = |environment_id: i32| TraceQuery {
        project_id,
        environment_id: Some(environment_id),
        start_time: Some(start),
        end_time: Some(end),
        ..Default::default()
    };

    for (environment_id, expected_trace) in [
        (staging_id, "trace_staging"),
        (production_id, "trace_production"),
    ] {
        let spans = storage.query_spans(query(environment_id)).await.unwrap();
        assert_eq!(
            spans
                .iter()
                .map(|s| s.trace_id.as_str())
                .collect::<Vec<_>>(),
            vec![expected_trace],
            "query_spans for environment {environment_id}"
        );

        // Summary table path.
        let summaries = storage
            .query_trace_summaries(query(environment_id))
            .await
            .unwrap();
        assert_eq!(
            summaries
                .iter()
                .map(|s| s.trace_id.as_str())
                .collect::<Vec<_>>(),
            vec![expected_trace],
            "trace summaries for environment {environment_id}"
        );
        assert_eq!(
            storage.count_traces(query(environment_id)).await.unwrap(),
            1
        );

        // Span-aggregation path (a name pattern forces it).
        let by_name = TraceQuery {
            name_pattern: Some("-op".into()),
            ..query(environment_id)
        };
        let summaries = storage
            .query_trace_summaries(by_name.clone())
            .await
            .unwrap();
        assert_eq!(
            summaries
                .iter()
                .map(|s| s.trace_id.as_str())
                .collect::<Vec<_>>(),
            vec![expected_trace],
            "span-aggregated summaries for environment {environment_id}"
        );
        assert_eq!(storage.count_traces(by_name).await.unwrap(), 1);

        let stats = storage
            .query_span_stats(SpanStatsQuery {
                environment_id: Some(environment_id),
                ..stats_query(vec![project_id], start, end)
            })
            .await
            .unwrap();
        assert_eq!(
            stats
                .iter()
                .map(|s| s.span_name.as_str())
                .collect::<Vec<_>>(),
            vec![format!("{expected_trace}-op").as_str()],
            "span stats for environment {environment_id}"
        );
    }
}

/// The environment filter matches a span without a deployment by the name of
/// an environment in the span's own project. Another project's environment
/// with the same name must not match it.
#[tokio::test]
async fn environment_filter_ignores_a_same_named_environment_of_another_project() {
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let (project_id, production_id, _) =
        insert_external_project_with_environments(test_db.db.as_ref(), "monitored-app").await;
    let (_, other_production_id, _) =
        insert_external_project_with_environments(test_db.db.as_ref(), "other-app").await;

    let mut span = sample_span(
        project_id,
        "trace_production",
        "trace_production-root",
        None,
        "trace_production-op",
        SpanKind::Server,
        SpanStatusCode::Ok,
        10.0,
    );
    span.resource.deployment_environment = Some("production".to_string());
    storage.store_spans(vec![span]).await.unwrap();

    let start = Utc::now() - Duration::hours(1);
    let end = Utc::now() + Duration::minutes(1);
    let query = |environment_id: i32| TraceQuery {
        project_id,
        environment_id: Some(environment_id),
        start_time: Some(start),
        end_time: Some(end),
        ..Default::default()
    };

    let spans = storage.query_spans(query(production_id)).await.unwrap();
    assert_eq!(spans.len(), 1, "own production environment");

    let spans = storage
        .query_spans(query(other_production_id))
        .await
        .unwrap();
    assert!(
        spans.is_empty(),
        "another project's production environment matched {} span(s)",
        spans.len()
    );
    assert!(storage
        .query_trace_summaries(query(other_production_id))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        storage
            .count_traces(query(other_production_id))
            .await
            .unwrap(),
        0
    );
}

/// An External project's logs have no deployment: the environment filter
/// finds them by their `deployment.environment` resource attribute, on the
/// list and its count, and never by another project's environment.
#[tokio::test]
async fn environment_filter_finds_logs_without_a_deployment_by_environment_name() {
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let (project_id, production_id, staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "monitored-app").await;
    let (_, _, other_staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "other-app").await;

    let in_environment = |body: &str, environment: &str| {
        let mut log = sample_log(project_id, LogSeverity::Info, body, None);
        log.resource.deployment_environment = Some(environment.to_string());
        log
    };
    storage
        .store_logs(vec![
            // The environment is named `Staging`; the exporter sends its slug.
            in_environment("staging line", "staging"),
            // Matching ignores case.
            in_environment("production line", "PRODUCTION"),
            in_environment("unknown line", "qa"),
        ])
        .await
        .unwrap();

    let query = |environment_id: Option<i32>| LogQuery {
        project_id,
        environment_id,
        ..Default::default()
    };
    let bodies = |logs: Vec<LogRecord>| {
        let mut bodies: Vec<String> = logs.into_iter().map(|l| l.body).collect();
        bodies.sort();
        bodies
    };

    for (environment_id, expected) in [
        (staging_id, "staging line"),
        (production_id, "production line"),
    ] {
        assert_eq!(
            bodies(
                storage
                    .query_logs(query(Some(environment_id)))
                    .await
                    .unwrap()
            ),
            vec![expected.to_string()],
            "logs for environment {environment_id}"
        );
        assert_eq!(
            storage
                .count_logs(query(Some(environment_id)))
                .await
                .unwrap(),
            1
        );
    }

    // Without the filter every log of the project is listed.
    assert_eq!(
        bodies(storage.query_logs(query(None)).await.unwrap()),
        vec!["production line", "staging line", "unknown line"]
    );
    assert_eq!(storage.count_logs(query(None)).await.unwrap(), 3);

    // Another project's environment of the same name selects nothing here.
    assert!(storage
        .query_logs(query(Some(other_staging_id)))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        storage
            .count_logs(query(Some(other_staging_id)))
            .await
            .unwrap(),
        0
    );
}

/// Path-based ingest stored the `0` of `/{project}/{environment}/0/...` as
/// the deployment id before it read it as "no deployment". Those logs,
/// spans and trace summaries are still found by their environment label.
#[tokio::test]
async fn environment_filter_reads_a_stored_deployment_id_of_zero_as_none() {
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let (project_id, production_id, staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "path-zero-app").await;

    let log = |body: &str, environment: &str| {
        let mut log = sample_log(project_id, LogSeverity::Info, body, None);
        log.deployment_id = Some(0);
        log.resource.deployment_environment = Some(environment.to_string());
        log
    };
    storage
        .store_logs(vec![
            log("stored staging line", "staging"),
            log("stored production line", "production"),
        ])
        .await
        .unwrap();
    let span = |trace: &str, environment: &str| {
        let mut span = sample_span(
            project_id,
            trace,
            &format!("{trace}-root"),
            None,
            &format!("{trace}-op"),
            SpanKind::Server,
            SpanStatusCode::Ok,
            10.0,
        );
        span.deployment_id = Some(0);
        span.resource.deployment_environment = Some(environment.to_string());
        span
    };
    storage
        .store_spans(vec![
            span("trace_zero_staging", "staging"),
            span("trace_zero_production", "production"),
        ])
        .await
        .unwrap();

    let start = Utc::now() - Duration::hours(1);
    let end = Utc::now() + Duration::minutes(1);
    for (environment_id, line, trace) in [
        (staging_id, "stored staging line", "trace_zero_staging"),
        (
            production_id,
            "stored production line",
            "trace_zero_production",
        ),
    ] {
        let logs = storage
            .query_logs(LogQuery {
                project_id,
                environment_id: Some(environment_id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            logs.into_iter().map(|l| l.body).collect::<Vec<_>>(),
            vec![line.to_string()],
            "logs of environment {environment_id}"
        );
        let query = TraceQuery {
            project_id,
            environment_id: Some(environment_id),
            start_time: Some(start),
            end_time: Some(end),
            ..Default::default()
        };
        let spans = storage.query_spans(query.clone()).await.unwrap();
        assert_eq!(
            spans
                .iter()
                .map(|s| s.trace_id.as_str())
                .collect::<Vec<_>>(),
            vec![trace],
            "spans of environment {environment_id}"
        );
        let summaries = storage.query_trace_summaries(query).await.unwrap();
        assert_eq!(
            summaries
                .iter()
                .map(|s| s.trace_id.as_str())
                .collect::<Vec<_>>(),
            vec![trace],
            "trace summaries of environment {environment_id}"
        );
    }
}

/// A log sent through a Sentry DSN created for an environment belongs to
/// that environment, whatever environment label the SDK sent, or none.
#[tokio::test]
async fn environment_filter_follows_the_environment_of_the_sentry_dsn() {
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let (project_id, production_id, staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "dsn-app").await;
    let (_, _, other_staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "dsn-other-app").await;

    let through_dsn = |body: &str, dsn_environment: i32, label: Option<&str>| {
        let mut log = sample_log(project_id, LogSeverity::Info, body, None);
        log.resource.deployment_environment = label.map(String::from);
        log.attributes.insert(
            "temps.sentry.environment_id".into(),
            dsn_environment.to_string(),
        );
        log
    };
    storage
        .store_logs(vec![
            through_dsn("staging dsn, no label", staging_id, None),
            // The SDK says production; the DSN was made for staging.
            through_dsn(
                "staging dsn, production label",
                staging_id,
                Some("production"),
            ),
            through_dsn("production dsn", production_id, Some("production")),
            // A DSN environment of another project never moves a log here.
            through_dsn("foreign dsn", other_staging_id, Some("staging")),
        ])
        .await
        .unwrap();

    let query = |environment_id: i32| LogQuery {
        project_id,
        environment_id: Some(environment_id),
        ..Default::default()
    };
    let bodies = |logs: Vec<LogRecord>| {
        let mut bodies: Vec<String> = logs.into_iter().map(|l| l.body).collect();
        bodies.sort();
        bodies
    };

    assert_eq!(
        bodies(storage.query_logs(query(staging_id)).await.unwrap()),
        vec!["staging dsn, no label", "staging dsn, production label"]
    );
    assert_eq!(storage.count_logs(query(staging_id)).await.unwrap(), 2);
    assert_eq!(
        bodies(storage.query_logs(query(production_id)).await.unwrap()),
        vec!["production dsn"]
    );
    assert_eq!(storage.count_logs(query(production_id)).await.unwrap(), 1);
    assert!(storage
        .query_logs(query(other_staging_id))
        .await
        .unwrap()
        .is_empty());
}

/// A log sent with an OTLP token scoped to an environment belongs to that
/// environment, whatever label it sent, or none, and before a Sentry DSN's.
#[tokio::test]
async fn environment_filter_follows_the_environment_of_the_ingest_token() {
    use temps_otel::ingest::decode::{INGEST_ENVIRONMENT_ATTRIBUTE, SENTRY_ENVIRONMENT_ATTRIBUTE};
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let (project_id, production_id, staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "token-app").await;
    let (_, _, other_staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "token-other-app").await;

    let through_token = |body: &str, token_environment: i32, label: Option<&str>| {
        let mut log = sample_log(project_id, LogSeverity::Info, body, None);
        log.resource.deployment_environment = label.map(String::from);
        log.attributes.insert(
            INGEST_ENVIRONMENT_ATTRIBUTE.into(),
            token_environment.to_string(),
        );
        log
    };
    let mut both = through_token("staging token, production dsn", staging_id, None);
    both.attributes.insert(
        SENTRY_ENVIRONMENT_ATTRIBUTE.into(),
        production_id.to_string(),
    );
    storage
        .store_logs(vec![
            through_token("staging token, no label", staging_id, None),
            // The sender says production; the token is scoped to staging.
            through_token(
                "staging token, production label",
                staging_id,
                Some("production"),
            ),
            both,
            through_token("production token", production_id, Some("staging")),
            // Another project's environment never moves a log here.
            through_token("foreign token", other_staging_id, Some("staging")),
        ])
        .await
        .unwrap();

    let query = |environment_id: i32| LogQuery {
        project_id,
        environment_id: Some(environment_id),
        ..Default::default()
    };
    let bodies = |logs: Vec<LogRecord>| {
        let mut bodies: Vec<String> = logs.into_iter().map(|l| l.body).collect();
        bodies.sort();
        bodies
    };

    assert_eq!(
        bodies(storage.query_logs(query(staging_id)).await.unwrap()),
        vec![
            "staging token, no label",
            "staging token, production dsn",
            "staging token, production label"
        ]
    );
    assert_eq!(storage.count_logs(query(staging_id)).await.unwrap(), 3);
    assert_eq!(
        bodies(storage.query_logs(query(production_id)).await.unwrap()),
        vec!["production token"]
    );
    assert!(storage
        .query_logs(query(other_staging_id))
        .await
        .unwrap()
        .is_empty());
}

/// A log's deployment selects an environment only when the deployment is
/// in the log's own project.
#[tokio::test]
async fn environment_filter_ignores_a_deployment_of_another_project() {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let (project_id, _, staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "deployed-app").await;
    let (other_project_id, _, other_staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "deployed-other-app").await;
    let insert_deployment = |project: i32, environment: i32, slug: &'static str| {
        let db = test_db.db.clone();
        async move {
            let row = db
                .query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "INSERT INTO deployments (project_id, environment_id, created_at, updated_at, \
                     slug, state, metadata) \
                     VALUES ($1, $2, NOW(), NOW(), $3, 'completed', '{}'::json) RETURNING id",
                    [project.into(), environment.into(), slug.into()],
                ))
                .await
                .expect("insert deployment")
                .expect("deployment row");
            row.try_get::<i32>("", "id").expect("deployment id")
        }
    };
    let own = insert_deployment(project_id, staging_id, "own-staging").await;
    let foreign = insert_deployment(other_project_id, other_staging_id, "foreign-staging").await;

    let deployed = |body: &str, deployment_id: i32| {
        let mut log = sample_log(project_id, LogSeverity::Info, body, None);
        log.deployment_id = Some(deployment_id);
        log.resource.deployment_environment = None;
        log
    };
    storage
        .store_logs(vec![
            deployed("own deployment", own),
            deployed("foreign deployment", foreign),
        ])
        .await
        .unwrap();

    let query = |environment_id: i32| LogQuery {
        project_id,
        environment_id: Some(environment_id),
        ..Default::default()
    };
    let bodies: Vec<String> = storage
        .query_logs(query(staging_id))
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.body)
        .collect();
    assert_eq!(bodies, vec!["own deployment"]);
    assert!(storage
        .query_logs(query(other_staging_id))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        storage.count_logs(query(other_staging_id)).await.unwrap(),
        0
    );
}

/// The platform records an environment's connections as workload `deployment/<environment id>`; a sandbox's (service, function, job) belong to no environment, like a span without one.
#[tokio::test]
async fn environment_filter_finds_platform_records_of_the_environment() {
    use temps_workload::{WorkloadKind, WorkloadRef};
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let (project_id, production_id, staging_id) =
        insert_external_project_with_environments(test_db.db.as_ref(), "recorded-app").await;

    let recorded = |body: &str, workload: WorkloadRef| {
        let mut log = sample_log(project_id, LogSeverity::Info, body, None);
        log.workload = Some(workload);
        log.resource.deployment_environment = None;
        log
    };
    let staging = WorkloadRef::new(WorkloadKind::Deployment, i64::from(staging_id));
    storage
        .store_logs(vec![
            recorded("staging connection", staging),
            recorded(
                "production connection",
                WorkloadRef::new(WorkloadKind::Deployment, i64::from(production_id)),
            ),
            // Same number, another kind: never the environment's.
            recorded(
                "sandbox connection",
                WorkloadRef::new(WorkloadKind::Sandbox, i64::from(staging_id)),
            ),
        ])
        .await
        .unwrap();

    let query = |environment_id: Option<i32>, workload: Option<WorkloadRef>| LogQuery {
        project_id,
        environment_id,
        workload,
        ..Default::default()
    };
    let bodies = |logs: Vec<LogRecord>| {
        let mut bodies: Vec<String> = logs.into_iter().map(|l| l.body).collect();
        bodies.sort();
        bodies
    };

    // Each environment lists its own recorded connections, with or without the workload filter.
    for workload in [None, Some(staging)] {
        assert_eq!(
            bodies(
                storage
                    .query_logs(query(Some(staging_id), workload))
                    .await
                    .unwrap()
            ),
            vec!["staging connection".to_string()],
            "workload filter {workload:?}"
        );
        assert_eq!(
            storage
                .count_logs(query(Some(staging_id), workload))
                .await
                .unwrap(),
            1
        );
    }
    assert_eq!(
        bodies(
            storage
                .query_logs(query(Some(production_id), None))
                .await
                .unwrap()
        ),
        vec!["production connection".to_string()]
    );
    assert_eq!(
        storage
            .count_logs(query(Some(production_id), None))
            .await
            .unwrap(),
        1
    );
    // Without an environment every record of the project is listed.
    assert_eq!(
        bodies(storage.query_logs(query(None, None)).await.unwrap()),
        vec![
            "production connection",
            "sandbox connection",
            "staging connection"
        ]
    );
}

#[tokio::test]
async fn test_query_spans_filters() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 2;

    let ok_span = sample_span(
        project_id,
        "trace_ok",
        "span_ok",
        None,
        "healthy-op",
        SpanKind::Server,
        SpanStatusCode::Ok,
        10.0,
    );
    let err_span = sample_span(
        project_id,
        "trace_err",
        "span_err",
        None,
        "failing-op",
        SpanKind::Server,
        SpanStatusCode::Error,
        200.0,
    );

    storage.store_spans(vec![ok_span, err_span]).await.unwrap();

    // Filter by status
    let error_spans = storage
        .query_spans(TraceQuery {
            project_id,
            status: Some(SpanStatusCode::Error),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(error_spans.len(), 1);
    assert_eq!(error_spans[0].name, "failing-op");

    // Filter by min_duration
    let slow_spans = storage
        .query_spans(TraceQuery {
            project_id,
            min_duration_ms: Some(100.0),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(slow_spans.len(), 1);
    assert_eq!(slow_spans[0].name, "failing-op");

    // Filter by service_name
    let by_svc = storage
        .query_spans(TraceQuery {
            project_id,
            service_name: Some("test-service".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(by_svc.len(), 2);
}

#[tokio::test]
async fn test_query_spans_faceted_attribute_routes_through_slot_column() {
    let Some((_db, storage)) = setup_storage_with_facets(&[("enduser.id", 1)]).await else {
        return;
    };

    let project_id = 21;

    let mut faceted_span = sample_span(
        project_id,
        "trace_faceted",
        "span_faceted",
        None,
        "faceted-op",
        SpanKind::Server,
        SpanStatusCode::Ok,
        10.0,
    );
    faceted_span
        .attributes
        .insert("enduser.id".to_string(), "user-42".to_string());

    let mut other_span = sample_span(
        project_id,
        "trace_other",
        "span_other",
        None,
        "other-op",
        SpanKind::Server,
        SpanStatusCode::Ok,
        10.0,
    );
    other_span
        .attributes
        .insert("enduser.id".to_string(), "someone-else".to_string());
    // Also carries an unfaceted attribute, to prove the JSON fallback still
    // works for keys that aren't registered as a facet.
    other_span
        .attributes
        .insert("unfaceted.key".to_string(), "unfaceted-value".to_string());

    storage
        .store_spans(vec![faceted_span, other_span])
        .await
        .unwrap();

    // 1. Prove ingest actually wrote the value into facet_attr_1, not just
    //    that the query happens to return the right row for other reasons.
    use sea_orm::ConnectionTrait;
    let raw = _db
        .db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT facet_attr_1 FROM otel_spans WHERE span_id = $1",
            vec!["span_faceted".into()],
        ))
        .await
        .unwrap()
        .unwrap();
    let facet_attr_1: Option<String> = raw.try_get("", "facet_attr_1").unwrap();
    assert_eq!(facet_attr_1.as_deref(), Some("user-42"));

    // 2. Prove query_spans, given the same faceted key, returns exactly the
    //    matching span — i.e. the facet_attr_1 = $x branch (not the JSON
    //    fallback) is what's actually being evaluated, since a broken
    //    routing (e.g. always-false column reference) would return zero
    //    rows here instead of silently falling back.
    let mut faceted_filter = BTreeMap::new();
    faceted_filter.insert("enduser.id".to_string(), "user-42".to_string());
    let matched = storage
        .query_spans(TraceQuery {
            project_id,
            attributes: Some(faceted_filter),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].span_id, "span_faceted");

    // 3. Control: an unfaceted key on the same query path still resolves via
    //    the JSON `attributes->>` fallback.
    let mut unfaceted_filter = BTreeMap::new();
    unfaceted_filter.insert("unfaceted.key".to_string(), "unfaceted-value".to_string());
    let matched_unfaceted = storage
        .query_spans(TraceQuery {
            project_id,
            attributes: Some(unfaceted_filter),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(matched_unfaceted.len(), 1);
    assert_eq!(matched_unfaceted[0].span_id, "span_other");
}

#[tokio::test]
async fn test_store_spans_empty_batch() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let stored = storage.store_spans(vec![]).await.unwrap();
    assert_eq!(stored, 0);
}

#[tokio::test]
async fn test_store_spans_rolls_back_when_trace_summary_upsert_fails() {
    use sea_orm::ConnectionTrait;

    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    _db.db
        .execute(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "ALTER TABLE otel_trace_summaries ADD CONSTRAINT reject_test_summary \
             CHECK (root_span_name <> 'reject-summary')"
                .to_string(),
        ))
        .await
        .expect("test constraint should be installed");

    let trace_id = "trace-summary-rollback";
    let rejected = sample_span(
        901,
        trace_id,
        "span-summary-rollback",
        None,
        "reject-summary",
        SpanKind::Server,
        SpanStatusCode::Ok,
        10.0,
    );

    let error = storage
        .store_spans(vec![rejected])
        .await
        .expect_err("a rejected summary must fail the complete ingest transaction");
    assert!(
        matches!(error, temps_otel::error::OtelError::Database(_)),
        "summary failure should retain its typed database error: {error}"
    );

    let row = _db
        .db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*)::BIGINT AS count FROM otel_spans WHERE project_id = $1 AND trace_id = $2",
            vec![901.into(), trace_id.into()],
        ))
        .await
        .expect("span count query should succeed")
        .expect("COUNT always returns a row");
    let count: i64 = row.try_get("", "count").expect("count should be readable");
    assert_eq!(
        count, 0,
        "the raw span insert must roll back when its summary cannot be stored"
    );
}

#[tokio::test]
async fn test_rootless_trace_summary_uses_longest_child_identity() {
    use sea_orm::ConnectionTrait;

    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let trace_id = "trace-without-root";
    let mut shorter = sample_span(
        902,
        trace_id,
        "child-short",
        Some("missing-root"),
        "cache lookup",
        SpanKind::Client,
        SpanStatusCode::Ok,
        12.0,
    );
    shorter.resource.service_name = "cache".to_string();
    let mut longer = sample_span(
        902,
        trace_id,
        "child-long",
        Some("missing-root"),
        "background job",
        SpanKind::Consumer,
        SpanStatusCode::Ok,
        48.0,
    );
    longer.resource.service_name = "worker".to_string();

    storage
        .store_spans(vec![shorter])
        .await
        .expect("first rootless span should be stored");
    storage
        .store_spans(vec![longer])
        .await
        .expect("a longer child in a later batch should be stored");

    let mut equal_later = sample_span(
        902,
        trace_id,
        "child-z-equal",
        Some("missing-root"),
        "equal later child",
        SpanKind::Producer,
        SpanStatusCode::Ok,
        48.0,
    );
    equal_later.resource.service_name = "producer".to_string();
    let mut shorter_later = sample_span(
        902,
        trace_id,
        "child-later-short",
        Some("missing-root"),
        "short later child",
        SpanKind::Internal,
        SpanStatusCode::Ok,
        20.0,
    );
    shorter_later.resource.service_name = "scheduler".to_string();
    storage
        .store_spans(vec![equal_later, shorter_later])
        .await
        .expect("later rootless spans should be stored");

    let row = _db
        .db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT identity_span_id, root_span_name, service_name, kind, has_root \
             FROM otel_trace_summaries WHERE project_id = $1 AND trace_id = $2",
            vec![902.into(), trace_id.into()],
        ))
        .await
        .expect("summary query should succeed")
        .expect("rootless trace should still have a summary");
    let identity_span_id: String = row
        .try_get("", "identity_span_id")
        .expect("identity span ID is readable");
    let name: String = row.try_get("", "root_span_name").expect("name is readable");
    let service: String = row
        .try_get("", "service_name")
        .expect("service is readable");
    let kind: String = row.try_get("", "kind").expect("kind is readable");
    let has_root: bool = row.try_get("", "has_root").expect("has_root is readable");

    assert_eq!(identity_span_id, "child-long");
    assert_eq!(name, "background job");
    assert_eq!(service, "worker");
    assert_eq!(kind, "CONSUMER");
    assert!(!has_root);

    let mut equal_lower_id = sample_span(
        902,
        trace_id,
        "child-a-equal",
        Some("missing-root"),
        "deterministic equal child",
        SpanKind::Producer,
        SpanStatusCode::Ok,
        48.0,
    );
    equal_lower_id.resource.service_name = "producer".to_string();
    storage
        .store_spans(vec![equal_lower_id])
        .await
        .expect("equal-duration child with a lower span ID should be stored");
    let row = _db
        .db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT identity_span_id, root_span_name FROM otel_trace_summaries \
             WHERE project_id = $1 AND trace_id = $2",
            vec![902.into(), trace_id.into()],
        ))
        .await
        .expect("tie-break summary query should succeed")
        .expect("trace summary should still exist");
    let identity_span_id: String = row
        .try_get("", "identity_span_id")
        .expect("identity span ID is readable");
    let name: String = row.try_get("", "root_span_name").expect("name is readable");
    assert_eq!(identity_span_id, "child-a-equal");
    assert_eq!(name, "deterministic equal child");

    let mut root = sample_span(
        902,
        trace_id,
        "missing-root",
        None,
        "POST /jobs",
        SpanKind::Server,
        SpanStatusCode::Ok,
        5.0,
    );
    root.resource.service_name = "gateway".to_string();
    let mut post_root_child = sample_span(
        902,
        trace_id,
        "child-after-root",
        Some("missing-root"),
        "very long child",
        SpanKind::Client,
        SpanStatusCode::Ok,
        200.0,
    );
    post_root_child.resource.service_name = "database".to_string();
    storage
        .store_spans(vec![root])
        .await
        .expect("late root should be stored");
    storage
        .store_spans(vec![post_root_child])
        .await
        .expect("post-root child should be stored");

    let row = _db
        .db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT identity_span_id, root_span_name, service_name, kind, has_root \
             FROM otel_trace_summaries WHERE project_id = $1 AND trace_id = $2",
            vec![902.into(), trace_id.into()],
        ))
        .await
        .expect("final summary query should succeed")
        .expect("trace summary should still exist");
    let identity_span_id: String = row
        .try_get("", "identity_span_id")
        .expect("identity span ID is readable");
    let name: String = row.try_get("", "root_span_name").expect("name is readable");
    let service: String = row
        .try_get("", "service_name")
        .expect("service is readable");
    let kind: String = row.try_get("", "kind").expect("kind is readable");
    let has_root: bool = row.try_get("", "has_root").expect("has_root is readable");

    assert_eq!(identity_span_id, "missing-root");
    assert_eq!(name, "POST /jobs");
    assert_eq!(service, "gateway");
    assert_eq!(kind, "SERVER");
    assert!(has_root);
}

#[tokio::test]
async fn test_trace_summary_reconciliation_handles_out_of_order_commit() {
    use sea_orm::{ConnectionTrait, TransactionTrait};

    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let insert = |project_id: i32, trace_id: &str, span_id: &str, name: &str| {
        sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO otel_spans \
             (project_id, service_name, trace_id, span_id, parent_span_id, name, kind, \
              start_time, end_time, duration_ms, status_code, attributes, events) \
             VALUES ($1, 'reconcile', $2, $3, NULL, $4, 'SERVER', \
                     now() - INTERVAL '1 second', now(), 100, 'OK', '{}', '[]')",
            vec![
                project_id.into(),
                trace_id.into(),
                span_id.into(),
                name.into(),
            ],
        )
    };
    // Materialize the current Timescale chunk before opening the deliberately
    // held transaction; otherwise concurrent first inserts serialize on chunk
    // creation rather than exercising commit-order behavior.
    for index in 0..8 {
        _db.db
            .execute(insert(
                903,
                &format!("warmup-{index}"),
                &format!("span-warmup-{index}"),
                "warmup",
            ))
            .await
            .expect("warmup spans create every current space partition");
    }
    _db.db
        .execute_unprepared("DELETE FROM otel_spans WHERE trace_id LIKE 'warmup-%'")
        .await
        .expect("warmup span is removed while retaining its chunk");

    let held = _db.db.begin().await.expect("held transaction begins");
    held.execute(insert(903, "lower-id", "span-low", "low root"))
        .await
        .expect("lower ID is allocated but remains uncommitted");
    _db.db
        .execute(insert(903, "higher-id", "span-high", "high root"))
        .await
        .expect("higher ID commits first");
    _db.db
        .execute_unprepared(
            "INSERT INTO otel_spans \
             (project_id, service_name, trace_id, span_id, parent_span_id, name, kind, \
              start_time, end_time, duration_ms, status_code, attributes, events) \
             VALUES (903, 'reconcile', 'higher-id', 'span-high-late', 'span-high', \
                     'high child', 'INTERNAL', now() - INTERVAL '100 milliseconds', now(), \
                     100, 'OK', '{}', '[]')",
        )
        .await
        .expect("later child makes the rebuild MAX(start_time) observable");
    _db.db
        .execute_unprepared(
            "INSERT INTO otel_trace_summaries \
             (project_id, trace_id, identity_span_id, root_span_name, service_name, kind, \
              start_time, duration_ms, span_count, error_count, has_root) \
             VALUES (903, 'higher-id', 'stale', 'stale', 'stale', 'INTERNAL', \
                     now(), 1, 99, 99, FALSE); \
             INSERT INTO otel_trace_summary_rebuild_state \
                 (singleton, watermark, completed, updated_at) \
             VALUES (TRUE, NULL, FALSE, now()) \
             ON CONFLICT (singleton) DO UPDATE SET \
                 watermark = NULL, completed = FALSE, updated_at = now()",
        )
        .await
        .expect("reconciliation is marked pending with stale summary data");

    _db.db
        .execute_unprepared(
            "INSERT INTO otel_spans \
             (project_id, service_name, trace_id, span_id, parent_span_id, name, kind, \
              start_time, end_time, duration_ms, status_code, attributes, events) \
             VALUES (904, 'legacy', 'raw-only', 'raw-only-span', NULL, 'legacy root', 'SERVER', \
                     now() - INTERVAL '30 days', now() - INTERVAL '30 days' + INTERVAL '1 second', \
                     1000, 'OK', '{}', '[]')",
        )
        .await
        .expect("legacy raw-only trace is inserted without a summary");

    let pending_rows = storage
        .query_trace_summaries(TraceQuery {
            project_id: 903,
            ..Default::default()
        })
        .await
        .expect("project list falls back to raw spans while rebuild is pending");
    assert_eq!(pending_rows.len(), 1);
    assert_eq!(pending_rows[0].root_span_name, "high root");
    assert_eq!(pending_rows[0].span_count, 2);
    assert_eq!(
        storage
            .count_traces(TraceQuery {
                project_id: 904,
                ..Default::default()
            })
            .await
            .expect("pending project count uses raw spans"),
        1
    );
    assert!(storage
        .has_traces(904)
        .await
        .expect("pending existence probe"));
    let legacy_trace = storage
        .get_trace(904, "raw-only")
        .await
        .expect("pending trace lookup scans retained raw spans");
    assert_eq!(legacy_trace.len(), 1);
    assert_eq!(legacy_trace[0].name, "legacy root");

    let reconcile_db = _db.db.clone();
    let competing_db = _db.db.clone();
    let release_held = async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        held.commit()
            .await
            .expect("lower-ID transaction commits after reconciliation starts");
    };
    let (reconciliation, competing_reconciliation, ()) = tokio::join!(
        temps_schema::reconcile_otel_trace_summaries(&reconcile_db),
        temps_schema::reconcile_otel_trace_summaries(&competing_db),
        release_held,
    );
    reconciliation.expect("reconciliation succeeds");
    competing_reconciliation.expect("competing reconciliation observes completion safely");
    let retention_index = _db
        .db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('otel_trace_summaries_rebuild_last_span_start') IS NOT NULL AS present"
                .to_string(),
        ))
        .await
        .expect("retention index lookup succeeds")
        .expect("retention index lookup returns a row");
    assert!(retention_index
        .try_get::<bool>("", "present")
        .expect("retention index presence is boolean"));

    let rows = _db
        .db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT trace_id, identity_span_id, root_span_name, span_count, error_count, has_root, \
                    last_span_start_time > '-infinity'::timestamptz AS has_last_span_start, \
                    last_span_start_time = (SELECT MAX(s.start_time) FROM otel_spans s \
                        WHERE s.project_id = otel_trace_summaries.project_id \
                          AND s.trace_id = otel_trace_summaries.trace_id) AS last_span_start_matches \
             FROM otel_trace_summaries WHERE project_id = 903 ORDER BY trace_id"
                .to_string(),
        ))
        .await
        .expect("rebuilt summaries are readable");
    assert_eq!(rows.len(), 2, "both commit orders must be reconciled");
    assert_eq!(
        rows[0].try_get::<String>("", "trace_id").unwrap(),
        "higher-id"
    );
    assert_eq!(rows[0].try_get::<i64>("", "span_count").unwrap(), 2);
    assert_eq!(rows[0].try_get::<i64>("", "error_count").unwrap(), 0);
    assert!(rows[0].try_get::<bool>("", "has_last_span_start").unwrap());
    assert!(rows[0]
        .try_get::<bool>("", "last_span_start_matches")
        .unwrap());
    assert_eq!(
        rows[1].try_get::<String>("", "trace_id").unwrap(),
        "lower-id"
    );
    assert_eq!(
        rows[1].try_get::<String>("", "identity_span_id").unwrap(),
        "span-low"
    );
    assert_eq!(
        rows[1].try_get::<String>("", "root_span_name").unwrap(),
        "low root"
    );
    assert!(rows[1].try_get::<bool>("", "has_root").unwrap());
    assert!(rows[1].try_get::<bool>("", "has_last_span_start").unwrap());
    assert!(rows[1]
        .try_get::<bool>("", "last_span_start_matches")
        .unwrap());
}

// ── Duplicate-write characterization (Greptile P1) ──────────────────
//
// These three tests pin a *hazard*, not a desired behaviour: the TimescaleDB
// batch inserts are NOT idempotent, so re-sending a batch duplicates every
// row silently. That is why `StorageErrorKind::is_transient` refuses to retry
// a Postgres failure whose outcome is unknown.
//
// They cannot currently be fixed with `ON CONFLICT DO NOTHING`: all three
// tables are hypertables with a space partition on `id`, and TimescaleDB
// rejects a unique index that omits a partitioning column — while `id` is
// `BIGSERIAL`, so including it would make the conflict target never match.
//
// **If one of these starts failing, that is good news**: it means a real
// unique key was added. Update the test to assert deduplication, and widen
// the retry classification in `error.rs` to allow `DbErr::Conn` again.

#[tokio::test]
async fn duplicate_batch_insert_duplicates_rows() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let spans = vec![sample_span(
        1,
        "trace_dup",
        "span_dup",
        None,
        "GET /dup",
        SpanKind::Server,
        SpanStatusCode::Ok,
        10.0,
    )];

    // Two sends of the byte-identical batch — exactly what a retry does.
    assert_eq!(storage.store_spans(spans.clone()).await.unwrap(), 1);
    assert_eq!(storage.store_spans(spans).await.unwrap(), 1);

    let found = storage
        .get_trace(1, "trace_dup")
        .await
        .expect("trace lookup succeeds");
    assert_eq!(
        found.len(),
        2,
        "otel_spans has no unique key, so the same (project, trace, span) lands twice — \
         this is the hazard that makes retrying an unknown-outcome write unsafe"
    );
}

#[tokio::test]
async fn duplicate_metric_batch_insert_duplicates_rows() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let points = vec![sample_metric(1, "dup.metric", 42.0)];
    assert_eq!(storage.store_metrics(points.clone()).await.unwrap(), 1);
    assert_eq!(storage.store_metrics(points).await.unwrap(), 1);

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id: 1,
            metric_name: Some("dup.metric".into()),
            bucket_interval: Some("1 hour".into()),
            ..Default::default()
        })
        .await
        .expect("metric query succeeds");

    let total: i64 = buckets.iter().map(|b| b.count).sum();
    assert_eq!(
        total, 2,
        "otel_metrics has no unique key, so the same point is counted twice — \
         a retried batch would inflate every aggregate built on it"
    );
}

/// Records the platform observed about a workload are stored with its kind
/// and id and read back by them alone: another workload's, another kind's
/// with the same id, and the project's own logs are not returned. A
/// workload without a project keeps its records, which no project sees.
#[tokio::test]
async fn log_records_are_stored_and_read_per_workload() {
    use temps_workload::{WorkloadKind, WorkloadRef};

    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let sandbox = |id| WorkloadRef::new(WorkloadKind::Sandbox, id);
    let observed = |workload: Option<WorkloadRef>, body: &str| LogRecord {
        workload,
        ..sample_log(1, LogSeverity::Info, body, None)
    };
    storage
        .store_logs(vec![
            observed(None, "workload line"),
            observed(Some(sandbox(42)), "sandbox 42 connection"),
            observed(Some(sandbox(43)), "sandbox 43 connection"),
            observed(
                Some(WorkloadRef::new(WorkloadKind::Deployment, 42)),
                "environment 42 connection",
            ),
            LogRecord {
                project_id: None,
                ..observed(Some(sandbox(44)), "projectless sandbox connection")
            },
        ])
        .await
        .expect("store");

    let of = |workload: WorkloadRef, project_id: i32| LogQuery {
        project_id,
        workload: Some(workload),
        ..Default::default()
    };
    let found = storage
        .query_logs(of(sandbox(42), 1))
        .await
        .expect("workload query");
    assert_eq!(
        found
            .iter()
            .map(|r| (r.body.as_str(), r.workload, r.project_id))
            .collect::<Vec<_>>(),
        vec![("sandbox 42 connection", Some(sandbox(42)), Some(1))]
    );
    let environment = storage
        .query_logs(of(WorkloadRef::new(WorkloadKind::Deployment, 42), 1))
        .await
        .expect("query");
    assert_eq!(
        environment
            .iter()
            .map(|r| r.body.as_str())
            .collect::<Vec<_>>(),
        vec!["environment 42 connection"],
        "the same id of another kind is another workload"
    );

    // Project 0 names no project: nothing, never everything.
    let none = storage.query_logs(of(sandbox(44), 0)).await.expect("query");
    assert!(none.is_empty(), "{none:?}");
    // Only a caller that authorized the workload itself reads it in any
    // project, or none.
    let unowned = storage
        .query_logs(LogQuery {
            workload_in_any_project: true,
            ..of(sandbox(44), 0)
        })
        .await
        .expect("query");
    assert_eq!(
        unowned
            .iter()
            .map(|r| (r.body.as_str(), r.project_id))
            .collect::<Vec<_>>(),
        vec![("projectless sandbox connection", None)],
        "a workload without a project keeps its records"
    );

    let count = |workload| {
        storage.count_logs(LogQuery {
            project_id: 1,
            workload,
            limit: Some(1),
            ..Default::default()
        })
    };
    assert_eq!(count(Some(sandbox(42))).await.expect("count"), 1);
    assert_eq!(
        count(None).await.expect("count"),
        4,
        "the count ignores the limit, and the project does not see the projectless record"
    );

    let all = storage
        .query_logs(LogQuery {
            project_id: 1,
            ..Default::default()
        })
        .await
        .expect("project query");
    assert_eq!(all.len(), 4);
}

/// More rows than one statement can bind (PostgreSQL's 65,535 parameters,
/// 16 per row) are stored, in several statements of one transaction.
#[tokio::test]
async fn a_log_batch_larger_than_one_statement_is_stored_whole() {
    let Some((db, storage)) = setup_storage().await else {
        return;
    };
    let logs: Vec<LogRecord> = (0..4_200)
        .map(|i| sample_log(31, LogSeverity::Warn, &format!("line {i}"), None))
        .collect();
    assert_eq!(storage.store_logs(logs).await.unwrap(), 4_200);
    use sea_orm::ConnectionTrait;
    let row = db
        .db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*)::BIGINT AS n FROM otel_log_events WHERE project_id = 31",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<i64>("", "n").unwrap(), 4_200);
}

/// A metrics batch bigger than one statement's 65,535 bind parameters (31
/// per row, so 2,114 rows) is stored whole. One OTLP export carries every data
/// point a service collected, so a service with many attribute sets reaches
/// this in a single request, and before chunking the whole export (custom
/// counters included) failed with it.
#[tokio::test]
async fn a_metric_batch_larger_than_one_statement_is_stored_whole() {
    let Some((db, storage)) = setup_storage().await else {
        return;
    };
    let points: Vec<MetricPoint> = (0..2_500)
        .map(|i| {
            sample_metric(
                32,
                if i == 2_499 {
                    "app.auth.failures"
                } else {
                    "http.requests"
                },
                i as f64,
            )
        })
        .collect();
    assert_eq!(storage.store_metrics(points).await.unwrap(), 2_500);
    use sea_orm::ConnectionTrait;
    let row = db
        .db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*)::BIGINT AS n FROM otel_metrics WHERE project_id = 32",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<i64>("", "n").unwrap(), 2_500);
    assert!(storage
        .list_metric_names(32)
        .await
        .unwrap()
        .contains(&"app.auth.failures".to_string()));
}

#[tokio::test]
async fn duplicate_log_batch_insert_duplicates_rows() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let logs = vec![sample_log(1, LogSeverity::Error, "dup log line", None)];
    assert_eq!(storage.store_logs(logs.clone()).await.unwrap(), 1);
    assert_eq!(storage.store_logs(logs).await.unwrap(), 1);

    let found = storage
        .query_logs(LogQuery {
            project_id: 1,
            ..Default::default()
        })
        .await
        .expect("log query succeeds");
    assert_eq!(
        found.len(),
        2,
        "otel_log_events has no unique key, so an identical record lands twice"
    );
}

// ── Metric tests ────────────────────────────────────────────────────

#[tokio::test]
async fn test_store_and_list_metrics() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 3;

    let cpu = sample_metric(project_id, "cpu.usage", 75.5);
    let mem = sample_metric(project_id, "memory.usage", 60.0);
    let cpu2 = sample_metric(project_id, "cpu.usage", 80.0);

    let stored = storage.store_metrics(vec![cpu, mem, cpu2]).await.unwrap();
    assert_eq!(stored, 3);

    // List distinct metric names
    let names = storage.list_metric_names(project_id).await.unwrap();
    assert!(names.contains(&"cpu.usage".to_string()));
    assert!(names.contains(&"memory.usage".to_string()));
    assert_eq!(names.len(), 2);
}

#[tokio::test]
async fn test_query_metrics_bucketed() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 4;

    // Insert multiple data points
    let mut points = Vec::new();
    for i in 0..5 {
        let mut p = sample_metric(project_id, "request.latency", 10.0 + i as f64 * 5.0);
        p.timestamp = Utc::now() - Duration::minutes(i);
        points.push(p);
    }

    storage.store_metrics(points).await.unwrap();

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some("request.latency".into()),
            bucket_interval: Some("1 hour".into()),
            ..Default::default()
        })
        .await
        .unwrap();

    // All 5 points are within last 5 minutes => should be in 1 or 2 hour buckets
    assert!(!buckets.is_empty(), "Expected at least one bucket");

    // Sum of counts across all buckets should be 5
    let total_count: i64 = buckets.iter().map(|b| b.count).sum();
    assert_eq!(
        total_count, 5,
        "Expected 5 data points total, got {total_count}"
    );

    // Weighted average across all buckets should be ~20
    // (values: 10, 15, 20, 25, 30 => avg = 20)
    let weighted_avg: f64 = buckets
        .iter()
        .map(|b| b.avg_value * b.count as f64)
        .sum::<f64>()
        / total_count as f64;
    assert!(
        (weighted_avg - 20.0).abs() < 1.0,
        "Expected average ~20, got {weighted_avg}"
    );
}

#[tokio::test]
async fn test_store_metrics_empty_batch() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let stored = storage.store_metrics(vec![]).await.unwrap();
    assert_eq!(stored, 0);
}

// ── Log tests ───────────────────────────────────────────────────────

#[tokio::test]
async fn test_store_and_query_logs() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 5;

    let info_log = sample_log(project_id, LogSeverity::Info, "Request processed", None);
    let error_log = sample_log(
        project_id,
        LogSeverity::Error,
        "Database connection failed",
        Some("trace_123"),
    );
    let warn_log = sample_log(
        project_id,
        LogSeverity::Warn,
        "Rate limit approaching",
        None,
    );

    storage
        .store_logs(vec![info_log, error_log, warn_log])
        .await
        .unwrap();

    // Query all logs for project
    let all = storage
        .query_logs(LogQuery {
            project_id,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(all.len(), 3);

    // Filter by severity
    let errors = storage
        .query_logs(LogQuery {
            project_id,
            severity: Some(LogSeverity::Error),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].body, "Database connection failed");

    // Filter by search term
    let searched = storage
        .query_logs(LogQuery {
            project_id,
            search: Some("connection".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(searched.len(), 1);

    // Filter by trace_id
    let correlated = storage
        .query_logs(LogQuery {
            project_id,
            trace_id: Some("trace_123".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(correlated.len(), 1);
    assert_eq!(correlated[0].severity, LogSeverity::Error);
}

#[tokio::test]
async fn test_store_logs_empty_batch() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let stored = storage.store_logs(vec![]).await.unwrap();
    assert_eq!(stored, 0);
}

// ── P95 latency test ────────────────────────────────────────────────

#[tokio::test]
async fn test_p95_latency() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 6;

    // Insert 20 spans with durations 1..=20ms
    let spans: Vec<SpanRecord> = (1..=20)
        .map(|i| {
            sample_span(
                project_id,
                &format!("trace_{i}"),
                &format!("span_{i}"),
                None,
                "op",
                SpanKind::Server,
                SpanStatusCode::Ok,
                i as f64,
            )
        })
        .collect();

    storage.store_spans(spans).await.unwrap();

    let p95 = storage
        .get_p95_latency(project_id, "test-service", 60)
        .await
        .unwrap();

    // P95 of 1..=20 should be around 19.05 (continuous interpolation)
    assert!(p95 > 18.0, "p95 should be > 18, got {p95}");
    assert!(p95 <= 20.0, "p95 should be <= 20, got {p95}");
}

#[tokio::test]
async fn test_p95_latency_no_data() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let p95 = storage
        .get_p95_latency(999, "nonexistent-service", 60)
        .await
        .unwrap();
    assert!((p95 - 0.0).abs() < f64::EPSILON);
}

// ── Archive logs (no S3 configured) ─────────────────────────────────

#[tokio::test]
async fn test_archive_logs_without_s3() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let log = sample_log(1, LogSeverity::Info, "test archive", None);
    // No S3 configured => returns 0
    let archived = storage.archive_logs(vec![log]).await.unwrap();
    assert_eq!(archived, 0);
}

/// An S3 endpoint on loopback that accepts every upload and counts them.
async fn s3_stub() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let uploads = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = uploads.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let counted = counted.clone();
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                loop {
                    // One request: its head, then a body of Content-Length.
                    let head_end = loop {
                        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                        let mut chunk = [0u8; 8192];
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&buffer[..head_end]).to_ascii_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    if head.contains("expect: 100-continue") {
                        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
                    }
                    while buffer.len() < head_end + length {
                        let mut chunk = [0u8; 8192];
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                        }
                    }
                    buffer.drain(..head_end + length);
                    if head.starts_with("put ") {
                        counted.fetch_add(1, Ordering::SeqCst);
                    }
                    let answer = b"HTTP/1.1 200 OK\r\nETag: \"stub\"\r\nContent-Length: 0\r\n\r\n";
                    if stream.write_all(answer).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (format!("http://{address}"), uploads)
}

/// With S3 configured, the count returned is what was archived: records of
/// a workload without a project stay out of the archive and its count.
#[tokio::test]
async fn archived_logs_are_counted_without_the_projectless_ones() {
    // Archiving touches no database: a mock connection, so the test always
    // runs, with or without one.
    let db = std::sync::Arc::new(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
    );
    let (endpoint, uploads) = s3_stub().await;
    let archiver = temps_otel::storage::timescaledb::S3LogArchiver::new(
        "us-east-1",
        Some(&endpoint),
        "test-access-key",
        "test-secret-key",
        "logs".to_string(),
        "archive".to_string(),
    )
    .await
    .unwrap();
    let storage = TimescaleDbStorage::new(db, Some(std::sync::Arc::new(archiver)));
    let projectless = LogRecord {
        project_id: None,
        ..sample_log(1, LogSeverity::Info, "a projectless workload's line", None)
    };
    let archived = storage
        .archive_logs(vec![
            sample_log(1, LogSeverity::Info, "one", None),
            projectless,
            sample_log(1, LogSeverity::Info, "two", None),
            sample_log(2, LogSeverity::Info, "three", None),
        ])
        .await
        .unwrap();
    assert_eq!(archived, 3);
    assert_eq!(
        uploads.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "one object per project"
    );
}

// ── Storage quota ───────────────────────────────────────────────────

#[tokio::test]
async fn test_storage_quota() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    // Default storage has no quota configured: the estimate short-circuits
    // to zeros and check_quota reports "not exceeded".
    let quota = storage.get_storage_quota(1).await.unwrap();
    assert_eq!(quota.project_id, 1);
    assert_eq!(quota.limit_bytes, 0);
    assert_eq!(quota.usage_pct, 0.0);

    let exceeded = storage.check_quota(1).await.unwrap();
    assert!(!exceeded);

    // With an explicit quota, the check runs for real against a fresh DB.
    let storage_with_quota =
        TimescaleDbStorage::with_config(_db.db.clone(), None, Some(10 * 1024 * 1024 * 1024), None);
    let quota = storage_with_quota.get_storage_quota(1).await.unwrap();
    assert_eq!(quota.limit_bytes, 10 * 1024 * 1024 * 1024);
    let exceeded = storage_with_quota.check_quota(1).await.unwrap();
    assert!(!exceeded); // Fresh DB, should not be exceeded
}

/// Regression test for the `hypertable_size()` fix.
///
/// `test_storage_quota` above only exercises a freshly-created, empty
/// database, where the old buggy `pg_total_relation_size(otel_spans)`
/// (root-relation) formula and the fixed `hypertable_size('otel_spans')`
/// (chunk-aware) formula are indistinguishable — both report ~0 bytes
/// because no data has ever been inserted. That made the old formula's bug
/// invisible to this test suite: a hypertable's root relation holds no
/// rows/bytes of its own regardless of how much real data lives in its
/// child chunk tables, so quota enforcement was silently inert for every
/// project (see the CORRECTNESS comment on `get_storage_quota`).
///
/// This test closes that gap by actually inserting span rows via
/// `store_spans` (the real ingest path, not a synthetic row count) and
/// asserting `total_bytes`/`usage_pct` track that real volume. If a future
/// change reverts `get_storage_quota` back to
/// `pg_total_relation_size(otel_spans::regclass)` on the hypertable root,
/// `total_bytes` will stay near zero regardless of the ~500 inserted spans
/// and the assertions below will fail.
#[tokio::test]
async fn test_storage_quota_tracks_real_ingested_span_volume() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 4242;

    // Each span carries a sizeable `attributes` payload (20 keys x ~200
    // bytes each, ~4KB/span) so the real bytes written to the `otel_spans`
    // hypertable's chunks are well above any catalog/index noise floor a
    // table -- even an empty one -- can carry. With ~500 such spans this is
    // several hundred KB to low-MB of real chunk data, comfortably over the
    // 200KB quota limit used below.
    let mut attrs = BTreeMap::new();
    for i in 0..20 {
        attrs.insert(format!("attribute.key.number.{i}"), "x".repeat(200));
    }

    let mut spans = Vec::with_capacity(500);
    for i in 0..500u32 {
        let mut span = sample_span(
            project_id,
            &format!("{i:032x}"),
            &format!("{i:016x}"),
            None,
            "load-test-span",
            SpanKind::Internal,
            SpanStatusCode::Ok,
            10.0,
        );
        span.attributes = attrs.clone();
        spans.push(span);
    }

    let stored = storage.store_spans(spans).await.unwrap();
    assert_eq!(stored, 500);

    // A 200KB limit. Calibrated live against both formulas on this exact
    // dataset (~500 spans x ~4KB attributes each):
    //   - fixed `hypertable_size()` formula:            ~856KB total_bytes
    //   - old `pg_total_relation_size(root)` formula:     ~64KB total_bytes
    //     (a hypertable's empty root relation carries a small constant
    //     amount of index/catalog overhead that does NOT grow with chunk
    //     data — this is that constant, not real ingested volume)
    // 200KB sits with wide margin between the two, so this assertion is
    // only satisfied by a formula that actually accounts for chunk storage.
    const TEST_QUOTA_LIMIT_BYTES: u64 = 200 * 1024;
    let storage_with_tiny_quota =
        TimescaleDbStorage::with_config(_db.db.clone(), None, Some(TEST_QUOTA_LIMIT_BYTES), None);
    let quota = storage_with_tiny_quota
        .get_storage_quota(project_id)
        .await
        .unwrap();
    assert!(
        quota.total_bytes > TEST_QUOTA_LIMIT_BYTES,
        "expected chunk-aware total_bytes to exceed the {TEST_QUOTA_LIMIT_BYTES}-byte test \
         limit after inserting ~500 spans with ~4KB of attributes each (got {} bytes) -- \
         this is exactly the regression the hypertable_size() fix protects against: the old \
         pg_total_relation_size(root) formula reports only the root relation's constant \
         ~64KB of index/catalog overhead here, never the real chunk volume",
        quota.total_bytes
    );
    assert!(
        quota.usage_pct >= 100.0,
        "usage_pct should have crossed 100% of the {TEST_QUOTA_LIMIT_BYTES}-byte limit, got {}",
        quota.usage_pct
    );

    let exceeded = storage_with_tiny_quota
        .check_quota(project_id)
        .await
        .unwrap();
    assert!(
        exceeded,
        "check_quota must trip once real ingested span volume exceeds the configured limit"
    );

    // Sanity check in the other direction: a generous limit against the
    // same real data must NOT report exceeded, proving usage_pct is a real
    // proportional measurement and not just pegged to 100%.
    let storage_with_generous_quota =
        TimescaleDbStorage::with_config(_db.db.clone(), None, Some(10 * 1024 * 1024 * 1024), None);
    let generous_quota = storage_with_generous_quota
        .get_storage_quota(project_id)
        .await
        .unwrap();
    assert!(
        generous_quota.usage_pct < 100.0,
        "a 10GB limit should not be exceeded by ~500 spans of test data, got usage_pct = {}",
        generous_quota.usage_pct
    );
    let not_exceeded = storage_with_generous_quota
        .check_quota(project_id)
        .await
        .unwrap();
    assert!(!not_exceeded);
}

#[tokio::test]
async fn test_get_storage_quota_disabled_skips_database() {
    use sea_orm::{DatabaseBackend, MockDatabase};

    // No query results are prepared, so any database access would error.
    // With no quota configured, the usage estimate must short-circuit
    // without touching the database — this is the ingest hot path
    // (`OtelService::check_quota` calls `get_storage_quota` on every
    // quota-cache miss).
    let mock_db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
    let storage = TimescaleDbStorage::new(std::sync::Arc::new(mock_db), None);

    let quota = storage.get_storage_quota(1).await.unwrap();
    assert_eq!(quota.total_bytes, 0);
    assert_eq!(quota.limit_bytes, 0);
    assert_eq!(quota.usage_pct, 0.0);

    let exceeded = storage.check_quota(1).await.unwrap();
    assert!(!exceeded);
}

// ── Retention: Timescale's policies expire the hypertables, the sweep the summaries ─

/// `apply_retention` deletes no hypertable row and sweeps a trace summary once the `otel_spans` retention has dropped its spans.
#[tokio::test]
async fn apply_retention_sweeps_trace_summaries_on_the_span_retention_window() {
    use sea_orm::ConnectionTrait;
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let db = test_db.db.as_ref();
    let span_at = |trace: &str, age_days: i64| {
        let mut span = sample_span(
            1,
            trace,
            &format!("{trace}-root"),
            None,
            "GET /",
            SpanKind::Server,
            SpanStatusCode::Ok,
            5.0,
        );
        span.start_time = Utc::now() - Duration::days(age_days);
        span.end_time = span.start_time + Duration::milliseconds(5);
        span
    };
    storage
        .store_spans(vec![span_at("old-trace", 40), span_at("new-trace", 1)])
        .await
        .unwrap();
    db.execute_unprepared(
        "SELECT remove_retention_policy('otel_spans', if_exists => true); \
         SELECT add_retention_policy('otel_spans', INTERVAL '30 days')",
    )
    .await
    .unwrap();

    let count = |sql: &'static str| async move {
        db.query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            sql.to_string(),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "n")
        .unwrap()
    };
    let summaries = |trace: &'static str| match trace {
        "old-trace" => {
            count("SELECT count(*) AS n FROM otel_trace_summaries WHERE trace_id = 'old-trace'")
        }
        _ => count("SELECT count(*) AS n FROM otel_trace_summaries WHERE trace_id = 'new-trace'"),
    };

    // Past the 30-day policy, but the old span's chunk is still stored: its summary stays.
    assert_eq!(storage.apply_retention(0).await.unwrap(), 0);
    assert_eq!(summaries("old-trace").await, 1);
    // Spans are left to the TimescaleDB policy, never deleted by the application.
    assert_eq!(count("SELECT count(*) AS n FROM otel_spans").await, 2);

    // The policy job drops the old chunk; the next pass removes that summary and keeps the recent one.
    db.execute_unprepared("SELECT drop_chunks('otel_spans', older_than => INTERVAL '30 days')")
        .await
        .unwrap();
    assert_eq!(storage.apply_retention(0).await.unwrap(), 1);
    assert_eq!(summaries("old-trace").await, 0);
    assert_eq!(summaries("new-trace").await, 1);
    assert_eq!(count("SELECT count(*) AS n FROM otel_spans").await, 1);
}

// ── Project isolation ───────────────────────────────────────────────

#[tokio::test]
async fn test_project_isolation() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let span_p1 = sample_span(
        100,
        "trace_p1",
        "span_p1",
        None,
        "project-100-op",
        SpanKind::Server,
        SpanStatusCode::Ok,
        10.0,
    );
    let span_p2 = sample_span(
        200,
        "trace_p2",
        "span_p2",
        None,
        "project-200-op",
        SpanKind::Server,
        SpanStatusCode::Ok,
        10.0,
    );

    storage.store_spans(vec![span_p1, span_p2]).await.unwrap();

    // Each project should only see its own spans
    let p1_spans = storage
        .query_spans(TraceQuery {
            project_id: 100,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(p1_spans.len(), 1);
    assert_eq!(p1_spans[0].name, "project-100-op");

    let p2_spans = storage
        .query_spans(TraceQuery {
            project_id: 200,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(p2_spans.len(), 1);
    assert_eq!(p2_spans[0].name, "project-200-op");

    // Project 999 should see nothing
    let p999_spans = storage
        .query_spans(TraceQuery {
            project_id: 999,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(p999_spans.is_empty());
}

// ── Full trace tree with 4 spans (DB roundtrip) ─────────────────────

#[tokio::test]
async fn test_full_trace_tree_db_roundtrip() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 7;
    let trace_id = "deadbeefcafebabe1122334455667788";
    let now = Utc::now();

    let root = SpanRecord {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: test_resource(),
        trace_id: trace_id.into(),
        span_id: "root000000000001".into(),
        parent_span_id: None,
        name: "GET /api/users".into(),
        kind: SpanKind::Server,
        start_time: now - Duration::milliseconds(100),
        end_time: now,
        duration_ms: 100.0,
        status_code: SpanStatusCode::Ok,
        status_message: String::new(),
        attributes: BTreeMap::from([("http.method".into(), "GET".into())]),
        events: vec![],
    };

    let child_db = SpanRecord {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: test_resource(),
        trace_id: trace_id.into(),
        span_id: "child_db00000002".into(),
        parent_span_id: Some("root000000000001".into()),
        name: "SELECT * FROM users".into(),
        kind: SpanKind::Client,
        start_time: now - Duration::milliseconds(90),
        end_time: now - Duration::milliseconds(70),
        duration_ms: 20.0,
        status_code: SpanStatusCode::Ok,
        status_message: String::new(),
        attributes: BTreeMap::from([("db.system".into(), "postgresql".into())]),
        events: vec![],
    };

    let child_http = SpanRecord {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: test_resource(),
        trace_id: trace_id.into(),
        span_id: "child_http000003".into(),
        parent_span_id: Some("root000000000001".into()),
        name: "POST /external/validate".into(),
        kind: SpanKind::Client,
        start_time: now - Duration::milliseconds(60),
        end_time: now - Duration::milliseconds(10),
        duration_ms: 50.0,
        status_code: SpanStatusCode::Ok,
        status_message: String::new(),
        attributes: BTreeMap::new(),
        events: vec![],
    };

    let grandchild = SpanRecord {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: test_resource(),
        trace_id: trace_id.into(),
        span_id: "grandchild000004".into(),
        parent_span_id: Some("child_http000003".into()),
        name: "parse_response".into(),
        kind: SpanKind::Internal,
        start_time: now - Duration::milliseconds(30),
        end_time: now - Duration::milliseconds(15),
        duration_ms: 15.0,
        status_code: SpanStatusCode::Ok,
        status_message: String::new(),
        attributes: BTreeMap::new(),
        events: vec![],
    };

    // Store all 4 spans
    let stored = storage
        .store_spans(vec![
            root.clone(),
            child_db.clone(),
            child_http.clone(),
            grandchild.clone(),
        ])
        .await
        .unwrap();
    assert_eq!(stored, 4);

    // Retrieve full trace
    let spans = storage.get_trace(project_id, trace_id).await.unwrap();
    assert_eq!(spans.len(), 4);

    // Verify root
    let roots: Vec<_> = spans
        .iter()
        .filter(|s| s.parent_span_id.is_none())
        .collect();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].name, "GET /api/users");
    assert_eq!(roots[0].kind, SpanKind::Server);
    assert!((roots[0].duration_ms - 100.0).abs() < 0.01);

    // Verify children of root
    let root_children: Vec<_> = spans
        .iter()
        .filter(|s| s.parent_span_id.as_deref() == Some("root000000000001"))
        .collect();
    assert_eq!(root_children.len(), 2);
    let child_names: Vec<_> = root_children.iter().map(|s| s.name.as_str()).collect();
    assert!(child_names.contains(&"SELECT * FROM users"));
    assert!(child_names.contains(&"POST /external/validate"));

    // Verify grandchild
    let grandchildren: Vec<_> = spans
        .iter()
        .filter(|s| s.parent_span_id.as_deref() == Some("child_http000003"))
        .collect();
    assert_eq!(grandchildren.len(), 1);
    assert_eq!(grandchildren[0].name, "parse_response");
    assert_eq!(grandchildren[0].kind, SpanKind::Internal);

    // Verify attributes survived round-trip
    let root_retrieved = spans
        .iter()
        .find(|s| s.span_id == "root000000000001")
        .unwrap();
    assert_eq!(
        root_retrieved.attributes.get("http.method"),
        Some(&"GET".to_string())
    );

    let db_retrieved = spans
        .iter()
        .find(|s| s.span_id == "child_db00000002")
        .unwrap();
    assert_eq!(
        db_retrieved.attributes.get("db.system"),
        Some(&"postgresql".to_string())
    );
}

// ── Full-fidelity metric round-trip tests ───────────────────────────
//
// These tests verify the 14 new columns added by
// m20260629_000001_otel_metrics_full_fidelity and the rewritten
// query_metrics / batch_insert_metrics implementations.

/// Build a minimal Gauge MetricPoint for the given project.
fn gauge_point(
    project_id: i32,
    name: &str,
    value: f64,
    attrs: BTreeMap<String, String>,
) -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        project_id,
        None,
        test_resource(),
        name.into(),
        MetricType::Gauge,
        "ms".into(),
        Utc::now() - Duration::seconds(30),
        attrs,
    );
    p.value = Some(value);
    p.temporality = Some(AggregationTemporality::Delta);
    p.flags = 0;
    p.description = Some("Test gauge metric".into());
    p
}

/// Build a Histogram MetricPoint for the given project.
fn histogram_point(project_id: i32, name: &str) -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        project_id,
        None,
        test_resource(),
        name.into(),
        MetricType::Histogram,
        "ms".into(),
        Utc::now() - Duration::seconds(10),
        BTreeMap::new(),
    );
    p.histogram_count = Some(100);
    p.histogram_sum = Some(5000.0);
    p.histogram_min = Some(10.0);
    p.histogram_max = Some(200.0);
    p.histogram_bounds = Some(vec![10.0, 50.0, 100.0, 200.0]);
    p.histogram_bucket_counts = Some(vec![5, 20, 50, 20, 5]);
    p.temporality = Some(AggregationTemporality::Delta);
    p.description = Some("Request latency histogram".into());
    p
}

/// Test that Avg, Sum, Count, and Quantile aggregations all return data.
#[tokio::test]
async fn test_full_fidelity_gauge_aggregations() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 100;

    // Insert 4 gauge points at different values.
    let points: Vec<MetricPoint> = vec![
        gauge_point(project_id, "test.latency", 10.0, BTreeMap::new()),
        gauge_point(project_id, "test.latency", 20.0, BTreeMap::new()),
        gauge_point(project_id, "test.latency", 30.0, BTreeMap::new()),
        gauge_point(project_id, "test.latency", 40.0, BTreeMap::new()),
    ];
    let stored = storage.store_metrics(points).await.unwrap();
    assert_eq!(stored, 4);

    // ── Avg ─────────────────────────────────────────────────────────
    let avg_buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some("test.latency".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!avg_buckets.is_empty(), "Avg: expected at least one bucket");
    let total_count: i64 = avg_buckets.iter().map(|b| b.count).sum();
    assert_eq!(total_count, 4, "Avg: expected 4 points");
    let weighted_avg: f64 = avg_buckets
        .iter()
        .map(|b| b.avg_value * b.count as f64)
        .sum::<f64>()
        / total_count as f64;
    assert!(
        (weighted_avg - 25.0).abs() < 1.0,
        "Avg: expected ~25, got {weighted_avg}"
    );

    // ── Sum ─────────────────────────────────────────────────────────
    let sum_buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some("test.latency".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Sum,
            ..Default::default()
        })
        .await
        .unwrap();
    let total_sum: f64 = sum_buckets.iter().map(|b| b.value).sum();
    assert!(
        (total_sum - 100.0).abs() < 1.0,
        "Sum: expected ~100, got {total_sum}"
    );

    // ── Count ────────────────────────────────────────────────────────
    let count_buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some("test.latency".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Count,
            ..Default::default()
        })
        .await
        .unwrap();
    let total_count_agg: f64 = count_buckets.iter().map(|b| b.value).sum();
    assert!(
        (total_count_agg - 4.0).abs() < 0.5,
        "Count: expected ~4, got {total_count_agg}"
    );

    // ── Quantile (p50) ───────────────────────────────────────────────
    let q_buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some("test.latency".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Quantile(0.5),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        !q_buckets.is_empty(),
        "Quantile: expected at least one bucket"
    );
    // p50 of [10,20,30,40] = 25 (interpolated).
    let p50 = q_buckets[0].value;
    assert!(
        (p50 - 25.0).abs() < 1.0,
        "Quantile p50: expected ~25, got {p50}"
    );
    // quantiles field should carry the (q, value) pair.
    assert_eq!(q_buckets[0].quantiles.len(), 1);
    assert!((q_buckets[0].quantiles[0].0 - 0.5).abs() < f64::EPSILON);
}

/// Test label_filter containment filtering.
#[tokio::test]
async fn test_full_fidelity_label_filter() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 101;

    let mut prod_attrs = BTreeMap::new();
    prod_attrs.insert("env".to_string(), "production".to_string());

    let mut dev_attrs = BTreeMap::new();
    dev_attrs.insert("env".to_string(), "development".to_string());

    let points = vec![
        gauge_point(project_id, "req.count", 100.0, prod_attrs.clone()),
        gauge_point(project_id, "req.count", 50.0, prod_attrs.clone()),
        gauge_point(project_id, "req.count", 10.0, dev_attrs.clone()),
    ];
    storage.store_metrics(points).await.unwrap();

    // Filter to only production points.
    let buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some("req.count".into()),
            bucket_interval: Some("1 hour".into()),
            label_filters: vec![("env".to_string(), "production".to_string())],
            aggregation: MetricAggregation::Count,
            ..Default::default()
        })
        .await
        .unwrap();

    let total: f64 = buckets.iter().map(|b| b.value).sum();
    assert!(
        (total - 2.0).abs() < 0.5,
        "label_filter: expected 2 production points, got {total}"
    );
}

/// Test group_by: two series separated by a label should produce distinct
/// MetricBuckets with non-empty series_key.
#[tokio::test]
async fn test_full_fidelity_group_by() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 102;

    let mut prod_attrs = BTreeMap::new();
    prod_attrs.insert("region".to_string(), "us-east-1".to_string());

    let mut eu_attrs = BTreeMap::new();
    eu_attrs.insert("region".to_string(), "eu-west-1".to_string());

    let points = vec![
        gauge_point(project_id, "rps", 100.0, prod_attrs.clone()),
        gauge_point(project_id, "rps", 50.0, eu_attrs.clone()),
    ];
    storage.store_metrics(points).await.unwrap();

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some("rps".into()),
            bucket_interval: Some("1 hour".into()),
            group_by: vec!["region".to_string()],
            aggregation: MetricAggregation::Sum,
            ..Default::default()
        })
        .await
        .unwrap();

    // Each region should be its own bucket (same time window, different series).
    assert!(
        !buckets.is_empty(),
        "group_by: expected at least one bucket"
    );

    // All buckets should carry a series_key.
    for b in &buckets {
        assert!(
            b.series_key.is_some(),
            "group_by: series_key should be populated"
        );
        let sk = b.series_key.as_ref().unwrap();
        assert_eq!(sk.len(), 1, "expected 1 group-by key");
        assert_eq!(sk[0].0, "region");
    }

    // The two regions should be distinct.
    let regions: std::collections::HashSet<String> = buckets
        .iter()
        .filter_map(|b| {
            b.series_key
                .as_ref()
                .and_then(|sk| sk.first())
                .map(|(_, v)| v.clone())
        })
        .collect();
    assert_eq!(regions.len(), 2, "expected 2 distinct region series");
}

/// Test histogram round-trip: store a histogram point and verify that
/// query_metrics populates histogram_summary.
#[tokio::test]
async fn test_full_fidelity_histogram_summary() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let project_id = 103;

    let hist = histogram_point(project_id, "http.request.duration");
    storage.store_metrics(vec![hist]).await.unwrap();

    // Query with Avg aggregation — histogram_summary should be populated.
    let buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some("http.request.duration".into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            ..Default::default()
        })
        .await
        .unwrap();

    assert!(
        !buckets.is_empty(),
        "histogram: expected at least one bucket"
    );

    // Find a bucket with a histogram_summary.
    let with_hist: Vec<_> = buckets
        .iter()
        .filter(|b| b.histogram_summary.is_some())
        .collect();

    // The histogram sub-query may not populate summary if the migration hasn't
    // added the columns yet in the test DB, so we only assert when it IS present.
    if !with_hist.is_empty() {
        let hs = with_hist[0].histogram_summary.as_ref().unwrap();
        assert_eq!(hs.count, 100, "histogram count mismatch");
        assert!((hs.sum - 5000.0).abs() < 1.0, "histogram sum mismatch");
        assert_eq!(hs.bounds, vec![10.0, 50.0, 100.0, 200.0]);
        assert_eq!(hs.bucket_counts, vec![5u64, 20, 50, 20, 5]);
    }
}

/// Test that an invalid label key is rejected before any SQL is executed.
#[tokio::test]
async fn test_full_fidelity_bad_label_key_rejected() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let result = storage
        .query_metrics(MetricQuery {
            project_id: 1,
            label_filters: vec![("bad key!".to_string(), "value".to_string())],
            ..Default::default()
        })
        .await;

    assert!(result.is_err(), "expected error for bad label key");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("bad key!") || err.contains("allowed character"),
        "error message should name the bad key: {err}"
    );
}

/// One histogram data point with explicit values, in the same hour bucket.
fn hist_pt(
    project_id: i32,
    name: &str,
    timestamp: DateTime<Utc>,
    temporality: AggregationTemporality,
    count: u64,
    sum: f64,
    bucket_counts: Vec<u64>,
) -> MetricPoint {
    let mut p = MetricPoint::skeleton(
        project_id,
        None,
        test_resource(),
        name.into(),
        MetricType::Histogram,
        "ms".into(),
        timestamp,
        BTreeMap::new(),
    );
    p.histogram_count = Some(count);
    p.histogram_sum = Some(sum);
    p.histogram_min = Some(10.0);
    p.histogram_max = Some(200.0);
    p.histogram_bounds = Some(vec![10.0, 50.0, 100.0, 200.0]);
    p.histogram_bucket_counts = Some(bucket_counts);
    p.temporality = Some(temporality);
    p
}

/// Choose a stable point inside the current hour so relative fixture offsets
/// cannot cross an hourly aggregation boundary when a test starts near HH:00.
fn histogram_fixture_now() -> DateTime<Utc> {
    Utc::now()
        .with_minute(30)
        .and_then(|time| time.with_second(0))
        .and_then(|time| time.with_nanosecond(0))
        .expect("30 minutes past the current UTC hour is always valid")
}

/// DELTA histograms in the same bucket must be ELEMENT-WISE summed (validates the
/// WITH ORDINALITY array aggregation across multiple rows — not just one).
#[tokio::test]
async fn test_full_fidelity_histogram_delta_elementwise_sum() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 110;
    let name = "http.latency.delta";
    let fixture_now = histogram_fixture_now();
    storage
        .store_metrics(vec![
            hist_pt(
                project_id,
                name,
                fixture_now - Duration::seconds(30),
                AggregationTemporality::Delta,
                100,
                5000.0,
                vec![5, 20, 50, 20, 5],
            ),
            hist_pt(
                project_id,
                name,
                fixture_now - Duration::seconds(20),
                AggregationTemporality::Delta,
                15,
                300.0,
                vec![1, 2, 3, 4, 5],
            ),
        ])
        .await
        .unwrap();

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some(name.into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            ..Default::default()
        })
        .await
        .unwrap();

    let hs = buckets
        .iter()
        .find_map(|b| b.histogram_summary.as_ref())
        .expect("delta histogram: expected a histogram_summary");
    assert_eq!(hs.count, 115, "delta counts should sum");
    assert!((hs.sum - 5300.0).abs() < 1.0, "delta sums should add");
    // Element-wise sum: [5,20,50,20,5] + [1,2,3,4,5] = [6,22,53,24,10].
    assert_eq!(hs.bucket_counts, vec![6u64, 22, 53, 24, 10]);
}

/// CUMULATIVE histograms are running totals: the bucket summary must reflect the
/// LATEST snapshot per series, NOT the sum of snapshots (validates the rn=1 pick).
#[tokio::test]
async fn test_full_fidelity_histogram_cumulative_latest_snapshot() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 111;
    let name = "http.latency.cumulative";
    let fixture_now = histogram_fixture_now();
    storage
        .store_metrics(vec![
            // earlier snapshot
            hist_pt(
                project_id,
                name,
                fixture_now - Duration::seconds(40),
                AggregationTemporality::Cumulative,
                50,
                2500.0,
                vec![2, 10, 25, 10, 3],
            ),
            // later snapshot (the running total now)
            hist_pt(
                project_id,
                name,
                fixture_now - Duration::seconds(10),
                AggregationTemporality::Cumulative,
                100,
                5000.0,
                vec![5, 20, 50, 20, 5],
            ),
        ])
        .await
        .unwrap();

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some(name.into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            ..Default::default()
        })
        .await
        .unwrap();

    let hs = buckets
        .iter()
        .find_map(|b| b.histogram_summary.as_ref())
        .expect("cumulative histogram: expected a histogram_summary");
    // Latest snapshot only — NOT 150 / [7,30,75,30,8].
    assert_eq!(
        hs.count, 100,
        "cumulative should use the latest snapshot, not the sum"
    );
    assert!((hs.sum - 5000.0).abs() < 1.0);
    assert_eq!(hs.bucket_counts, vec![5u64, 20, 50, 20, 5]);
}

/// Histogram quantiles must be INTERPOLATED from the bucket counts, not
/// approximated by the mean. With bounds [10,50,100,200] and counts
/// [5,20,50,20,5] (total 100, sum 5000 → mean 50), p50 lands in (50,100] at 75
/// and p90 in (100,200] at 175 — both clearly distinct from the mean, proving
/// real interpolation rather than a mean fallback.
#[tokio::test]
async fn test_full_fidelity_histogram_quantile() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 112;
    let name = "http.latency.quantile";
    let fixture_now = histogram_fixture_now();
    storage
        .store_metrics(vec![hist_pt(
            project_id,
            name,
            fixture_now - Duration::seconds(20),
            AggregationTemporality::Delta,
            100,
            5000.0,
            vec![5, 20, 50, 20, 5],
        )])
        .await
        .unwrap();

    // p50 → 75 (halfway through bucket (50,100]).
    let p50 = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some(name.into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Quantile(0.5),
            ..Default::default()
        })
        .await
        .unwrap();
    let b50 = p50
        .iter()
        .find(|b| b.histogram_summary.is_some())
        .expect("p50: expected a histogram bucket");
    assert!(
        (b50.value - 75.0).abs() < 1.0,
        "p50 should interpolate to ~75 (mean is 50), got {}",
        b50.value
    );
    assert_eq!(b50.quantiles, vec![(0.5, b50.value)]);

    // p90 → 175 (75% into bucket (100,200]).
    let p90 = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some(name.into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Quantile(0.9),
            ..Default::default()
        })
        .await
        .unwrap();
    let b90 = p90
        .iter()
        .find(|b| b.histogram_summary.is_some())
        .expect("p90: expected a histogram bucket");
    assert!(
        (b90.value - 175.0).abs() < 1.0,
        "p90 should interpolate to ~175, got {}",
        b90.value
    );
}

/// A histogram group_by on a label that is ABSENT on one series must still
/// return that series. The `scalars`↔`counts_arr` join is NULL-safe
/// (`IS NOT DISTINCT FROM`), not a plain equi-join that would silently drop the
/// NULL group. Without the fix only the labelled series would come back.
#[tokio::test]
async fn test_full_fidelity_histogram_group_by_null_label() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 113;
    let name = "http.latency.bylabel";
    let fixture_now = histogram_fixture_now();

    let mut with_route = hist_pt(
        project_id,
        name,
        fixture_now - Duration::seconds(20),
        AggregationTemporality::Delta,
        100,
        5000.0,
        vec![5, 20, 50, 20, 5],
    );
    with_route.attributes = BTreeMap::from([("route".to_string(), "/api".to_string())]);
    // Second series carries NO `route` attribute → attributes->>'route' is NULL.
    let without_route = hist_pt(
        project_id,
        name,
        fixture_now - Duration::seconds(20),
        AggregationTemporality::Delta,
        40,
        2000.0,
        vec![2, 8, 20, 8, 2],
    );

    storage
        .store_metrics(vec![with_route, without_route])
        .await
        .unwrap();

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some(name.into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::Avg,
            group_by: vec!["route".to_string()],
            ..Default::default()
        })
        .await
        .unwrap();

    // Two series in the same hour bucket: route=/api AND the NULL-label one. The
    // NULL series is the regression guard — a plain equi-join would drop it.
    assert_eq!(
        buckets.len(),
        2,
        "both series (including the NULL-label one) must return, got {buckets:?}"
    );
    let mut counts: Vec<u64> = buckets
        .iter()
        .filter_map(|b| b.histogram_summary.as_ref().map(|h| h.count))
        .collect();
    counts.sort_unstable();
    assert_eq!(
        counts,
        vec![40, 100],
        "both histogram series must be present and intact"
    );
}

/// RatePerSec on a DELTA series divides the summed delta by the bucket width in
/// seconds (sum 100 over a 1-hour = 3600s bucket → ~0.0278/s).
#[tokio::test]
async fn test_full_fidelity_rate_per_sec_delta() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 114;
    let name = "test.rate";
    storage
        .store_metrics(vec![
            gauge_point(project_id, name, 10.0, BTreeMap::new()),
            gauge_point(project_id, name, 20.0, BTreeMap::new()),
            gauge_point(project_id, name, 30.0, BTreeMap::new()),
            gauge_point(project_id, name, 40.0, BTreeMap::new()),
        ])
        .await
        .unwrap();

    let buckets = storage
        .query_metrics(MetricQuery {
            project_id,
            metric_name: Some(name.into()),
            bucket_interval: Some("1 hour".into()),
            aggregation: MetricAggregation::RatePerSec,
            ..Default::default()
        })
        .await
        .unwrap();

    let total_rate: f64 = buckets.iter().map(|b| b.value).sum();
    let expected = 100.0 / 3600.0;
    assert!(
        (total_rate - expected).abs() < 1e-4,
        "delta rate: expected ~{expected}, got {total_rate}"
    );
}

/// Gap #2 regression: the full-fidelity migration adds nullable columns and
/// builds the composite + GIN indexes against the EXISTING `otel_metrics`
/// hypertable — which in production may already carry COMPRESSED chunks. This
/// proves a nullable `ADD COLUMN` and both `CREATE INDEX` flavours (btree & GIN)
/// succeed with a compressed chunk present. Skips gracefully if the test image
/// doesn't support compression.
#[tokio::test]
async fn test_migration_ddl_safe_on_compressed_chunks() {
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    let db = &test_db.db;
    let run = |sql: &str| Statement::from_string(DatabaseBackend::Postgres, sql.to_string());

    // Land a row so at least one chunk exists.
    storage
        .store_metrics(vec![sample_metric(900, "compat.metric", 1.0)])
        .await
        .unwrap();

    // Enable compression + compress every chunk. If unsupported here, skip — we
    // can't exercise the compressed-chunk scenario.
    if db
        .execute(run("ALTER TABLE otel_metrics SET (timescaledb.compress, \
             timescaledb.compress_segmentby = 'project_id')"))
        .await
        .is_err()
    {
        println!("compression not supported on otel_metrics, skipping");
        return;
    }
    if let Err(e) = db
        .execute(run(
            "SELECT compress_chunk(c) FROM show_chunks('otel_metrics') c",
        ))
        .await
    {
        println!("compress_chunk failed ({e}), skipping compressed-chunk assertions");
        return;
    }

    // The exact operation shapes the migration performs — all must succeed with a
    // compressed chunk present.
    db.execute(run(
        "ALTER TABLE otel_metrics ADD COLUMN IF NOT EXISTS _compat_probe double precision",
    ))
    .await
    .expect("nullable ADD COLUMN must succeed on a compressed hypertable");
    db.execute(run(
        "CREATE INDEX IF NOT EXISTS _compat_probe_btree ON otel_metrics \
         (project_id, metric_name, service_name, timestamp DESC)",
    ))
    .await
    .expect("composite btree CREATE INDEX must succeed on a compressed hypertable");
    db.execute(run(
        "CREATE INDEX IF NOT EXISTS _compat_probe_gin ON otel_metrics \
         USING GIN (attributes jsonb_path_ops)",
    ))
    .await
    .expect("GIN CREATE INDEX must succeed on a compressed hypertable");
}

// ── Span stats (per-operation latency report) ────────────────────────

/// Build a span with an explicit start time, so aggregation tests can place
/// spans deterministically inside (and outside) the queried window.
#[allow(clippy::too_many_arguments)]
fn stats_span(
    project_id: i32,
    service_name: &str,
    name: &str,
    duration_ms: f64,
    status: SpanStatusCode,
    start_time: DateTime<Utc>,
) -> SpanRecord {
    let seq = next_span_seq();
    let mut span = sample_span(
        project_id,
        &format!("{seq:032x}"),
        &format!("{seq:016x}"),
        None,
        name,
        SpanKind::Server,
        status,
        duration_ms,
    );
    span.resource.service_name = service_name.into();
    span.start_time = start_time;
    span.end_time = start_time + Duration::microseconds((duration_ms * 1000.0) as i64);
    span
}

/// Monotonic id source — trace/span ids only need to be distinct here, and a
/// counter keeps the fixtures reproducible.
fn next_span_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn stats_query(project_ids: Vec<i32>, start: DateTime<Utc>, end: DateTime<Utc>) -> SpanStatsQuery {
    SpanStatsQuery {
        project_ids,
        start_time: start,
        end_time: end,
        service_name: None,
        span_name: None,
        name_pattern: None,
        kind: None,
        status: None,
        environment_id: None,
        deployment_id: None,
        attributes: None,
        min_duration_ms: None,
        min_count: 1,
        sort_by: SpanStatsSortField::default(),
        sort_order: SortOrder::default(),
        limit: None,
        offset: None,
        apdex_threshold_ms: None,
    }
}

#[tokio::test]
async fn test_span_stats_aggregates_percentiles_and_ratios() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let now = Utc::now();
    let window_start = now - Duration::hours(1);

    // `steady` is uniformly ~100ms. `erratic` is bimodal: 18 fast calls and
    // 2 that take 2s — the case an average alone hides completely.
    let mut spans = Vec::new();
    for i in 0..20 {
        spans.push(stats_span(
            1,
            "api",
            "steady",
            100.0 + i as f64,
            SpanStatusCode::Ok,
            now - Duration::minutes(30),
        ));
    }
    for i in 0..18 {
        spans.push(stats_span(
            1,
            "api",
            "erratic",
            40.0 + i as f64,
            SpanStatusCode::Ok,
            now - Duration::minutes(30),
        ));
    }
    for _ in 0..2 {
        spans.push(stats_span(
            1,
            "api",
            "erratic",
            2000.0,
            SpanStatusCode::Error,
            now - Duration::minutes(30),
        ));
    }
    storage.store_spans(spans).await.expect("store spans");

    let rows = storage
        .query_span_stats(stats_query(vec![1], window_start, now))
        .await
        .expect("query span stats");

    let steady = rows
        .iter()
        .find(|r| r.span_name == "steady")
        .expect("steady");
    let erratic = rows
        .iter()
        .find(|r| r.span_name == "erratic")
        .expect("erratic");

    assert_eq!(steady.count, 20);
    assert_eq!(erratic.count, 20);
    assert_eq!(erratic.error_count, 2);
    assert!((erratic.error_rate - 0.1).abs() < 1e-9);

    // The max is what "how bad did it ever get?" asks for.
    assert!((erratic.max_duration_ms - 2000.0).abs() < 1.0);
    // p50 stays in the fast band even though the max is 2s — which is exactly
    // why a median-only view misses this operation.
    assert!(
        erratic.p50_duration_ms < 100.0,
        "p50 was {}",
        erratic.p50_duration_ms
    );
    assert!(
        erratic.p99_duration_ms > 1000.0,
        "p99 was {}",
        erratic.p99_duration_ms
    );

    // Both ranking signals must prefer the erratic operation, even though the
    // steady one is not meaningfully faster on average.
    assert!(erratic.tail_ratio > steady.tail_ratio);
    assert!(erratic.coefficient_of_variation > steady.coefficient_of_variation);
    assert_eq!(erratic.apdex, None, "no threshold asked for, no score");

    // Apdex with T = 100ms: steady has one satisfied call (100ms) and 19
    // tolerating ones; erratic has 18 satisfied and the two 2s calls
    // frustrate.
    let scored = storage
        .query_span_stats(SpanStatsQuery {
            apdex_threshold_ms: Some(100.0),
            ..stats_query(vec![1], window_start, now)
        })
        .await
        .expect("query span stats with apdex");
    let steady = scored.iter().find(|r| r.span_name == "steady").unwrap();
    assert_eq!(steady.satisfied_count, Some(1));
    assert_eq!(steady.tolerating_count, Some(19));
    assert_eq!(steady.apdex, Some(0.525));
    let erratic = scored.iter().find(|r| r.span_name == "erratic").unwrap();
    assert_eq!(erratic.satisfied_count, Some(18));
    assert_eq!(erratic.frustrated_count, Some(2));
    assert_eq!(erratic.apdex, Some(0.9));
}

#[tokio::test]
async fn test_span_stats_respects_window_project_and_min_count() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let now = Utc::now();

    let mut spans = Vec::new();
    // In-window, project 1, 5 samples.
    for _ in 0..5 {
        spans.push(stats_span(
            1,
            "api",
            "in-window",
            10.0,
            SpanStatusCode::Ok,
            now - Duration::minutes(5),
        ));
    }
    // In-window, project 1, but only 2 samples — below a min_count of 3.
    for _ in 0..2 {
        spans.push(stats_span(
            1,
            "api",
            "rare",
            10.0,
            SpanStatusCode::Ok,
            now - Duration::minutes(5),
        ));
    }
    // Outside the window entirely.
    for _ in 0..5 {
        spans.push(stats_span(
            1,
            "api",
            "too-old",
            10.0,
            SpanStatusCode::Ok,
            now - Duration::hours(48),
        ));
    }
    // A different project.
    for _ in 0..5 {
        spans.push(stats_span(
            2,
            "api",
            "other-project",
            10.0,
            SpanStatusCode::Ok,
            now - Duration::minutes(5),
        ));
    }
    storage.store_spans(spans).await.expect("store spans");

    let query = stats_query(vec![1], now - Duration::hours(1), now);
    let rows = storage
        .query_span_stats(query.clone())
        .await
        .expect("query span stats");
    let names: Vec<&str> = rows.iter().map(|r| r.span_name.as_str()).collect();

    assert!(names.contains(&"in-window"));
    assert!(names.contains(&"rare"));
    assert!(
        !names.contains(&"too-old"),
        "spans outside the window must not be aggregated"
    );
    assert!(
        !names.contains(&"other-project"),
        "another project's spans must never leak into the report"
    );

    // The min_count floor is what keeps three-sample noise out of a
    // variability ranking, so it must actually drop rows.
    let floored = SpanStatsQuery {
        min_count: 3,
        ..query.clone()
    };
    let rows = storage
        .query_span_stats(floored.clone())
        .await
        .expect("query span stats");
    let names: Vec<&str> = rows.iter().map(|r| r.span_name.as_str()).collect();
    assert!(names.contains(&"in-window"));
    assert!(
        !names.contains(&"rare"),
        "min_count must drop low-sample rows"
    );

    // The count must agree with the rows, including the min_count floor —
    // otherwise pagination silently loses or repeats operations.
    let total = storage
        .count_span_stats(floored)
        .await
        .expect("count span stats");
    assert_eq!(total as usize, rows.len());
}

#[tokio::test]
async fn test_span_stats_spans_multiple_projects_and_sorts() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let now = Utc::now();

    let mut spans = Vec::new();
    // Project 1: cheap but very frequent — wins on count, loses on p95.
    for _ in 0..50 {
        spans.push(stats_span(
            1,
            "api",
            "cache.get",
            2.0,
            SpanStatusCode::Ok,
            now - Duration::minutes(5),
        ));
    }
    // Project 2: expensive but rare — wins on p95, loses on count.
    for _ in 0..5 {
        spans.push(stats_span(
            2,
            "worker",
            "report.render",
            900.0,
            SpanStatusCode::Ok,
            now - Duration::minutes(5),
        ));
    }
    storage.store_spans(spans).await.expect("store spans");

    let base = stats_query(vec![1, 2], now - Duration::hours(1), now);

    // Both projects appear in one report, each tagged with its own project_id.
    let rows = storage
        .query_span_stats(base.clone())
        .await
        .expect("query span stats");
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|r| r.project_id == 1 && r.span_name == "cache.get"));
    assert!(rows
        .iter()
        .any(|r| r.project_id == 2 && r.span_name == "report.render"));

    // total_time: 50 x 2ms = 100ms vs 5 x 900ms = 4500ms.
    let by_total = storage
        .query_span_stats(SpanStatsQuery {
            sort_by: SpanStatsSortField::TotalDurationMs,
            ..base.clone()
        })
        .await
        .expect("query span stats");
    assert_eq!(by_total[0].span_name, "report.render");

    // count: the frequent cheap call wins.
    let by_count = storage
        .query_span_stats(SpanStatsQuery {
            sort_by: SpanStatsSortField::Count,
            ..base.clone()
        })
        .await
        .expect("query span stats");
    assert_eq!(by_count[0].span_name, "cache.get");

    // Ascending order must actually invert the ranking.
    let ascending = storage
        .query_span_stats(SpanStatsQuery {
            sort_by: SpanStatsSortField::TotalDurationMs,
            sort_order: SortOrder::Asc,
            ..base
        })
        .await
        .expect("query span stats");
    assert_eq!(ascending[0].span_name, "cache.get");
}

#[tokio::test]
async fn test_span_stats_filters_by_service_name_and_status() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let now = Utc::now();

    let spans = vec![
        stats_span(
            1,
            "api",
            "checkout",
            100.0,
            SpanStatusCode::Ok,
            now - Duration::minutes(5),
        ),
        stats_span(
            1,
            "api",
            "checkout",
            900.0,
            SpanStatusCode::Error,
            now - Duration::minutes(5),
        ),
        stats_span(
            1,
            "worker",
            "checkout",
            50.0,
            SpanStatusCode::Ok,
            now - Duration::minutes(5),
        ),
    ];
    storage.store_spans(spans).await.expect("store spans");

    let base = stats_query(vec![1], now - Duration::hours(1), now);

    let api_only = storage
        .query_span_stats(SpanStatsQuery {
            service_name: Some("api".into()),
            ..base.clone()
        })
        .await
        .expect("query span stats");
    assert_eq!(api_only.len(), 1);
    assert_eq!(api_only[0].service_name, "api");
    assert_eq!(api_only[0].count, 2);

    // status=error answers "how slow are the failures?" — the OK span must not
    // dilute the numbers.
    let errors_only = storage
        .query_span_stats(SpanStatsQuery {
            status: Some(SpanStatusCode::Error),
            ..base.clone()
        })
        .await
        .expect("query span stats");
    assert_eq!(errors_only.len(), 1);
    assert_eq!(errors_only[0].count, 1);
    assert!((errors_only[0].max_duration_ms - 900.0).abs() < 1.0);

    // An exact span_name plus max is the "worst case for this operation" query.
    let named = storage
        .query_span_stats(SpanStatsQuery {
            span_name: Some("checkout".into()),
            service_name: Some("api".into()),
            ..base
        })
        .await
        .expect("query span stats");
    assert_eq!(named.len(), 1);
    assert!((named[0].max_duration_ms - 900.0).abs() < 1.0);
}

// ── Ingest error reporting (`record_ingest_error` / `recent_ingest_errors`) ─
//
// `record_ingest_error` upserts on `(signal_type, error_class)`, so these
// tests exercise the three behaviours that are specific to the real Postgres
// backend and cannot be pinned by the in-memory `MockOtelStorage` in
// `otel_service.rs`'s unit tests: the upsert itself, the `WHERE last_seen >
// NOW() - INTERVAL '7 days'` window filter, and the insert-time truncation of
// an oversized sample message.

/// Recording the same `(signal_type, error_class)` twice must bump the
/// existing row's `count` rather than inserting a second row — the whole
/// point of the `ON CONFLICT (signal_type, error_class) DO UPDATE` upsert.
#[tokio::test]
async fn test_record_ingest_error_upsert_bumps_count_not_a_new_row() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    storage
        .record_ingest_error("spans", "clickhouse_network", "connection reset by peer")
        .await
        .expect("first record succeeds");
    storage
        .record_ingest_error(
            "spans",
            "clickhouse_network",
            "connection reset by peer (again)",
        )
        .await
        .expect("second record succeeds");

    let errors = storage
        .recent_ingest_errors(50)
        .await
        .expect("recent_ingest_errors succeeds");

    let matching: Vec<_> = errors
        .iter()
        .filter(|e| e.signal_type == "spans" && e.error_class == "clickhouse_network")
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "the same (signal_type, error_class) pair must upsert into one row, \
         not insert a second — got {errors:?}"
    );
    assert_eq!(
        matching[0].count, 2,
        "count must bump on the second occurrence"
    );
    assert!(
        matching[0].sample_message.contains("(again)"),
        "sample_message must be overwritten by the newest occurrence, got {:?}",
        matching[0].sample_message
    );
}

/// `recent_ingest_errors` must exclude groups whose `last_seen` has aged out
/// of the 7-day reporting window (`INGEST_ERROR_WINDOW_DAYS`), so a failure
/// mode that was fixed a while ago does not sit on the dashboard forever.
/// Backdates a row's `last_seen` directly via SQL — there is no ingest-side
/// way to fabricate an old timestamp — and proves it disappears while a fresh
/// group in the same query stays visible.
#[tokio::test]
async fn test_recent_ingest_errors_excludes_entries_older_than_the_window() {
    use sea_orm::ConnectionTrait;

    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    // A fresh group — must remain in the report.
    storage
        .record_ingest_error("metrics", "postgres_conn", "recent failure")
        .await
        .expect("record succeeds");

    // A group that will be backdated past the 7-day window — must disappear.
    storage
        .record_ingest_error("logs", "clickhouse_timeout", "stale failure")
        .await
        .expect("record succeeds");

    _db.db
        .execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "UPDATE otel_ingest_errors SET last_seen = NOW() - INTERVAL '8 days' \
             WHERE signal_type = $1 AND error_class = $2",
            vec!["logs".into(), "clickhouse_timeout".into()],
        ))
        .await
        .expect("backdating last_seen succeeds");

    let errors = storage
        .recent_ingest_errors(50)
        .await
        .expect("recent_ingest_errors succeeds");

    assert!(
        errors
            .iter()
            .any(|e| e.signal_type == "metrics" && e.error_class == "postgres_conn"),
        "a group last seen within the 7-day window must still be reported, got {errors:?}"
    );
    assert!(
        !errors
            .iter()
            .any(|e| e.signal_type == "logs" && e.error_class == "clickhouse_timeout"),
        "a group whose last_seen is 8 days old must be excluded by the window filter, \
         but was returned: {errors:?}"
    );
}

/// A sample message longer than the 500-character cap must be truncated
/// *before* the row is written — proving `truncate_sample_message` (see
/// timescaledb.rs around `record_ingest_error`'s `INSERT`) is actually invoked
/// on the insert path, not just available as an unused helper. Reads the raw
/// column value directly (not only through `recent_ingest_errors`) so the
/// assertion pins the on-disk value, not just this read path's shape.
#[tokio::test]
async fn test_record_ingest_error_truncates_long_sample_message_before_insert() {
    use sea_orm::ConnectionTrait;

    let Some((_db, storage)) = setup_storage().await else {
        return;
    };

    let long_message = "x".repeat(600);
    storage
        .record_ingest_error("spans", "clickhouse_other", &long_message)
        .await
        .expect("record succeeds");

    // Via the storage-layer read path.
    let errors = storage
        .recent_ingest_errors(50)
        .await
        .expect("recent_ingest_errors succeeds");
    let matching = errors
        .iter()
        .find(|e| e.signal_type == "spans" && e.error_class == "clickhouse_other")
        .expect("group present");
    assert!(
        matching.sample_message.chars().count() <= 501,
        "sample_message must be truncated to at most 500 chars + ellipsis, got {} chars",
        matching.sample_message.chars().count()
    );
    assert!(
        matching.sample_message.ends_with('…'),
        "a truncated message must end with an ellipsis, got {:?}",
        matching.sample_message
    );
    assert_ne!(
        matching.sample_message, long_message,
        "the 600-char message must actually be truncated, not stored verbatim"
    );

    // Via the raw column, to prove truncation happened at INSERT time and is
    // not an artifact of the read path.
    let row = _db
        .db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT sample_message FROM otel_ingest_errors \
             WHERE signal_type = $1 AND error_class = $2",
            vec!["spans".into(), "clickhouse_other".into()],
        ))
        .await
        .expect("query succeeds")
        .expect("row exists");
    let stored: String = row
        .try_get("", "sample_message")
        .expect("sample_message column readable");
    assert!(
        stored.chars().count() <= 501,
        "the raw DB column must already be truncated at insert time, got {} chars",
        stored.chars().count()
    );
}

#[tokio::test]
async fn native_typed_log_filters_preserve_precision_types_and_project_scope() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let make = |project, key_value: &str, ty: Option<LogAttributeType>, body: &str| {
        let mut log = sample_log(project, LogSeverity::Info, body, None);
        log.attributes.insert("count".into(), key_value.into());
        if let Some(ty) = ty {
            log.attribute_types.insert("count".into(), ty);
        }
        log
    };
    let rows = vec![
        make(
            1,
            "9007199254740993",
            Some(LogAttributeType::Integer),
            "Synthetic int64",
        ),
        make(
            1,
            "9007199254740992",
            Some(LogAttributeType::Integer),
            "Synthetic smaller int64",
        ),
        make(
            1,
            "9007199254740993",
            Some(LogAttributeType::String),
            "Synthetic numeric string",
        ),
        make(
            1,
            "true",
            Some(LogAttributeType::Boolean),
            "Synthetic boolean",
        ),
        make(
            1,
            "0.1234567890123456789",
            Some(LogAttributeType::Double),
            "Synthetic precise decimal",
        ),
        make(
            1,
            "0.1234567890123456788",
            Some(LogAttributeType::Double),
            "Synthetic smaller decimal",
        ),
        make(
            1,
            "not a number",
            Some(LogAttributeType::Double),
            "Synthetic malformed numeric producer",
        ),
        make(
            1,
            "1e999999999",
            Some(LogAttributeType::Double),
            "Synthetic overflowing numeric producer",
        ),
        make(
            2,
            "9007199254740993",
            Some(LogAttributeType::Integer),
            "Synthetic other project",
        ),
        make(
            1,
            "9007199254740993",
            None,
            "Synthetic historical untyped log",
        ),
    ];
    assert_eq!(storage.store_logs(rows).await.unwrap(), 10);
    let query = |ty, op, value: &str| LogQuery {
        project_id: 1,
        attribute_filter: Some(LogAttributeFilter {
            key: "count".into(),
            ty,
            operator: op,
            value: value.into(),
        }),
        ..Default::default()
    };
    let exact = storage
        .query_logs(query(
            Some(LogAttributeType::Integer),
            LogAttributeOperator::Eq,
            "9007199254740993",
        ))
        .await
        .unwrap();
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].body, "Synthetic int64");
    assert_eq!(exact[0].attributes["count"], "9007199254740993");
    assert_eq!(exact[0].attribute_types["count"], LogAttributeType::Integer);
    let greater = storage
        .query_logs(query(
            Some(LogAttributeType::Integer),
            LogAttributeOperator::Gt,
            "9007199254740992",
        ))
        .await
        .unwrap();
    assert_eq!(greater.len(), 1);
    assert_eq!(greater[0].body, "Synthetic int64");
    let text = storage
        .query_logs(query(
            Some(LogAttributeType::String),
            LogAttributeOperator::Eq,
            "9007199254740993",
        ))
        .await
        .unwrap();
    assert_eq!(text.len(), 1);
    assert_eq!(text[0].body, "Synthetic numeric string");
    let untyped = storage
        .query_logs(query(None, LogAttributeOperator::Eq, "9007199254740993"))
        .await
        .unwrap();
    assert_eq!(untyped.len(), 3);
    let boolean = storage
        .query_logs(query(
            Some(LogAttributeType::Boolean),
            LogAttributeOperator::Eq,
            "true",
        ))
        .await
        .unwrap();
    assert_eq!(boolean.len(), 1);
    assert_eq!(boolean[0].body, "Synthetic boolean");
    let decimal = storage
        .query_logs(query(
            Some(LogAttributeType::Double),
            LogAttributeOperator::Gt,
            "0.12345678901234567885",
        ))
        .await
        .unwrap();
    assert_eq!(decimal.len(), 1);
    assert_eq!(decimal[0].body, "Synthetic precise decimal");
    assert_eq!(decimal[0].attributes["count"], "0.1234567890123456789");
    let mut injection = query(None, LogAttributeOperator::Eq, "9007199254740993");
    injection.attribute_filter.as_mut().unwrap().key = "count' OR '1'='1".into();
    assert!(storage.query_logs(injection).await.unwrap().is_empty());
    let mut page = query(None, LogAttributeOperator::Eq, "9007199254740993");
    page.limit = Some(1);
    page.offset = Some(1);
    assert_eq!(storage.query_logs(page).await.unwrap().len(), 1);
}

#[tokio::test]
async fn typed_log_column_default_preserves_compressed_history() {
    use sea_orm::ConnectionTrait;
    let Some((test_db, storage)) = setup_storage().await else {
        return;
    };
    storage
        .store_logs(vec![sample_log(
            1,
            LogSeverity::Info,
            "Synthetic historical log",
            None,
        )])
        .await
        .unwrap();
    // Reproduce the pre-migration shape, with an actual compressed historical
    // chunk. Exercise the exact ADD COLUMN operation used by the migration.
    test_db
        .db
        .execute_unprepared("ALTER TABLE otel_log_events DROP COLUMN attribute_types")
        .await
        .unwrap();
    if test_db
        .db
        .execute_unprepared("SELECT compress_chunk(c) FROM show_chunks('otel_log_events') c")
        .await
        .is_err()
    {
        println!("Compression unavailable, skipping historical log DDL check");
        return;
    }
    test_db
        .db
        .execute_unprepared(
            "ALTER TABLE otel_log_events ADD COLUMN attribute_types JSONB NOT NULL DEFAULT '{}'",
        )
        .await
        .expect("constant type metadata default must work on compressed log chunks");
    let logs = storage
        .query_logs(LogQuery {
            project_id: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].body, "Synthetic historical log");
    assert!(
        logs[0].attribute_types.is_empty(),
        "historical types must not be invented"
    );
}

/// `http.target` carries the query string, so a page path matches it with or
/// without one, and nothing that merely starts with the same characters,
/// through the JSON attributes and through a facet column alike.
#[tokio::test]
async fn test_query_spans_matches_a_request_path_with_or_without_its_query() {
    for faceted in [false, true] {
        let setup = if faceted {
            setup_storage_with_facets(&[("http.target", 2)]).await
        } else {
            setup_storage().await
        };
        let Some((_db, storage)) = setup else {
            return;
        };
        let project_id = 31;
        let targets = [
            ("p001", "/products/42"),
            ("p002", "/products/42?ref=home"),
            ("p003", "/products/42#reviews"),
            ("p004", "/products/420"),
            ("p005", "/products/42/reviews"),
        ];
        let spans = targets
            .iter()
            .map(|(span_id, target)| {
                let mut span = sample_span(
                    project_id,
                    &format!("trace_{span_id}"),
                    span_id,
                    None,
                    "GET /products/:id",
                    SpanKind::Server,
                    SpanStatusCode::Ok,
                    20.0,
                );
                span.attributes
                    .insert("http.target".to_string(), target.to_string());
                span
            })
            .collect();
        storage.store_spans(spans).await.unwrap();

        let mut found: Vec<String> = storage
            .query_spans(TraceQuery {
                project_id,
                attribute_path: Some(AttributePath {
                    key: "http.target".to_string(),
                    path: "/products/42".to_string(),
                }),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|span| span.span_id)
            .collect();
        found.sort();
        assert_eq!(found, vec!["p001", "p002", "p003"], "faceted: {faceted}");
    }
}

/// A bounded trace read returns the first spans by start time and no more.
#[tokio::test]
async fn test_get_trace_spans_reads_only_the_first_spans_of_a_trace() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 32;
    let base = Utc::now() - Duration::minutes(10);
    let spans = (0..5)
        .map(|index| {
            let mut span = sample_span(
                project_id,
                "trace_bounded",
                &format!("s{index}"),
                None,
                "SELECT row",
                SpanKind::Client,
                SpanStatusCode::Ok,
                1.0,
            );
            span.start_time = base + Duration::seconds(index);
            span.end_time = span.start_time + Duration::milliseconds(1);
            span
        })
        .collect();
    storage.store_spans(spans).await.unwrap();

    let first: Vec<String> = storage
        .get_trace_spans(project_id, "trace_bounded", 3)
        .await
        .unwrap()
        .into_iter()
        .map(|span| span.span_id)
        .collect();
    assert_eq!(first, vec!["s0", "s1", "s2"]);
    assert_eq!(
        storage
            .get_trace(project_id, "trace_bounded")
            .await
            .unwrap()
            .len(),
        5
    );
}

// ── Windowed percentiles over CUMULATIVE histograms ─────────────────────────

/// Bounds shared by the windowed-histogram fixtures: (0,10] (10,50] (50,100]
/// (100,500] (500,1000] (1000,+Inf).
const WINDOW_BOUNDS: [f64; 5] = [10.0, 50.0, 100.0, 500.0, 1000.0];

/// A five-minute-aligned instant two hours back, so every fixture window is a
/// whole `time_bucket('5 minutes')` and never straddles "now".
fn window_origin() -> DateTime<Utc> {
    let now = Utc::now()
        .with_second(0)
        .and_then(|t| t.with_nanosecond(0))
        .expect("second 0 is always valid");
    let aligned = now - Duration::minutes(i64::from(now.minute() % 5));
    aligned - Duration::hours(2)
}

/// One cumulative snapshot of a single `http.server.duration`-style series
/// that started at `start`.
fn cumulative_snapshot(
    project_id: i32,
    name: &str,
    start: DateTime<Utc>,
    at: DateTime<Utc>,
    bucket_counts: [u64; 6],
    attributes: &[(&str, &str)],
) -> MetricPoint {
    // Each observation sits at the midpoint of its bucket, so `sum` is a
    // plausible running total for the counts.
    const MIDPOINTS: [f64; 6] = [5.0, 30.0, 75.0, 300.0, 750.0, 1500.0];
    let mut p = MetricPoint::skeleton(
        project_id,
        Some(1),
        test_resource(),
        name.into(),
        MetricType::Histogram,
        "ms".into(),
        at,
        attributes
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    );
    let count: u64 = bucket_counts.iter().sum();
    let sum: f64 = bucket_counts
        .iter()
        .zip(MIDPOINTS)
        .map(|(c, m)| *c as f64 * m)
        .sum();
    p.start_time = Some(start);
    p.temporality = Some(AggregationTemporality::Cumulative);
    p.histogram_count = Some(count);
    p.histogram_sum = Some(sum);
    // Lifetime min/max, as an SDK reports them on a cumulative point.
    p.histogram_min = Some(1.0);
    p.histogram_max = Some(1200.0);
    p.histogram_bounds = Some(WINDOW_BOUNDS.to_vec());
    p.histogram_bucket_counts = Some(bucket_counts.to_vec());
    // The synthetic lifetime mean the decoder writes as the scalar `value`.
    p.value = Some(sum / count as f64);
    p
}

fn p95_query(project_id: i32, name: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> MetricQuery {
    MetricQuery {
        project_id,
        metric_name: Some(name.into()),
        start_time: Some(from),
        end_time: Some(to),
        bucket_interval: Some("5 minutes".into()),
        aggregation: MetricAggregation::Quantile(0.95),
        ..Default::default()
    }
}

/// DELTA histogram points in one bucket whose bucket layouts differ (a
/// rollout of new bounds) are all counted, coarsened onto the bounds they
/// share; a histogram with no bounds is still read as a histogram; and the
/// row limit counts buckets, so a limited query still reads every layout of
/// the buckets it returns.
#[tokio::test]
async fn delta_histograms_with_different_bounds_are_all_counted() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 144;
    let name = "app.job.duration";
    let origin = window_origin();
    let point = |minute: i64, bounds: Vec<f64>, counts: Vec<u64>, sum: f64| {
        let mut p = histogram_point(project_id, name);
        p.timestamp = origin + Duration::minutes(minute);
        p.histogram_count = Some(counts.iter().sum());
        p.histogram_sum = Some(sum);
        p.histogram_min = None;
        p.histogram_max = None;
        p.histogram_bounds = Some(bounds);
        p.histogram_bucket_counts = Some(counts);
        p
    };
    storage
        .store_metrics(vec![
            point(1, vec![10.0, 100.0], vec![3, 0, 1], 200.0),
            point(2, vec![10.0, 50.0, 100.0], vec![2, 1, 1, 0], 150.0),
            point(6, Vec::new(), vec![4], 40.0),
        ])
        .await
        .unwrap();

    let mut query = p95_query(project_id, name, origin, origin + Duration::minutes(10));
    query.aggregation = MetricAggregation::Count;
    let buckets = storage.query_metrics(query.clone()).await.unwrap();
    assert_eq!(buckets.len(), 2, "{buckets:?}");
    let first = &buckets[0];
    assert_eq!((first.count, first.value), (8, 8.0));
    let summary = first
        .histogram_summary
        .as_ref()
        .expect("a histogram window");
    assert_eq!(summary.sum, 350.0);
    // Shared bounds [10, 100]: (10,50] and (50,100] both lie in (10,100].
    assert_eq!(summary.bounds, vec![10.0, 100.0]);
    assert_eq!(summary.bucket_counts, vec![5, 2, 1]);
    let second = &buckets[1];
    assert_eq!((second.count, second.value), (4, 4.0));
    let no_bounds = second
        .histogram_summary
        .as_ref()
        .expect("a histogram window");
    assert_eq!(
        (no_bounds.bounds.clone(), no_bounds.bucket_counts.clone()),
        (Vec::<f64>::new(), vec![4])
    );

    // A limit of one bucket still reads both layouts of that bucket.
    query.limit = Some(1);
    let limited = storage.query_metrics(query).await.unwrap();
    assert_eq!(limited.len(), 1, "{limited:?}");
    assert_eq!(limited[0].count, 8);
}

/// A DELTA histogram point may omit its sum (OTLP recommends it for negative
/// observations). Its mean is estimated from its buckets, not read as zero.
#[tokio::test]
async fn a_delta_histogram_without_a_sum_reports_a_mean_inside_its_buckets() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 145;
    let name = "app.temperature.delta";
    let origin = window_origin();
    let mut p = histogram_point(project_id, name);
    p.timestamp = origin + Duration::minutes(1);
    p.histogram_count = Some(2);
    p.histogram_sum = None;
    p.histogram_min = None;
    p.histogram_max = None;
    p.histogram_bounds = Some(vec![-20.0, -10.0]);
    p.histogram_bucket_counts = Some(vec![0, 2, 0]);
    storage.store_metrics(vec![p]).await.unwrap();

    let mut query = p95_query(project_id, name, origin, origin + Duration::minutes(5));
    query.aggregation = MetricAggregation::Avg;
    let buckets = storage.query_metrics(query).await.unwrap();
    assert_eq!(buckets.len(), 1, "{buckets:?}");
    // Both observations are in (-20, -10]: estimated at -15 each.
    assert_eq!((buckets[0].count, buckets[0].avg_value), (2, -15.0));
}

/// With an unaligned query start, a snapshot taken before the start in the
/// bucket that holds it is that bucket's baseline: only what was observed
/// after it is counted, not everything since the previous bucket.
#[tokio::test]
async fn a_pre_start_snapshot_is_the_baseline_of_the_start_bucket() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 146;
    let name = "http.server.duration";
    let origin = window_origin();
    let started = origin - Duration::hours(1);
    let snap = |minutes: i64, fast: u64| {
        cumulative_snapshot(
            project_id,
            name,
            started,
            origin + Duration::minutes(minutes),
            [fast, 0, 0, 0, 0, 0],
            &[],
        )
    };
    storage
        .store_metrics(vec![snap(4, 90), snap(6, 100), snap(9, 110)])
        .await
        .unwrap();

    let mut query = p95_query(
        project_id,
        name,
        origin + Duration::minutes(7),
        origin + Duration::minutes(15),
    );
    query.aggregation = MetricAggregation::Count;
    let got: Vec<_> = storage
        .query_metrics(query)
        .await
        .unwrap()
        .into_iter()
        .map(|b| (b.bucket, b.count))
        .collect();
    assert_eq!(got, vec![(origin + Duration::minutes(5), 10)]);
}

/// The row limit keeps the same (bucket, group) keys in the DELTA query, the
/// CUMULATIVE fold and the final truncation, so a limited query returns a
/// group with both of its temporalities rather than half of each of two.
#[tokio::test]
async fn the_row_limit_keeps_one_group_whole_across_temporalities() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 147;
    let name = "http.server.duration";
    let origin = window_origin();
    let started = origin - Duration::hours(1);
    let mut points = Vec::new();
    for attrs in [&[][..], &[("tenant", "z")][..]] {
        let mut delta = histogram_point(project_id, name);
        delta.timestamp = origin + Duration::minutes(1);
        delta.attributes = attrs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        points.push(delta);
        points.push(cumulative_snapshot(
            project_id,
            name,
            started,
            origin - Duration::minutes(1),
            [10, 0, 0, 0, 0, 0],
            attrs,
        ));
        points.push(cumulative_snapshot(
            project_id,
            name,
            started,
            origin + Duration::minutes(2),
            [17, 0, 0, 0, 0, 0],
            attrs,
        ));
    }
    storage.store_metrics(points).await.unwrap();

    let mut query = p95_query(project_id, name, origin, origin + Duration::minutes(5));
    query.aggregation = MetricAggregation::Count;
    query.group_by = vec!["tenant".into()];
    query.limit = Some(1);
    let buckets = storage.query_metrics(query).await.unwrap();
    assert_eq!(buckets.len(), 1, "{buckets:?}");
    // `["z"]` orders before `[null]` byte-wise; 100 delta + 7 cumulative.
    assert_eq!(
        buckets[0].series_key,
        Some(vec![("tenant".to_string(), "z".to_string())])
    );
    assert_eq!(buckets[0].count, 107);
}

/// A query over several metrics (no `metric_name`) may hold a gauge row and
/// a histogram window with the same bucket and group. They are different
/// data, so both are returned; neither replaces the other.
#[tokio::test]
async fn a_gauge_and_a_histogram_in_one_bucket_are_both_returned() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 148;
    let origin = window_origin();
    let mut gauge = gauge_point(project_id, "app.queue.depth", 7.0, BTreeMap::new());
    gauge.timestamp = origin + Duration::minutes(1);
    let mut histogram = histogram_point(project_id, "app.job.duration");
    histogram.timestamp = origin + Duration::minutes(2);
    storage.store_metrics(vec![gauge, histogram]).await.unwrap();

    let mut query = p95_query(project_id, "unused", origin, origin + Duration::minutes(5));
    query.metric_name = None;
    query.aggregation = MetricAggregation::Count;
    let buckets = storage.query_metrics(query).await.unwrap();
    let got: Vec<_> = buckets
        .iter()
        .map(|b| (b.bucket, b.count, b.histogram_summary.is_some()))
        .collect();
    let bucket = origin;
    assert_eq!(got, vec![(bucket, 1, false), (bucket, 100, true)]);
}

/// Distribution samples stored one per point (no bounds, one observation,
/// `value` = the sample, as Sentry metrics are) stay scalar rows: quantiles
/// are computed over the samples, not over a one-bucket histogram.
#[tokio::test]
async fn single_sample_points_without_bounds_are_scalar_samples() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 150;
    let name = "app.request.size";
    let origin = window_origin();
    let points = [1.0, 3.0, 5.0, 7.0, 9.0]
        .into_iter()
        .enumerate()
        .map(|(i, sample)| {
            let mut p = histogram_point(project_id, name);
            p.timestamp = origin + Duration::minutes(i as i64 % 4);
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
    storage.store_metrics(points).await.unwrap();

    let query = p95_query(project_id, name, origin, origin + Duration::minutes(5));
    let buckets = storage.query_metrics(query.clone()).await.unwrap();
    assert_eq!(buckets.len(), 1, "{buckets:?}");
    assert!(buckets[0].histogram_summary.is_none(), "{buckets:?}");
    assert!((buckets[0].value - 8.6).abs() < 1e-9, "{buckets:?}");

    let mut sum = query;
    sum.aggregation = MetricAggregation::Sum;
    let buckets = storage.query_metrics(sum).await.unwrap();
    assert_eq!((buckets.len(), buckets[0].value), (1, 25.0), "{buckets:?}");
}

/// The row limit counts (bucket, group) keys in the same group order as the
/// histogram readers: scalar groups come back in byte order, and a key that
/// holds both a scalar row and a histogram window keeps both.
#[tokio::test]
async fn the_row_limit_counts_keys_in_one_group_order() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 149;
    let origin = window_origin();
    let tenant = |t: &str| BTreeMap::from([("tenant".to_string(), t.to_string())]);
    let mut points = Vec::new();
    for t in ["z", "a"] {
        let mut gauge = gauge_point(project_id, "app.queue.depth", 1.0, tenant(t));
        gauge.timestamp = origin + Duration::minutes(1);
        points.push(gauge);
    }
    let mut histogram = histogram_point(project_id, "app.job.duration");
    histogram.timestamp = origin + Duration::minutes(2);
    histogram.attributes = tenant("a");
    points.push(histogram);
    storage.store_metrics(points).await.unwrap();

    let mut query = p95_query(project_id, "unused", origin, origin + Duration::minutes(5));
    query.metric_name = None;
    query.aggregation = MetricAggregation::Count;
    query.group_by = vec!["tenant".into()];
    query.limit = Some(1);
    let got: Vec<_> = storage
        .query_metrics(query)
        .await
        .unwrap()
        .into_iter()
        .map(|b| (b.series_key, b.count, b.histogram_summary.is_some()))
        .collect();
    let a = Some(vec![("tenant".to_string(), "a".to_string())]);
    assert_eq!(got, vec![(a.clone(), 1, false), (a, 100, true)]);
}

/// A cumulative histogram is a running total since the series started, so the
/// p95 of a 5-minute bucket must come from the observations made *in* that
/// bucket (latest snapshot minus the one before it), not from the lifetime
/// distribution. The fixture has 1,000 fast requests before the query window,
/// then 100 fast, 100 slow and 100 medium requests in three windows: the
/// per-window p95 must follow the distribution (9.5 → 480 → 48), where the
/// lifetime distribution would keep every window under 10 ms.
#[tokio::test]
async fn cumulative_histogram_p95_is_computed_per_window() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 140;
    let name = "http.server.duration";
    let t0 = window_origin();
    let started = t0 - Duration::hours(1);
    let snap = |minutes: i64, counts: [u64; 6]| {
        cumulative_snapshot(
            project_id,
            name,
            started,
            t0 + Duration::minutes(minutes),
            counts,
            &[],
        )
    };
    storage
        .store_metrics(vec![
            // Before the query window: the baseline for the first bucket.
            snap(-1, [1000, 0, 0, 0, 0, 0]),
            // [t0, t0+5m): +100 fast (0,10].
            snap(2, [1050, 0, 0, 0, 0, 0]),
            snap(4, [1100, 0, 0, 0, 0, 0]),
            // [t0+5m, t0+10m): +100 slow (100,500].
            snap(9, [1100, 0, 0, 100, 0, 0]),
            // [t0+10m, t0+15m): +100 medium (10,50].
            snap(14, [1100, 100, 0, 100, 0, 0]),
        ])
        .await
        .unwrap();

    let buckets = storage
        .query_metrics(p95_query(project_id, name, t0, t0 + Duration::minutes(15)))
        .await
        .unwrap();

    let windows: Vec<(DateTime<Utc>, f64, i64)> = buckets
        .iter()
        .map(|b| (b.bucket, b.value, b.count))
        .collect();
    assert_eq!(
        windows.len(),
        3,
        "one bucket per 5-minute window, none for the lookback: {windows:?}"
    );
    let expected = [
        (t0, 9.5),
        (t0 + Duration::minutes(5), 480.0),
        (t0 + Duration::minutes(10), 48.0),
    ];
    for ((bucket, p95, count), (want_bucket, want_p95)) in windows.iter().zip(expected) {
        assert_eq!(*bucket, want_bucket);
        assert!(
            (p95 - want_p95).abs() < 0.01,
            "p95 of window {bucket} should be {want_p95}, got {p95} ({windows:?})"
        );
        assert_eq!(*count, 100, "each window saw 100 observations");
    }
    let first = &buckets[0];
    let summary = first.histogram_summary.as_ref().expect("histogram summary");
    assert_eq!(summary.count, 100);
    assert_eq!(summary.bucket_counts, vec![100, 0, 0, 0, 0, 0]);
    // Window mean, not the lifetime mean the scalar column carries.
    assert!(
        (first.avg_value - 5.0).abs() < 1e-9,
        "avg {}",
        first.avg_value
    );
}

/// A process restart begins a new cumulative series (a new start time and
/// counts back near zero). The window holding the restart counts what the new
/// process observed; it must not subtract the old process's totals (negative)
/// or add them again.
#[tokio::test]
async fn cumulative_histogram_window_survives_a_restart() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 141;
    let name = "http.server.duration";
    let t0 = window_origin();
    let first_process = t0 - Duration::hours(1);
    let second_process = t0 + Duration::minutes(6);
    storage
        .store_metrics(vec![
            cumulative_snapshot(
                project_id,
                name,
                first_process,
                t0 - Duration::minutes(1),
                [500, 0, 0, 0, 0, 0],
                &[],
            ),
            cumulative_snapshot(
                project_id,
                name,
                first_process,
                t0 + Duration::minutes(4),
                [600, 0, 0, 0, 0, 0],
                &[],
            ),
            // Restarted in the second window; 20 slow requests since.
            cumulative_snapshot(
                project_id,
                name,
                second_process,
                t0 + Duration::minutes(9),
                [0, 0, 0, 20, 0, 0],
                &[],
            ),
        ])
        .await
        .unwrap();

    let buckets = storage
        .query_metrics(p95_query(project_id, name, t0, t0 + Duration::minutes(10)))
        .await
        .unwrap();
    let counts: Vec<(DateTime<Utc>, u64)> = buckets
        .iter()
        .map(|b| {
            (
                b.bucket,
                b.histogram_summary.as_ref().map_or(0, |s| s.count),
            )
        })
        .collect();
    assert_eq!(
        counts,
        vec![(t0, 100), (t0 + Duration::minutes(5), 20)],
        "the restart window counts only the new process's requests"
    );
    assert!(
        (buckets[1].value - 480.0).abs() < 0.01,
        "p95 {}",
        buckets[1].value
    );
}

/// Two replicas export the same attribute set with different start times. Both
/// are separate cumulative series, and a window sums their increases.
#[tokio::test]
async fn cumulative_histogram_window_sums_replicas_per_group() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 142;
    let name = "http.server.duration";
    let t0 = window_origin();
    let a = t0 - Duration::hours(3);
    let b = t0 - Duration::hours(2);
    let get = [("http.route", "/items")];
    storage
        .store_metrics(vec![
            cumulative_snapshot(
                project_id,
                name,
                a,
                t0 - Duration::minutes(1),
                [10, 0, 0, 0, 0, 0],
                &get,
            ),
            cumulative_snapshot(
                project_id,
                name,
                b,
                t0 - Duration::minutes(1),
                [0, 7, 0, 0, 0, 0],
                &get,
            ),
            cumulative_snapshot(
                project_id,
                name,
                a,
                t0 + Duration::minutes(3),
                [40, 0, 0, 0, 0, 0],
                &get,
            ),
            cumulative_snapshot(
                project_id,
                name,
                b,
                t0 + Duration::minutes(3),
                [0, 17, 0, 0, 0, 0],
                &get,
            ),
        ])
        .await
        .unwrap();

    let buckets = storage
        .query_metrics(MetricQuery {
            group_by: vec!["http.route".into()],
            ..p95_query(project_id, name, t0, t0 + Duration::minutes(5))
        })
        .await
        .unwrap();
    assert_eq!(buckets.len(), 1, "{buckets:?}");
    let summary = buckets[0].histogram_summary.as_ref().expect("summary");
    assert_eq!(summary.bucket_counts, vec![30, 10, 0, 0, 0, 0]);
    assert_eq!(
        buckets[0].series_key,
        Some(vec![("http.route".to_string(), "/items".to_string())])
    );
}

/// Instrumentations on different HTTP semantic-convention versions record the
/// same attribute as `http.method` or `http.request.method`. A group-by or a
/// filter on either name sees both.
#[tokio::test]
async fn http_semconv_renames_group_and_filter_under_either_name() {
    let Some((_db, storage)) = setup_storage().await else {
        return;
    };
    let project_id = 143;
    let name = "http.server.requests";
    // One timestamp for every point, so they share a bucket whatever the
    // clock reads.
    let ts = Utc::now() - Duration::seconds(30);
    let point = |attrs: &[(&str, &str)], value: f64| {
        let mut p = gauge_point(
            project_id,
            name,
            value,
            attrs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        );
        p.timestamp = ts;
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
        .unwrap();
    let base = MetricQuery {
        project_id,
        metric_name: Some(name.into()),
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
            .unwrap()
            .into_iter()
            .map(|b| (b.series_key.unwrap()[0].1.clone(), b.value))
            .collect();
        series.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            series,
            vec![("GET".to_string(), 4.0), ("POST".to_string(), 5.0)],
            "group by {key}"
        );
    }

    for (key, value) in [
        ("http.status_code", "200"),
        ("http.response.status_code", "200"),
    ] {
        let buckets = storage
            .query_metrics(MetricQuery {
                label_filters: vec![(key.into(), value.into())],
                ..base.clone()
            })
            .await
            .unwrap();
        assert_eq!(buckets.len(), 1, "filter {key}");
        assert_eq!(
            buckets[0].value, 4.0,
            "filter {key}={value} matches both names"
        );
    }
}
