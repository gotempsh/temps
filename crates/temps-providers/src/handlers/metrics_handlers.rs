// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! HTTP handlers for the unified metrics API.
//!
//! Exposes time-series metric queries, latest-value lookups, and alert-rule
//! CRUD for external services, deployments, and nodes.  All endpoints require
//! standard bearer-token authentication via [`RequireAuth`] and check the
//! appropriate read/write permissions.
//!
//! # Route layout
//!
//! ```text
//! GET  /external-services/{id}/metrics            — range query (gauge + counter)
//! GET  /external-services/{id}/metrics/latest     — latest values for all metrics
//! GET  /external-services/{id}/metrics/alert-rules
//! POST /external-services/{id}/metrics/alert-rules
//! PUT  /external-services/{id}/metrics/alert-rules/{rule_id}
//! DEL  /external-services/{id}/metrics/alert-rules/{rule_id}
//! PATCH /external-services/{id}/metrics/enable
//!
//! GET  /deployments/{id}/metrics
//! GET  /deployments/{id}/metrics/latest
//! PATCH /deployments/{id}/metrics/enable
//!
//! GET  /nodes/{id}/metrics
//! GET  /nodes/{id}/metrics/disk-health
//! ```
//!
//! The `range` query param accepts `"1h"` | `"6h"` | `"24h"` | `"7d"`.
//! No histogram buckets are collected for these metrics, so a range query
//! cannot compute a quantile; a request that sends `percentile` is refused
//! (see [`resolve_range_window`]). A percentile that is recorded is a series
//! of its own, such as `proxy.request_duration_p95_ms`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, patch, put},
    Extension, Json, Router,
};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};
use temps_auth::Permission;
use temps_auth::{permission_guard, RequireAuth};
use temps_core::{
    error_builder::{bad_request, forbidden, internal_server_error, not_found, ErrorBuilder},
    problemdetails::{PermissionDenialKind, Problem},
    AuditContext, RequestMetadata, UtcDateTime,
};
use temps_entities::{external_services, monitoring_alert_rules};
use temps_metrics::{
    duration_to_step, is_monotonic_counter, range_to_step, LatestByLabelQuery, LatestQuery,
    RangeQuery, SourceKind,
};
use tracing::{error, info};
use utoipa::{IntoParams, OpenApi, ToSchema};

use super::audit::{NodeAlertRuleCreatedAudit, NodeAlertRuleDeletedAudit};
use super::types::AppState;
use crate::alert_rule_service::{
    insert_alert_rule_within_limit, AlertRuleCreateError, MAX_ALERT_RULES_PER_SERVICE,
};
use crate::node_alert_rule_service::{
    NewNodeAlertRule, NodeAlertRuleChanges, NodeAlertRuleError, NodeAlertRuleService,
};

// `is_monotonic_counter` / `range_to_step` live in `temps_metrics` (shared
// with the deployment container metrics handlers) — imported below.

// ---------------------------------------------------------------------------
// Helper: Prometheus-compatible histogram_quantile (linear interpolation).
// ---------------------------------------------------------------------------

/// Compute a histogram quantile via linear interpolation (same algorithm as
/// Prometheus `histogram_quantile()`).
///
/// Test-only until `MetricsStore::query_range_histogram()` lands (tracked in
/// issue #12); move it out of `cfg(test)` when a handler needs it.
#[cfg(test)]
fn histogram_quantile(q: f64, bounds: &[f64], counts: &[u64]) -> f64 {
    if bounds.is_empty() || counts.is_empty() {
        return f64::NAN;
    }

    let total: u64 = counts.iter().sum();
    if total == 0 {
        return f64::NAN;
    }

    let target = q * total as f64;
    let mut cumulative = 0u64;

    for (i, &count) in counts.iter().enumerate() {
        cumulative += count;
        if cumulative as f64 >= target {
            // Linear interpolation within this bucket.
            let lower_bound = if i == 0 { 0.0_f64 } else { bounds[i - 1] };
            let upper_bound = bounds[i];
            let lower_count = cumulative - count;
            let fraction = if count == 0 {
                0.0
            } else {
                (target - lower_count as f64) / count as f64
            };
            return lower_bound + fraction * (upper_bound - lower_bound);
        }
    }

    // All counts exhausted — return the last bound as the maximum.
    *bounds.last().unwrap_or(&f64::NAN)
}

// ---------------------------------------------------------------------------
// Request / response DTOs
// ---------------------------------------------------------------------------

/// Query params for range metric queries.
#[derive(Debug, Deserialize, ToSchema, IntoParams)]
pub struct MetricsRangeQuery {
    /// Metric name, e.g. `"pg.connections_active"`.
    pub metric: String,
    /// Time window: `"1h"` | `"6h"` | `"24h"` | `"7d"`.
    /// Ignored when `start_time` and `end_time` are both set.
    #[serde(default = "default_range")]
    pub range: String,
    /// Not supported, and not part of the documented API: no histogram
    /// buckets are collected for these metrics. Read only so a request that
    /// sends it is refused with the reason instead of silently answered with
    /// the plain series.
    #[param(ignore)]
    #[schema(ignore)]
    pub percentile: Option<f64>,
    /// Explicit window start (ISO 8601). Must be paired with `end_time`.
    #[param(value_type = Option<String>, example = "2026-08-13T00:00:00Z")]
    #[schema(value_type = Option<String>)]
    pub start_time: Option<UtcDateTime>,
    /// Explicit window end (ISO 8601). Must be paired with `start_time`.
    #[param(value_type = Option<String>, example = "2026-08-13T12:00:00Z")]
    #[schema(value_type = Option<String>)]
    pub end_time: Option<UtcDateTime>,
}

fn default_range() -> String {
    "1h".to_string()
}

/// Resolve `(from, to, step)` from either an explicit `[start_time, end_time]`
/// pair or a preset `range`. Explicit bounds win when both are present.
///
/// `step` is always server-derived via `duration_to_step` — callers cannot
/// request 1-minute buckets over a 7-day window.
fn resolve_range_window(
    params: &MetricsRangeQuery,
) -> Result<(DateTime<Utc>, DateTime<Utc>, Duration), Problem> {
    if let Some(percentile) = params.percentile {
        return Err(bad_request()
            .detail(format!(
                "The percentile query parameter is not supported (percentile={percentile}, \
                 metric '{}'): no histogram buckets are collected for service, deployment or \
                 node metrics, so a quantile cannot be computed from them. A percentile that is \
                 recorded is a metric of its own (for example proxy.request_duration_p95_ms); \
                 query it by name without percentile.",
                params.metric
            ))
            .build());
    }
    match (params.start_time, params.end_time) {
        (Some(start), Some(end)) => {
            if start >= end {
                return Err(bad_request()
                    .detail("start_time must be before end_time")
                    .build());
            }
            let span = end - start;
            let max = Duration::days(temps_core::time_window::MAX_WINDOW_DAYS);
            if span > max {
                return Err(bad_request()
                    .detail(format!(
                        "Requested time range spans {} days, which exceeds the {}-day maximum for this endpoint. Older data is still available — request it {} days at a time by moving start_time/end_time back.",
                        span.num_days().max(1),
                        temps_core::time_window::MAX_WINDOW_DAYS,
                        temps_core::time_window::MAX_WINDOW_DAYS
                    ))
                    .build());
            }
            Ok((start, end, duration_to_step(span)))
        }
        (None, None) => {
            let (window, step) = range_to_step(&params.range);
            let now = Utc::now();
            Ok((now - window, now, step))
        }
        _ => Err(bad_request()
            .detail("start_time and end_time must both be provided")
            .build()),
    }
}

/// A single `(timestamp, value)` data point in a metric series.
#[derive(Debug, Serialize, ToSchema)]
pub struct MetricDataPoint {
    /// ISO 8601 timestamp with `Z` suffix.
    pub time: String,
    /// Metric value at this bucket. `null` when no sample landed in the
    /// bucket (the sampler, or the server, was not running), so charts break
    /// the line instead of interpolating across the outage. Per-interval
    /// request counters read `0` instead: no sample there means no traffic.
    /// Every bucket of a window up to 7 days is present.
    pub value: Option<f64>,
}

/// Request body to toggle metric collection for an external service.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ToggleServiceMetricsRequest {
    /// Whether to enable (`true`) or disable (`false`) metric collection.
    pub enabled: bool,
}

/// Request body to toggle OTLP metric ingestion for a deployment.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ToggleDeploymentMetricsRequest {
    /// Whether to enable (`true`) or disable (`false`) metric ingestion.
    pub enabled: bool,
    /// Prometheus scrape port (optional).
    pub port: Option<u16>,
    /// Prometheus scrape path (optional, defaults to `/metrics`).
    pub path: Option<String>,
}

/// Wire representation of a monitoring alert rule.
///
/// Registered under a domain-prefixed OpenAPI schema name to avoid colliding
/// with `temps-error-tracking`'s unrelated `AlertRuleResponse` (utoipa keys
/// schemas by their bare struct name, so without `as = ...` the last crate to
/// register would silently shadow this one in the merged spec / generated SDK).
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[schema(as = ServiceAlertRuleResponse)]
pub struct AlertRuleResponse {
    pub id: i32,
    pub service_id: Option<i32>,
    pub deployment_id: Option<i32>,
    /// Node the rule is scoped to. `0` is the synthetic control-plane node
    /// (see `CONTROL_PLANE_NODE_ID`), which owns the `proxy.*` and `node.*`
    /// rules. Exactly one of `service_id`/`deployment_id`/`node_id` is set.
    pub node_id: Option<i32>,
    pub name: String,
    pub metric_name: String,
    pub threshold: f64,
    pub comparator: String,
    pub severity: String,
    pub for_duration_secs: i32,
    pub enabled: bool,
    pub silenced_until: Option<String>,
}

impl From<monitoring_alert_rules::Model> for AlertRuleResponse {
    fn from(m: monitoring_alert_rules::Model) -> Self {
        Self {
            id: m.id,
            service_id: m.service_id,
            deployment_id: m.deployment_id,
            node_id: m.node_id,
            name: m.name,
            metric_name: m.metric_name,
            threshold: m.threshold,
            comparator: m.comparator,
            severity: m.severity,
            for_duration_secs: m.for_duration_secs,
            enabled: m.enabled,
            silenced_until: m.silenced_until.map(|t| t.to_rfc3339()),
        }
    }
}

/// Request body for creating an alert rule on an external service.
///
/// Domain-prefixed schema name — see [`AlertRuleResponse`] for why.
#[derive(Debug, Deserialize, ToSchema)]
#[schema(as = ServiceCreateAlertRuleRequest)]
pub struct CreateAlertRuleRequest {
    pub name: String,
    pub metric_name: String,
    pub threshold: f64,
    /// One of `>`, `<`, `>=`, `<=`.
    pub comparator: String,
    /// `"warning"` or `"critical"`.
    pub severity: String,
    /// Seconds the breach must persist before the alarm fires (0 = immediate).
    #[serde(default)]
    pub for_duration_secs: i32,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

/// Request body for updating an existing alert rule.
///
/// Domain-prefixed schema name — see [`AlertRuleResponse`] for why.
#[derive(Debug, Deserialize, ToSchema)]
#[schema(as = ServiceUpdateAlertRuleRequest)]
pub struct UpdateAlertRuleRequest {
    pub name: Option<String>,
    pub metric_name: Option<String>,
    pub threshold: Option<f64>,
    pub comparator: Option<String>,
    pub severity: Option<String>,
    pub for_duration_secs: Option<i32>,
    pub enabled: Option<bool>,
}

/// Request body for creating a resource alert on a node.
///
/// A rule watches a usage percentage (`node.cpu_percent`, `node.memory_percent`,
/// `node.disk_percent`; `threshold` 0-100) or a disk-health metric
/// (`node.raid_degraded`, `node.disk_wear_percent`, `node.disk_media_errors`;
/// `threshold` 0 or more). A node has at most one rule per metric.
#[derive(Debug, Deserialize, ToSchema)]
#[schema(as = NodeCreateAlertRuleRequest)]
pub struct CreateNodeAlertRuleRequest {
    pub name: String,
    /// One of the usage percentages or disk-health metrics listed above.
    pub metric_name: String,
    /// 0-100 for a usage percentage; 0 or more for a disk-health metric.
    pub threshold: f64,
    /// One of `>`, `<`, `>=`, `<=`.
    pub comparator: String,
    /// `"warning"` or `"critical"`.
    pub severity: String,
    /// Seconds the breach must persist before the alarm fires (0 = immediate).
    #[serde(default)]
    pub for_duration_secs: i32,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// External Services — metric range query
// ---------------------------------------------------------------------------

/// Fetch a time-series range for a single metric on an external service.
#[utoipa::path(
    get,
    path = "/external-services/{id}/metrics",
    operation_id = "ExternalServiceMetricsGetRange",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "External service ID"),
        MetricsRangeQuery,
    ),
    responses(
        (status = 200, description = "Metric time series data points", body = Vec<MetricDataPoint>),
        (status = 400, description = "Invalid query parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_service_metrics_range(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Query(params): Query<MetricsRangeQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    // SECURITY(metrics-security-6): verify the service belongs to the caller
    // before returning any metric data.
    assert_service_owned_by_caller(id, &auth, &state).await?;

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    let (from, to, step) = resolve_range_window(&params)?;

    let query = RangeQuery {
        source_kind: SourceKind::Database,
        source_id: id,
        monotonic: is_monotonic_counter(&params.metric),
        name: params.metric.clone(),
        from,
        to,
        step,
    };

    let points = store.query_range_filled(query).await.map_err(|e| {
        error!(service_id = id, metric = %params.metric, error = %e, "Failed to query metric range");
        internal_server_error()
            .detail(format!("Failed to query metrics: {}", e))
            .build()
    })?;

    let response: Vec<MetricDataPoint> = points
        .into_iter()
        .map(|(ts, v)| MetricDataPoint {
            time: ts.to_rfc3339(),
            value: v,
        })
        .collect();

    Ok((StatusCode::OK, Json(response)))
}

// ---------------------------------------------------------------------------
// External Services — latest values
// ---------------------------------------------------------------------------

/// Fetch the most-recent value for every tracked metric on an external service.
#[utoipa::path(
    get,
    path = "/external-services/{id}/metrics/latest",
    operation_id = "ExternalServiceMetricsGetLatest",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "External service ID"),
    ),
    responses(
        (status = 200, description = "Map of metric name to latest value", body = HashMap<String, f64>),
        (status = 401, description = "Unauthorized"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_service_metrics_latest(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    // SECURITY(metrics-security-6): verify the service belongs to the caller.
    assert_service_owned_by_caller(id, &auth, &state).await?;

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    // Check that metrics are enabled for this specific service.
    let service = external_services::Entity::find_by_id(id)
        .one(state.db.as_ref())
        .await
        .map_err(|e| internal_server_error().detail(e.to_string()).build())?
        .ok_or_else(|| not_found().detail("Service not found").build())?;

    if !service.metrics_enabled {
        return Err(ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this service")
            .build());
    }

    // Empty names list → the store returns all known metrics for this source.
    let query = LatestQuery {
        source_kind: SourceKind::Database,
        source_id: id,
        names: vec![],
    };

    let values = store.query_latest(query).await.map_err(|e| {
        error!(service_id = id, error = %e, "Failed to query latest metrics");
        internal_server_error()
            .detail(format!("Failed to query latest metrics: {}", e))
            .build()
    })?;

    Ok((StatusCode::OK, Json(values)))
}

/// Freshness status: when metrics were last received for this service.
#[derive(Debug, Serialize, ToSchema)]
pub struct MetricsStatusResponse {
    /// ISO 8601 timestamp of the most recent metric row, or null if none yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_received_at: Option<String>,
}

/// Return the freshness status (last-received timestamp) for a service.
///
/// Cheap O(1) lookup against `service_metrics_status` — used by the UI to show
/// "last received at …" without scanning the metrics hypertable.
#[utoipa::path(
    get,
    path = "/external-services/{id}/metrics/status",
    operation_id = "ExternalServiceMetricsStatus",
    tag = "Metrics",
    params(("id" = i32, Path, description = "External service ID")),
    responses(
        (status = 200, description = "Metrics freshness status", body = MetricsStatusResponse),
        (status = 503, description = "Metrics not available"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_service_metrics_status(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    assert_service_owned_by_caller(id, &auth, &state).await?;

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    let last = store
        .latest_timestamp(SourceKind::Database, id)
        .await
        .map_err(|e| {
            error!(service_id = id, error = %e, "Failed to query metrics status");
            internal_server_error()
                .detail(format!("Failed to query metrics status: {}", e))
                .build()
        })?;

    Ok((
        StatusCode::OK,
        Json(MetricsStatusResponse {
            last_received_at: last.map(|t| t.to_rfc3339()),
        }),
    ))
}

/// Per-database metric values for a Postgres or MariaDB service.
///
/// A Postgres or MariaDB instance can host many databases (some unrelated to
/// this service). The collector records one series per database — labelled
/// `datname` for Postgres, `schema` for MariaDB; this groups the latest value
/// of each of the engine's per-database metrics by database so the UI can
/// render a "Databases" breakdown table instead of one collapsed number.
#[derive(Debug, Serialize, ToSchema)]
pub struct DatabaseMetricsRow {
    /// Database name: the `datname` of a Postgres database, or the schema
    /// name of a MariaDB database.
    pub database: String,
    /// Latest value of each of the engine's per-database metrics for this
    /// database, keyed by metric name (e.g. `{"pg.database_size_bytes":
    /// 7943871, "pg.cache_hit_ratio": 0.99}` for Postgres, or
    /// `{"mariadb.database_size_bytes": 1589248, "mariadb.tables": 3}` for
    /// MariaDB). A metric that has not been reported is absent.
    pub metrics: HashMap<String, f64>,
}

/// Response for the per-database metrics breakdown.
#[derive(Debug, Serialize, ToSchema)]
pub struct DatabaseMetricsResponse {
    /// One entry per database, largest first by the engine's
    /// `*.database_size_bytes` metric (ties broken by name) so the biggest
    /// database leads the table. Empty when the service's engine has no
    /// per-database series (for example Redis or S3) or nothing has been
    /// scraped yet. The MariaDB collector labels at most the 100 largest
    /// schemas per scrape; the response covers the latest lookback window, so
    /// during schema churn it can briefly include schemas from an earlier
    /// scrape as well.
    pub databases: Vec<DatabaseMetricsRow>,
}

/// Metrics surfaced per database in the breakdown, in display order.
/// All are gauges/counters that `pg_stat_database` / `pg_database_size` emit
/// once per `datname`.
// Must stay in sync with the web `PG_PER_DATABASE_GROUPS` list in
// ServiceMonitoring.tsx — every metric the per-database section displays has to
// be requested here, or the UI shows "—" for the missing ones.
// `pg.cache_blocks_accessed_15m` is not a tile: the UI reads it to show the cache
// hit ratio as empty when the same scrape's 15-minute window saw no block
// access (the latest stored ratio can be older than that window).
const PG_PER_DATABASE_METRICS: &[&str] = &[
    "pg.database_size_bytes",
    "pg.cache_hit_ratio",
    "pg.cache_blocks_accessed_15m",
    "pg.tuple_fetch_ratio",
    "pg.commits_total",
    "pg.rollbacks_total",
    "pg.deadlocks_total",
    "pg.temp_files_total",
    "pg.temp_bytes_total",
    "pg.tuples_inserted_total",
    "pg.tuples_updated_total",
    "pg.tuples_deleted_total",
];

// Per-schema series of the MariaDB collector (`temps_metrics::collector::
// mariadb`). Must stay in sync with the web `MARIADB_PER_DATABASE_GROUPS` list
// in web/src/lib/mariadb-metrics.ts.
const MARIADB_PER_DATABASE_METRICS: &[&str] = &[
    "mariadb.database_size_bytes",
    "mariadb.data_size_bytes",
    "mariadb.index_size_bytes",
    "mariadb.data_free_bytes",
    "mariadb.tables",
    "mariadb.rows_estimated",
];

/// Where an engine's collector records per-database series.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PerDatabaseLayout {
    /// Label carrying the database name.
    label_key: &'static str,
    metrics: &'static [&'static str],
    /// Metric the breakdown is sorted by, largest first.
    size_metric: &'static str,
}

/// The per-database layout of `service_type`, or `None` when its collector
/// records no per-database series.
fn per_database_layout(service_type: &str) -> Option<PerDatabaseLayout> {
    match service_type.trim().to_ascii_lowercase().as_str() {
        "postgres" => Some(PerDatabaseLayout {
            label_key: "datname",
            metrics: PG_PER_DATABASE_METRICS,
            size_metric: "pg.database_size_bytes",
        }),
        // MariaDB calls databases schemas; one series per schema.
        "mariadb" => Some(PerDatabaseLayout {
            label_key: "schema",
            metrics: MARIADB_PER_DATABASE_METRICS,
            size_metric: "mariadb.database_size_bytes",
        }),
        _ => None,
    }
}

/// Return the latest per-database metric values for a Postgres or MariaDB
/// service.
///
/// Postgres: groups `pg_stat_database` and size metrics by `datname` (size,
/// cache-hit ratio, commits, tuple activity). MariaDB: groups storage metrics
/// by schema (data, index and free-space size, table count, estimated rows).
/// The UI shows this as a breakdown table instead of collapsing every database
/// into one value. Engines without per-database series get an empty list
/// while the metrics store is available; without it the endpoint returns 503.
#[utoipa::path(
    get,
    path = "/external-services/{id}/metrics/by-database",
    operation_id = "ExternalServiceMetricsByDatabase",
    tag = "Metrics",
    params(("id" = i32, Path, description = "External service ID")),
    responses(
        (status = 200, description = "Per-database metric breakdown; empty for engines without per-database series", body = DatabaseMetricsResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "External service not found"),
        (status = 503, description = "Metrics not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_service_metrics_by_database(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    assert_service_owned_by_caller(id, &auth, &state).await?;

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    let service = state
        .external_service_manager
        .get_service(id)
        .await
        .map_err(|e| match e {
            crate::services::ExternalServiceError::ServiceNotFound { .. } => not_found()
                .detail(format!("External service {} not found", id))
                .build(),
            other => {
                error!(service_id = id, error = %other, "Failed to load service for per-database metrics");
                internal_server_error()
                    .detail(format!(
                        "Failed to load external service {} for per-database metrics: {}",
                        id, other
                    ))
                    .build()
            }
        })?;
    let Some(layout) = per_database_layout(&service.service_type) else {
        return Ok((
            StatusCode::OK,
            Json(DatabaseMetricsResponse {
                databases: Vec::new(),
            }),
        ));
    };

    let rows = store
        .query_latest_by_label(LatestByLabelQuery {
            source_kind: SourceKind::Database,
            source_id: id,
            names: layout.metrics.iter().map(|s| s.to_string()).collect(),
            label_key: layout.label_key.to_string(),
        })
        .await
        .map_err(|e| {
            error!(service_id = id, error = %e, "Failed to query per-database metrics");
            internal_server_error()
                .detail(format!("Failed to query per-database metrics: {}", e))
                .build()
        })?;

    // Fold the flat (database, metric, value) list into one map per database.
    let mut by_db: std::collections::BTreeMap<String, HashMap<String, f64>> =
        std::collections::BTreeMap::new();
    for r in rows {
        by_db
            .entry(r.label_value)
            .or_default()
            .insert(r.name, r.value);
    }

    let mut databases: Vec<DatabaseMetricsRow> = by_db
        .into_iter()
        .map(|(database, metrics)| DatabaseMetricsRow { database, metrics })
        .collect();

    // Largest database first (by the headline size metric); fall back to name.
    databases.sort_by(|a, b| {
        let av = a.metrics.get(layout.size_metric).copied().unwrap_or(0.0);
        let bv = b.metrics.get(layout.size_metric).copied().unwrap_or(0.0);
        bv.partial_cmp(&av)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.database.cmp(&b.database))
    });

    Ok((StatusCode::OK, Json(DatabaseMetricsResponse { databases })))
}

// ---------------------------------------------------------------------------
// External Services — alert rules
// ---------------------------------------------------------------------------

/// List all monitoring alert rules for an external service.
#[utoipa::path(
    get,
    path = "/external-services/{id}/metrics/alert-rules",
    operation_id = "ExternalServiceMetricsGetAlertRules",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "External service ID"),
    ),
    responses(
        (status = 200, description = "List of alert rules", body = Vec<AlertRuleResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn list_service_alert_rules(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesRead);
    // SECURITY(metrics-security-6): verify the service belongs to the caller.
    assert_service_owned_by_caller(id, &auth, &state).await?;

    let rules = monitoring_alert_rules::Entity::find()
        .filter(monitoring_alert_rules::Column::ServiceId.eq(id))
        .all(state.db.as_ref())
        .await
        .map_err(|e| {
            error!(service_id = id, error = %e, "Failed to list alert rules");
            internal_server_error()
                .detail(format!("Failed to list alert rules: {}", e))
                .build()
        })?;

    let response: Vec<AlertRuleResponse> = rules.into_iter().map(AlertRuleResponse::from).collect();
    Ok((StatusCode::OK, Json(response)))
}

/// Create a monitoring alert rule for an external service.
///
/// If metric collection is enabled and the service engine has default rules,
/// seeding is idempotent (ON CONFLICT DO NOTHING).
#[utoipa::path(
    post,
    path = "/external-services/{id}/metrics/alert-rules",
    operation_id = "ExternalServiceMetricsCreateAlertRule",
    tag = "Metrics",
    request_body = CreateAlertRuleRequest,
    params(
        ("id" = i32, Path, description = "External service ID"),
    ),
    responses(
        (status = 201, description = "Alert rule created", body = AlertRuleResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 409, description = "The service already has the maximum number of alert rules"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn create_service_alert_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Json(request): Json<CreateAlertRuleRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // SECURITY(metrics-security-6): verify the service belongs to the caller.
    assert_service_permission_for_caller(id, &auth, &state, Permission::ExternalServicesWrite)
        .await?;

    validate_comparator(&request.comparator)?;
    validate_severity(&request.severity)?;

    // SECURITY(metrics-security-1): validate metric_name against allowlist to
    // prevent SQL injection via user-supplied metric names in alert rules.
    temps_metrics::store::timescale::validate_metric_name(&request.metric_name).map_err(|_| {
        bad_request()
            .detail(format!(
                "metric_name '{}' contains invalid characters; \
                 only [a-zA-Z0-9_.:−] are allowed",
                request.metric_name
            ))
            .build()
    })?;

    let active_model = monitoring_alert_rules::ActiveModel {
        service_id: Set(Some(id)),
        deployment_id: Set(None),
        name: Set(request.name.clone()),
        metric_name: Set(request.metric_name.clone()),
        threshold: Set(request.threshold),
        comparator: Set(request.comparator.clone()),
        severity: Set(request.severity.clone()),
        for_duration_secs: Set(request.for_duration_secs),
        enabled: Set(request.enabled),
        silenced_until: Set(None),
        ..Default::default()
    };

    let rule = insert_alert_rule_within_limit(
        state.db.as_ref(),
        id,
        active_model,
        MAX_ALERT_RULES_PER_SERVICE,
    )
    .await
    .map_err(|e| {
        match &e {
            AlertRuleCreateError::LimitReached { .. } => {
                info!(service_id = id, "Rejected alert rule creation: {}", e)
            }
            AlertRuleCreateError::ServiceNotFound { .. }
            | AlertRuleCreateError::Database { .. } => {
                error!(service_id = id, error = %e, "Failed to create alert rule")
            }
        }
        Problem::from(e)
    })?;

    Ok((StatusCode::CREATED, Json(AlertRuleResponse::from(rule))))
}

impl From<AlertRuleCreateError> for Problem {
    fn from(error: AlertRuleCreateError) -> Self {
        match &error {
            AlertRuleCreateError::LimitReached {
                service_id, limit, ..
            } => ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/alert-rule-limit-reached")
                .title("Alert Rule Limit Reached")
                .detail(error.to_string())
                .value("service_id", service_id)
                .value("limit", limit)
                .build(),
            AlertRuleCreateError::ServiceNotFound { .. } => not_found()
                .title("External Service Not Found")
                .detail(error.to_string())
                .build(),
            AlertRuleCreateError::Database { .. } => {
                internal_server_error().detail(error.to_string()).build()
            }
        }
    }
}

/// Update an existing monitoring alert rule for an external service.
#[utoipa::path(
    put,
    path = "/external-services/{id}/metrics/alert-rules/{rule_id}",
    operation_id = "ExternalServiceMetricsUpdateAlertRule",
    tag = "Metrics",
    request_body = UpdateAlertRuleRequest,
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("rule_id" = i32, Path, description = "Alert rule ID"),
    ),
    responses(
        (status = 200, description = "Updated alert rule", body = AlertRuleResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alert rule not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn update_service_alert_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((id, rule_id)): Path<(i32, i32)>,
    Json(request): Json<UpdateAlertRuleRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // SECURITY(metrics-security-6): verify the service belongs to the caller.
    assert_service_permission_for_caller(id, &auth, &state, Permission::ExternalServicesWrite)
        .await?;

    if let Some(ref comp) = request.comparator {
        validate_comparator(comp)?;
    }
    if let Some(ref sev) = request.severity {
        validate_severity(sev)?;
    }
    // SECURITY(metrics-security-1): validate updated metric_name if provided.
    if let Some(ref mn) = request.metric_name {
        temps_metrics::store::timescale::validate_metric_name(mn).map_err(|_| {
            bad_request()
                .detail(format!(
                    "metric_name '{}' contains invalid characters; \
                     only [a-zA-Z0-9_.:−] are allowed",
                    mn
                ))
                .build()
        })?;
    }

    let rule = monitoring_alert_rules::Entity::find_by_id(rule_id)
        .filter(monitoring_alert_rules::Column::ServiceId.eq(id))
        .one(state.db.as_ref())
        .await
        .map_err(|e| {
            error!(rule_id, service_id = id, error = %e, "Failed to load alert rule");
            internal_server_error()
                .detail(format!("Failed to load alert rule: {}", e))
                .build()
        })?
        .ok_or_else(|| not_found().detail("Alert rule not found").build())?;

    let mut active: monitoring_alert_rules::ActiveModel = rule.into();
    if let Some(name) = request.name {
        active.name = Set(name);
    }
    if let Some(metric_name) = request.metric_name {
        active.metric_name = Set(metric_name);
    }
    if let Some(threshold) = request.threshold {
        active.threshold = Set(threshold);
    }
    if let Some(comparator) = request.comparator {
        active.comparator = Set(comparator);
    }
    if let Some(severity) = request.severity {
        active.severity = Set(severity);
    }
    if let Some(for_duration_secs) = request.for_duration_secs {
        active.for_duration_secs = Set(for_duration_secs);
    }
    if let Some(enabled) = request.enabled {
        active.enabled = Set(enabled);
    }

    let updated = active.update(state.db.as_ref()).await.map_err(|e| {
        error!(rule_id, service_id = id, error = %e, "Failed to update alert rule");
        internal_server_error()
            .detail(format!("Failed to update alert rule: {}", e))
            .build()
    })?;

    Ok((StatusCode::OK, Json(AlertRuleResponse::from(updated))))
}

/// Delete a monitoring alert rule for an external service.
#[utoipa::path(
    delete,
    path = "/external-services/{id}/metrics/alert-rules/{rule_id}",
    operation_id = "ExternalServiceMetricsDeleteAlertRule",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "External service ID"),
        ("rule_id" = i32, Path, description = "Alert rule ID"),
    ),
    responses(
        (status = 204, description = "Alert rule deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alert rule not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn delete_service_alert_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((id, rule_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // SECURITY(metrics-security-6): verify the service belongs to the caller.
    assert_service_permission_for_caller(id, &auth, &state, Permission::ExternalServicesWrite)
        .await?;

    let result = monitoring_alert_rules::Entity::delete_many()
        .filter(monitoring_alert_rules::Column::Id.eq(rule_id))
        .filter(monitoring_alert_rules::Column::ServiceId.eq(id))
        .exec(state.db.as_ref())
        .await
        .map_err(|e| {
            error!(rule_id, service_id = id, error = %e, "Failed to delete alert rule");
            internal_server_error()
                .detail(format!("Failed to delete alert rule: {}", e))
                .build()
        })?;

    if result.rows_affected == 0 {
        return Err(not_found().detail("Alert rule not found").build());
    }

    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// External Services — enable/disable metric collection
// ---------------------------------------------------------------------------

/// Enable or disable metric collection for an external service.
///
/// When `enabled=true`, seeds the default alert rules for the service's engine
/// via [`temps_alarms::seed_default_rules`] (idempotent).
#[utoipa::path(
    patch,
    path = "/external-services/{id}/metrics/enable",
    operation_id = "ExternalServiceMetricsToggle",
    tag = "Metrics",
    request_body = ToggleServiceMetricsRequest,
    params(
        ("id" = i32, Path, description = "External service ID"),
    ),
    responses(
        (status = 200, description = "Metrics toggle applied"),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Service not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
pub(super) async fn toggle_service_metrics(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Json(request): Json<ToggleServiceMetricsRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, ExternalServicesWrite);
    // SECURITY(metrics-security-6): verify the service belongs to the caller
    // before mutating it. Without this, any ExternalServicesWrite holder could
    // toggle monitoring on another tenant's service — and enabling it
    // provisions a new `si_` ingest key and restarts that service's container.
    assert_service_permission_for_caller(id, &auth, &state, Permission::ExternalServicesWrite)
        .await?;

    if request.enabled {
        // Look up the service engine so we can seed the right default rules.
        let service = state
            .external_service_manager
            .get_service(id)
            .await
            .map_err(|error| match error {
                crate::services::ExternalServiceError::ServiceNotFound { .. } => {
                    not_found().detail(error.to_string()).build()
                }
                error => internal_server_error()
                    .detail(format!("Failed to load service: {}", error))
                    .build(),
            })?;

        if let Err(e) =
            temps_alarms::seed_default_rules(state.db.as_ref(), id, &service.service_type).await
        {
            // Do not enable metrics while silently omitting built-in alerts.
            return Err(match e {
                temps_alarms::DefaultRuleSeedError::Capacity { .. } => {
                    bad_request().detail(e.to_string()).build()
                }
                temps_alarms::DefaultRuleSeedError::Database(_) => internal_server_error()
                    .detail("Failed to install built-in alert rules")
                    .build(),
            });
        }

        // For OTLP-push services (RustFS): provision an si_ ingest key and
        // restart the container so the OTLP env vars take effect.
        // Both "rustfs" and "s3" service types use RustFS containers and
        // support OTLP push — provision an ingest key for either.
        if matches!(
            service.service_type.to_lowercase().as_str(),
            "rustfs" | "s3"
        ) {
            provision_otlp_ingest_key(&state, &service, auth.user_id()).await;
        }
    }

    // Persist the metrics_enabled flag on the service row.
    let active = external_services::ActiveModel {
        id: Set(id),
        metrics_enabled: Set(request.enabled),
        ..Default::default()
    };
    active.update(state.db.as_ref()).await.map_err(|e| {
        error!(service_id = id, error = %e, "Failed to update metrics_enabled");
        internal_server_error()
            .detail(format!("Failed to update service: {}", e))
            .build()
    })?;

    Ok(StatusCode::OK)
}

/// Provision a `si_` metrics ingest key for an OTLP-push service and apply it.
///
/// Non-fatal — failures are logged but do not fail the metrics-enable request.
/// The user can retry by toggling metrics off and on again.
///
/// Also called by the create-service handler so newly-created OTLP-push services
/// (rustfs/s3) come up with metrics already wired, matching `metrics_enabled`
/// defaulting to `true` at creation.
pub(crate) async fn provision_otlp_ingest_key(
    state: &AppState,
    service: &external_services::Model,
    user_id: i32,
) {
    // Services placed on a worker node are created there by
    // `initialize_service_remote`. `store_and_apply_ingest_key`, however,
    // builds a *local* service instance and calls `apply_ingest_key`, which
    // stops/removes/creates a container through the control plane's own
    // Docker client — so provisioning a key for a remote service would also
    // pull and run its image (attacker-selectable via the `docker_image`
    // service parameter) on the control-plane host, defeating the worker
    // placement boundary entirely.
    //
    // Skip provisioning rather than silently running it locally. The service
    // still works; only OTLP push is unconfigured, and the operator is told
    // why instead of being left to wonder.
    if let Some(node_id) = service.node_id {
        tracing::warn!(
            service_id = service.id,
            service_name = %service.name,
            node_id,
            "Skipping OTLP ingest-key provisioning: this service runs on a remote worker node, \
             and applying the key would create its container on the control-plane host. \
             Configure metrics ingestion for this service from the worker node."
        );
        return;
    }

    // Generate the si_ key tied to this service.
    let ingest_key = match state
        .api_key_service
        .create_service_ingest_key(service.id, &service.name, user_id)
        .await
    {
        Ok(k) => k,
        Err(e) => {
            error!(
                service_id = service.id,
                service_name = %service.name,
                error = %e,
                "Failed to create metrics ingest key; OTLP push will not work"
            );
            return;
        }
    };

    // Resolve the internal URL containers use to reach the Temps API. Falls
    // back to the host.docker.internal default with the console port when no
    // ConfigService is wired.
    let internal_url = match &state.config_service {
        Some(cfg) => cfg.resolve_internal_url().await,
        None => "http://host.docker.internal:8080".to_string(),
    };

    // Persist the key + ingest URL into the encrypted config, then restart.
    if let Err(e) = state
        .external_service_manager
        .store_and_apply_ingest_key(service.id, ingest_key, internal_url)
        .await
    {
        error!(
            service_id = service.id,
            service_name = %service.name,
            error = %e,
            "Failed to apply ingest key; key was created but not injected into container"
        );
    } else {
        tracing::info!(
            service_id = service.id,
            service_name = %service.name,
            "OTLP metrics ingest key applied and container restarted"
        );
    }
}

// ---------------------------------------------------------------------------
// Deployments — metric range query
// ---------------------------------------------------------------------------

/// Fetch a time-series range for a single metric on a deployment.
#[utoipa::path(
    get,
    path = "/deployments/{id}/metrics",
    operation_id = "DeploymentMetricsGetRange",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "Deployment ID"),
        MetricsRangeQuery,
    ),
    responses(
        (status = 200, description = "Metric time series data points", body = Vec<MetricDataPoint>),
        (status = 400, description = "Invalid query parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_deployment_metrics_range(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Query(params): Query<MetricsRangeQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    assert_deployment_owned_by_caller(id, &auth, &state).await?;

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    let (from, to, step) = resolve_range_window(&params)?;

    let query = RangeQuery {
        source_kind: SourceKind::Deployment,
        source_id: id,
        monotonic: is_monotonic_counter(&params.metric),
        name: params.metric.clone(),
        from,
        to,
        step,
    };

    let points = store.query_range_filled(query).await.map_err(|e| {
        error!(deployment_id = id, metric = %params.metric, error = %e, "Failed to query deployment metric range");
        internal_server_error()
            .detail(format!("Failed to query metrics: {}", e))
            .build()
    })?;

    let response: Vec<MetricDataPoint> = points
        .into_iter()
        .map(|(ts, v)| MetricDataPoint {
            time: ts.to_rfc3339(),
            value: v,
        })
        .collect();

    Ok((StatusCode::OK, Json(response)))
}

// ---------------------------------------------------------------------------
// Deployments — latest values
// ---------------------------------------------------------------------------

/// Fetch the most-recent metric values for a deployment.
#[utoipa::path(
    get,
    path = "/deployments/{id}/metrics/latest",
    operation_id = "DeploymentMetricsGetLatest",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "Deployment ID"),
    ),
    responses(
        (status = 200, description = "Map of metric name to latest value", body = HashMap<String, f64>),
        (status = 401, description = "Unauthorized"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_deployment_metrics_latest(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    assert_deployment_owned_by_caller(id, &auth, &state).await?;

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    let query = LatestQuery {
        source_kind: SourceKind::Deployment,
        source_id: id,
        names: vec![],
    };

    let values = store.query_latest(query).await.map_err(|e| {
        error!(deployment_id = id, error = %e, "Failed to query latest deployment metrics");
        internal_server_error()
            .detail(format!("Failed to query latest metrics: {}", e))
            .build()
    })?;

    Ok((StatusCode::OK, Json(values)))
}

// ---------------------------------------------------------------------------
// Deployments — enable/disable OTLP metric ingestion
// ---------------------------------------------------------------------------

/// Enable or disable OTLP metric ingestion for a deployment.
///
/// When `enabled=true`, seeds the default container alert rules for the
/// deployment via [`temps_alarms::seed_default_container_rules`] (idempotent).
#[utoipa::path(
    patch,
    path = "/deployments/{id}/metrics/enable",
    operation_id = "DeploymentMetricsToggle",
    tag = "Metrics",
    request_body = ToggleDeploymentMetricsRequest,
    params(
        ("id" = i32, Path, description = "Deployment ID"),
    ),
    responses(
        (status = 200, description = "Metrics toggle applied"),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn toggle_deployment_metrics(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Json(request): Json<ToggleDeploymentMetricsRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsWrite);
    assert_deployment_owned_by_caller(id, &auth, &state).await?;

    if request.enabled {
        if let Err(e) = temps_alarms::seed_default_container_rules(state.db.as_ref(), id).await {
            error!(
                deployment_id = id,
                error = %e,
                "Failed to seed default container alert rules; continuing"
            );
        }
    }

    Ok(StatusCode::OK)
}

// ---------------------------------------------------------------------------
// Nodes — metric range query
// ---------------------------------------------------------------------------

/// Fetch a time-series range for a single metric on a node.
#[utoipa::path(
    get,
    path = "/nodes/{id}/metrics",
    operation_id = "NodeMetricsGetRange",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "Node ID"),
        MetricsRangeQuery,
    ),
    responses(
        (status = 200, description = "Metric time series data points", body = Vec<MetricDataPoint>),
        (status = 400, description = "Invalid query parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_node_metrics_range(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
    Query(params): Query<MetricsRangeQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    let (from, to, step) = resolve_range_window(&params)?;

    let query = RangeQuery {
        source_kind: SourceKind::Node,
        source_id: id,
        monotonic: is_monotonic_counter(&params.metric),
        name: params.metric.clone(),
        from,
        to,
        step,
    };

    let points = store.query_range_filled(query).await.map_err(|e| {
        error!(node_id = id, metric = %params.metric, error = %e, "Failed to query node metric range");
        internal_server_error()
            .detail(format!("Failed to query metrics: {}", e))
            .build()
    })?;

    let response: Vec<MetricDataPoint> = points
        .into_iter()
        .map(|(ts, v)| MetricDataPoint {
            time: ts.to_rfc3339(),
            value: v,
        })
        .collect();

    Ok((StatusCode::OK, Json(response)))
}

// ---------------------------------------------------------------------------
// Nodes — latest values
// ---------------------------------------------------------------------------

/// Fetch the most-recent value of every metric on a node.
///
/// Node `0` is the synthetic control-plane node. This is what the server
/// monitoring page reads for its "Used: X / Limit: Y" headlines
/// (`node.memory_used_bytes`, `node.disk_total_bytes`, …) and for the
/// cumulative `*_bytes_total` I/O counters, without having to fetch a full
/// range for each series.
#[utoipa::path(
    get,
    path = "/nodes/{id}/metrics/latest",
    operation_id = "NodeMetricsGetLatest",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "Node ID (0 = control plane)"),
    ),
    responses(
        (status = 200, description = "Map of metric name to latest value", body = HashMap<String, f64>),
        (status = 401, description = "Unauthorized"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_node_metrics_latest(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    let query = LatestQuery {
        source_kind: SourceKind::Node,
        source_id: id,
        names: vec![],
    };

    let values = store.query_latest(query).await.map_err(|e| {
        error!(node_id = id, error = %e, "Failed to query latest node metrics");
        internal_server_error()
            .detail(format!("Failed to query latest metrics for node {id}: {e}"))
            .build()
    })?;

    Ok((StatusCode::OK, Json(values)))
}

/// Console path where a node's disk health is shown: the server monitoring
/// page for the control plane (node 0), the node's own page for a worker.
fn disk_health_setup_path(node_id: i32) -> String {
    if node_id == 0 {
        "/monitoring/server".to_string()
    } else {
        format!("/settings/nodes/{node_id}")
    }
}

/// One software RAID array on a node.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RaidArrayHealth {
    /// md device name, e.g. `md0`.
    pub name: String,
    /// Fewer members are active than the array was configured with.
    pub degraded: bool,
    /// Members missing or marked failed.
    pub devices_failed: u32,
}

/// SMART health of one drive on a node.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DriveHealthRow {
    /// Device name, e.g. `nvme0` or `sda`.
    pub device: String,
    /// Percentage of rated endurance used (can exceed 100).
    pub wear_percent: Option<f64>,
    /// Media / reallocated-sector errors the drive has recorded.
    pub media_errors: Option<u64>,
    /// Bytes written over the drive's lifetime.
    pub bytes_written: Option<u64>,
}

/// Latest disk-array and drive health for a node.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NodeDiskHealthResponse {
    /// `false` when the node has never reported disk health.
    pub reported: bool,
    pub raid_arrays: Vec<RaidArrayHealth>,
    pub drives: Vec<DriveHealthRow>,
    /// Physical drives found on the node.
    pub drives_detected: u32,
    /// Drives whose SMART data could be read.
    pub drives_read: u32,
    /// `true` when the node has not reported recently: the arrays and
    /// drives above are the last values it sent, not its current state, so
    /// they must not be presented as the node's health now.
    pub stale: bool,
    /// Why some or all drive health is missing, when it is.
    pub reason: Option<String>,
    /// Console path that shows this node's disk health.
    pub setup_path: String,
}

/// Disk health from a node whose newest sample is older than this is
/// reported as stale: it is the last thing the node said, not its state now.
const DISK_HEALTH_MAX_AGE_MINUTES: i64 = 10;

/// When the node last reported, if that is too long ago to call its disk
/// health current.
fn disk_health_stale_since(
    health: &temps_metrics::collector::disk_health::NodeDiskHealth,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    health
        .reported_at
        .filter(|at| now - *at > Duration::minutes(DISK_HEALTH_MAX_AGE_MINUTES))
}

fn disk_health_reason(
    health: &temps_metrics::collector::disk_health::NodeDiskHealth,
    now: DateTime<Utc>,
) -> Option<String> {
    if !health.reported {
        return Some(
            "This node has not reported disk health. It is read on Linux hosts: by the \
             control plane for itself, and by `temps agent` on a worker node, which sends \
             it with every heartbeat. A worker running an older agent does not report it \
             until the agent is upgraded."
                .into(),
        );
    }
    if let Some(reported_at) = disk_health_stale_since(health, now) {
        return Some(format!(
            "This node has not reported metrics since {}. The disk health shown is \
             from then, not its current state: check that the node is online and, \
             on a worker, that `temps agent` is running.",
            reported_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ));
    }
    if health.drives_detected > health.drives_read {
        let missing = health.drives_detected - health.drives_read;
        return Some(format!(
            "SMART data could not be read for {missing} of {} drive(s). NVMe drives need \
             temps (the server, or the agent on a worker) to run as root; SATA/SAS \
             drives also need smartmontools (`smartctl`) installed.",
            health.drives_detected
        ));
    }
    None
}

impl NodeDiskHealthResponse {
    fn new(
        node_id: i32,
        health: temps_metrics::collector::disk_health::NodeDiskHealth,
        now: DateTime<Utc>,
    ) -> Self {
        let reason = disk_health_reason(&health, now);
        let stale = health.reported && disk_health_stale_since(&health, now).is_some();
        Self {
            reported: health.reported,
            raid_arrays: health
                .raid_arrays
                .into_iter()
                .map(|a| RaidArrayHealth {
                    name: a.name,
                    degraded: a.degraded,
                    devices_failed: a.devices_failed,
                })
                .collect(),
            drives: health
                .drives
                .into_iter()
                .map(|d| DriveHealthRow {
                    device: d.device,
                    wear_percent: d.wear_percent,
                    media_errors: d.media_errors,
                    bytes_written: d.bytes_written,
                })
                .collect(),
            drives_detected: health.drives_detected,
            drives_read: health.drives_read,
            stale,
            reason,
            setup_path: disk_health_setup_path(node_id),
        }
    }
}

/// Latest software RAID and drive SMART health for a node.
///
/// Backs the disk-health panel on the server monitoring page. The headline
/// values are also plain node metrics (`node.raid_degraded`,
/// `node.disk_wear_percent`, `node.disk_media_errors`) that alert rules read.
#[utoipa::path(
    get,
    path = "/nodes/{id}/metrics/disk-health",
    operation_id = "NodeMetricsGetDiskHealth",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "Node ID (0 = control plane)"),
    ),
    responses(
        (status = 200, description = "Disk health", body = NodeDiskHealthResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_node_disk_health(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);

    let store = state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })?;

    let health = temps_metrics::collector::disk_health::read_node_disk_health(store.as_ref(), id)
        .await
        .map_err(|e| {
            error!(node_id = id, error = %e, "Failed to query node disk health");
            internal_server_error()
                .detail(format!("Failed to query disk health for node {id}: {e}"))
                .build()
        })?;

    Ok((
        StatusCode::OK,
        Json(NodeDiskHealthResponse::new(id, health, Utc::now())),
    ))
}

// ---------------------------------------------------------------------------
// Nodes — all nodes at once (ADR 061)
// ---------------------------------------------------------------------------

/// Most nodes one cluster query may combine.
const MAX_CLUSTER_NODES: usize = 64;

/// A node whose newest sample is older than this is left out of the
/// "All nodes" headline numbers rather than adding a stale value to them.
const CLUSTER_LATEST_MAX_AGE_MINUTES: i64 = 10;

/// Query for one metric combined across several nodes.
#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ClusterMetricsRangeQuery {
    /// Metric name, e.g. `"proxy.requests"`.
    pub metric: String,
    /// Comma-separated node ids (`0` = control plane), at most 64.
    pub node_ids: String,
    /// Time window: `"1h"` | `"6h"` | `"24h"` | `"7d"`.
    /// Ignored when `start_time` and `end_time` are both set.
    #[serde(default = "default_range")]
    pub range: String,
    /// Explicit window start (ISO 8601). Must be paired with `end_time`.
    #[param(value_type = Option<String>, example = "2026-08-13T00:00:00Z")]
    #[schema(value_type = Option<String>)]
    pub start_time: Option<UtcDateTime>,
    /// Explicit window end (ISO 8601). Must be paired with `start_time`.
    #[param(value_type = Option<String>, example = "2026-08-13T12:00:00Z")]
    #[schema(value_type = Option<String>)]
    pub end_time: Option<UtcDateTime>,
}

/// Nodes to combine for the latest values.
#[derive(Debug, Deserialize, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ClusterMetricsLatestQuery {
    /// Comma-separated node ids (`0` = control plane), at most 64.
    pub node_ids: String,
}

/// Whether a worker is reporting metrics to the control plane.
#[derive(Debug, Serialize, ToSchema)]
pub struct NodeMetricsReportingStatus {
    pub node_id: i32,
    /// `reporting`, `agent_too_old`, `unreachable`, `rejected` or `invalid`.
    pub state: String,
    /// ISO 8601, when the control plane last pulled.
    pub last_attempt_at: String,
    /// ISO 8601, when a report from the node was last stored.
    pub last_report_at: Option<String>,
    /// What went wrong, when `state` is not `reporting`.
    pub detail: Option<String>,
}

fn parse_node_ids(raw: &str) -> Result<Vec<i32>, Problem> {
    let mut ids: Vec<i32> = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let id: i32 = part.parse().map_err(|_| {
            bad_request()
                .detail(format!("node_ids: '{part}' is not a node id"))
                .build()
        })?;
        if id < 0 {
            return Err(bad_request()
                .detail(format!("node_ids: {id} is not a node id"))
                .build());
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
        if ids.len() > MAX_CLUSTER_NODES {
            return Err(bad_request()
                .detail(format!(
                    "node_ids: at most {MAX_CLUSTER_NODES} nodes can be combined"
                ))
                .build());
        }
    }
    if ids.is_empty() {
        return Err(bad_request()
            .detail("node_ids: name at least one node")
            .build());
    }
    Ok(ids)
}

fn require_metrics_store(
    state: &AppState,
) -> Result<&Arc<dyn temps_metrics::MetricsStore>, Problem> {
    state.metrics_store.as_ref().ok_or_else(|| {
        ErrorBuilder::new(StatusCode::SERVICE_UNAVAILABLE)
            .title("Metrics Unavailable")
            .detail("Metric collection is not enabled on this server")
            .build()
    })
}

type NodeSeries = Vec<(DateTime<Utc>, Option<f64>)>;

/// One metric's series for each node, over the same window and step so the
/// buckets line up.
async fn node_series(
    store: &Arc<dyn temps_metrics::MetricsStore>,
    node_ids: &[i32],
    metric: &str,
    window: (DateTime<Utc>, DateTime<Utc>, Duration),
) -> Result<Vec<NodeSeries>, Problem> {
    let (from, to, step) = window;
    futures::future::try_join_all(node_ids.iter().map(|id| {
        store.query_range_filled(RangeQuery {
            source_kind: SourceKind::Node,
            source_id: *id,
            monotonic: is_monotonic_counter(metric),
            name: metric.to_string(),
            from,
            to,
            step,
        })
    }))
    .await
    .map_err(|e| {
        error!(metric = %metric, error = %e, "Failed to query cluster metric range");
        internal_server_error()
            .detail(format!("Failed to query metrics: {e}"))
            .build()
    })
}

/// Fetch one metric combined across several nodes: summed counters, ratios
/// of summed parts, the slowest node's latency, otherwise the mean.
#[utoipa::path(
    get,
    path = "/nodes/metrics/cluster",
    operation_id = "NodeMetricsGetClusterRange",
    tag = "Metrics",
    params(ClusterMetricsRangeQuery),
    responses(
        (status = 200, description = "Combined metric time series", body = Vec<MetricDataPoint>),
        (status = 400, description = "Invalid query parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_cluster_metrics_range(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(params): Query<ClusterMetricsRangeQuery>,
) -> Result<impl IntoResponse, Problem> {
    use temps_metrics::cluster::{
        cluster_aggregate, combine_series, ratio_series, ClusterAggregate,
    };
    permission_guard!(auth, SettingsRead);
    let store = require_metrics_store(&state)?;
    let node_ids = parse_node_ids(&params.node_ids)?;
    let window = resolve_range_window(&MetricsRangeQuery {
        metric: params.metric.clone(),
        range: params.range.clone(),
        percentile: None,
        start_time: params.start_time,
        end_time: params.end_time,
    })?;

    let series = match cluster_aggregate(&params.metric) {
        ClusterAggregate::Ratio {
            numerator,
            denominator,
            scale,
        } => {
            let num = node_series(store, &node_ids, numerator, window).await?;
            let den = node_series(store, &node_ids, denominator, window).await?;
            ratio_series(
                &combine_series(&num, ClusterAggregate::Sum),
                &combine_series(&den, ClusterAggregate::Sum),
                scale,
            )
        }
        how => combine_series(
            &node_series(store, &node_ids, &params.metric, window).await?,
            how,
        ),
    };

    let response: Vec<MetricDataPoint> = series
        .into_iter()
        .map(|(ts, v)| MetricDataPoint {
            time: ts.to_rfc3339(),
            value: v,
        })
        .collect();
    Ok((StatusCode::OK, Json(response)))
}

/// Latest value of every metric, combined across several nodes. Nodes with
/// nothing recorded in the last 10 minutes are left out.
#[utoipa::path(
    get,
    path = "/nodes/metrics/cluster/latest",
    operation_id = "NodeMetricsGetClusterLatest",
    tag = "Metrics",
    params(ClusterMetricsLatestQuery),
    responses(
        (status = 200, description = "Map of metric name to combined latest value", body = HashMap<String, f64>),
        (status = 400, description = "Invalid query parameters"),
        (status = 401, description = "Unauthorized"),
        (status = 503, description = "Metrics store not available"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_cluster_metrics_latest(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(params): Query<ClusterMetricsLatestQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let store = require_metrics_store(&state)?;
    let node_ids = parse_node_ids(&params.node_ids)?;
    let fresh_after = Utc::now() - Duration::minutes(CLUSTER_LATEST_MAX_AGE_MINUTES);

    let per_node = futures::future::try_join_all(node_ids.iter().map(|id| async move {
        let newest = store.latest_timestamp(SourceKind::Node, *id).await?;
        if newest.is_none_or(|at| at < fresh_after) {
            return Ok(None);
        }
        store
            .query_latest(LatestQuery {
                source_kind: SourceKind::Node,
                source_id: *id,
                names: vec![],
            })
            .await
            .map(Some)
    }))
    .await
    .map_err(|e: temps_metrics::MetricsError| {
        error!(error = %e, "Failed to query latest cluster metrics");
        internal_server_error()
            .detail(format!("Failed to query latest metrics: {e}"))
            .build()
    })?;
    let per_node: Vec<HashMap<String, f64>> = per_node.into_iter().flatten().collect();

    Ok((
        StatusCode::OK,
        Json(temps_metrics::cluster::combine_latest(&per_node)),
    ))
}

/// Whether each worker is reporting metrics, and why not. Workers the
/// control plane does not pull yet (and the control plane itself) are absent.
#[utoipa::path(
    get,
    path = "/nodes/metrics/reporting",
    operation_id = "NodeMetricsGetReporting",
    tag = "Metrics",
    responses(
        (status = 200, description = "Reporting status per worker", body = Vec<NodeMetricsReportingStatus>),
        (status = 401, description = "Unauthorized"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_node_metrics_reporting(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    let statuses: Vec<NodeMetricsReportingStatus> = state
        .worker_metrics_status
        .as_ref()
        .map(|board| board.snapshot())
        .unwrap_or_default()
        .into_iter()
        .map(|(node_id, status)| NodeMetricsReportingStatus {
            node_id,
            state: reporting_state_name(status.state).to_string(),
            last_attempt_at: iso8601(status.last_attempt_at),
            last_report_at: status.last_report_at.map(iso8601),
            detail: status.detail,
        })
        .collect();
    Ok((StatusCode::OK, Json(statuses)))
}

fn reporting_state_name(state: temps_metrics::WorkerReportState) -> &'static str {
    use temps_metrics::WorkerReportState as S;
    match state {
        S::Reporting => "reporting",
        S::AgentTooOld => "agent_too_old",
        S::Unreachable => "unreachable",
        S::Rejected => "rejected",
        S::Invalid => "invalid",
    }
}

fn iso8601(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

// ---------------------------------------------------------------------------
// Nodes — alert rules
// ---------------------------------------------------------------------------

/// List the monitoring alert rules scoped to a node.
///
/// Node `0` is the synthetic control-plane node, which owns the seeded
/// `proxy.*` (error rate, p99 latency) and `node.*` (file-descriptor /
/// socket exhaustion) defaults. Without this endpoint those rules exist only
/// in the database and the operator has no way to see that they are watching,
/// let alone retune or silence them.
#[utoipa::path(
    get,
    path = "/nodes/{id}/metrics/alert-rules",
    operation_id = "NodeMetricsGetAlertRules",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "Node ID (0 = control plane)"),
    ),
    responses(
        (status = 200, description = "List of node alert rules", body = Vec<AlertRuleResponse>),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn list_node_alert_rules(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    // Node metrics are platform-level, not project-scoped — same guard as
    // `get_node_metrics_range`.
    permission_guard!(auth, SettingsRead);

    let rules = monitoring_alert_rules::Entity::find()
        .filter(monitoring_alert_rules::Column::NodeId.eq(id))
        .order_by_asc(monitoring_alert_rules::Column::MetricName)
        .all(state.db.as_ref())
        .await
        .map_err(|e| {
            error!(node_id = id, error = %e, "Failed to list node alert rules");
            internal_server_error()
                .detail(format!("Failed to list node alert rules: {}", e))
                .build()
        })?;

    let response: Vec<AlertRuleResponse> = rules.into_iter().map(AlertRuleResponse::from).collect();
    Ok((StatusCode::OK, Json(response)))
}

/// One monitoring alert rule of a node, as listed.
#[utoipa::path(
    get,
    path = "/nodes/{id}/metrics/alert-rules/{rule_id}",
    operation_id = "NodeMetricsGetAlertRule",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "Node ID (0 = control plane)"),
        ("rule_id" = i32, Path, description = "Alert rule ID"),
    ),
    responses(
        (status = 200, description = "The alert rule", body = AlertRuleResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alert rule not found on this node"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn get_node_alert_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((id, rule_id)): Path<(i32, i32)>,
) -> Result<Json<AlertRuleResponse>, Problem> {
    // The same guard as listing a node's rules.
    permission_guard!(auth, SettingsRead);
    let rule = NodeAlertRuleService::new(state.db.clone())
        .get(id, rule_id)
        .await
        .map_err(|e| log_and_convert(id, e))?;
    Ok(Json(AlertRuleResponse::from(rule)))
}

/// Update a node-scoped monitoring alert rule.
///
/// Worker rules can be deleted. Control-plane defaults are update-only because
/// they are re-seeded on every startup (`ON CONFLICT DO NOTHING`), so a deleted
/// rule would silently reappear on the next restart, whereas `enabled: false`
/// survives re-seeding — disabling is the operation that actually means
/// "stop alerting on this".
#[utoipa::path(
    patch,
    path = "/nodes/{id}/metrics/alert-rules/{rule_id}",
    operation_id = "NodeMetricsUpdateAlertRule",
    tag = "Metrics",
    request_body = UpdateAlertRuleRequest,
    params(
        ("id" = i32, Path, description = "Node ID (0 = control plane)"),
        ("rule_id" = i32, Path, description = "Alert rule ID"),
    ),
    responses(
        (status = 200, description = "Updated alert rule", body = AlertRuleResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alert rule not found"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn update_node_alert_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((id, rule_id)): Path<(i32, i32)>,
    Json(request): Json<UpdateAlertRuleRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);

    if let Some(ref comp) = request.comparator {
        validate_comparator(comp)?;
    }
    if let Some(ref sev) = request.severity {
        validate_severity(sev)?;
    }
    // SECURITY(metrics-security-1): validate updated metric_name if provided —
    // metric names reach the metrics store's query builder.
    if let Some(ref mn) = request.metric_name {
        temps_metrics::store::timescale::validate_metric_name(mn).map_err(|_| {
            bad_request()
                .detail(format!(
                    "metric_name '{}' contains invalid characters; \
                     only [a-zA-Z0-9_.:−] are allowed",
                    mn
                ))
                .build()
        })?;
    }

    // The service merges the change with the stored rule and validates the
    // result: a worker's rule stays a supported usage percentage with a 0-100
    // threshold, whatever field was edited.
    let updated = NodeAlertRuleService::new(state.db.clone())
        .update(
            id,
            rule_id,
            NodeAlertRuleChanges {
                name: request.name,
                metric_name: request.metric_name,
                threshold: request.threshold,
                comparator: request.comparator,
                severity: request.severity,
                for_duration_secs: request.for_duration_secs,
                enabled: request.enabled,
            },
        )
        .await
        .map_err(|e| log_and_convert(id, e))?;

    info!(
        rule_id,
        node_id = id,
        metric_name = %updated.metric_name,
        threshold = updated.threshold,
        enabled = updated.enabled,
        "Node alert rule updated"
    );

    Ok((StatusCode::OK, Json(AlertRuleResponse::from(updated))))
}

/// Create a resource alert (CPU / memory / disk) on a node.
///
/// Works for workers as well as the control plane (`0`). A worker's series is
/// fed by its heartbeats, so a rule only starts evaluating once the node has
/// reported at least once.
#[utoipa::path(
    post,
    path = "/nodes/{id}/metrics/alert-rules",
    operation_id = "NodeMetricsCreateAlertRule",
    tag = "Metrics",
    request_body = CreateNodeAlertRuleRequest,
    params(
        ("id" = i32, Path, description = "Node ID (0 = control plane)"),
    ),
    responses(
        (status = 201, description = "Alert rule created", body = AlertRuleResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Node not found"),
        (status = 409, description = "The node already has a rule for this metric"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn create_node_alert_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<i32>,
    Json(request): Json<CreateNodeAlertRuleRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);

    let rule = NodeAlertRuleService::new(state.db.clone())
        .create(
            id,
            NewNodeAlertRule {
                name: request.name,
                metric_name: request.metric_name,
                threshold: request.threshold,
                comparator: request.comparator,
                severity: request.severity,
                for_duration_secs: request.for_duration_secs,
                enabled: request.enabled,
            },
        )
        .await
        .map_err(|e| log_and_convert(id, e))?;

    info!(
        rule_id = rule.id,
        node_id = id,
        metric_name = %rule.metric_name,
        threshold = rule.threshold,
        "Node alert rule created"
    );

    let audit = NodeAlertRuleCreatedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        node_id: id,
        rule_id: rule.id,
        metric_name: rule.metric_name.clone(),
        comparator: rule.comparator.clone(),
        threshold: rule.threshold,
        severity: rule.severity.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(node_id = id, rule_id = rule.id, error = %e, "Failed to create audit log for node alert rule creation");
    }

    Ok((StatusCode::CREATED, Json(AlertRuleResponse::from(rule))))
}

/// Delete a worker's resource alert.
///
/// Refused for the control plane (`0`): its default rules are re-created on
/// every start, so use `PATCH` with `enabled: false` to silence one.
#[utoipa::path(
    delete,
    path = "/nodes/{id}/metrics/alert-rules/{rule_id}",
    operation_id = "NodeMetricsDeleteAlertRule",
    tag = "Metrics",
    params(
        ("id" = i32, Path, description = "Node ID"),
        ("rule_id" = i32, Path, description = "Alert rule ID"),
    ),
    responses(
        (status = 204, description = "Alert rule deleted"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Alert rule not found on this node"),
        (status = 409, description = "Control-plane default rules cannot be deleted"),
        (status = 500, description = "Internal server error"),
    ),
    security(("bearer_auth" = []))
)]
async fn delete_node_alert_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<AppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((id, rule_id)): Path<(i32, i32)>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);

    let deleted = NodeAlertRuleService::new(state.db.clone())
        .delete(id, rule_id)
        .await
        .map_err(|e| log_and_convert(id, e))?;

    info!(
        rule_id,
        node_id = id,
        metric_name = %deleted.metric_name,
        "Node alert rule deleted"
    );

    let audit = NodeAlertRuleDeletedAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        node_id: id,
        rule_id,
        metric_name: deleted.metric_name,
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        error!(node_id = id, rule_id, error = %e, "Failed to create audit log for node alert rule deletion");
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Log a node alert-rule failure at the level its cause deserves, then convert.
fn log_and_convert(node_id: i32, error: NodeAlertRuleError) -> Problem {
    match &error {
        NodeAlertRuleError::Database { .. } => {
            error!(node_id, error = %error, "Node alert rule operation failed")
        }
        NodeAlertRuleError::NodeNotFound { .. }
        | NodeAlertRuleError::RuleNotFound { .. }
        | NodeAlertRuleError::AlreadyExists { .. }
        | NodeAlertRuleError::ControlPlaneRuleProtected { .. }
        | NodeAlertRuleError::DefaultRuleProtected { .. }
        | NodeAlertRuleError::Validation { .. } => {
            info!(node_id, "Rejected node alert rule operation: {}", error)
        }
    }
    Problem::from(error)
}

impl From<NodeAlertRuleError> for Problem {
    fn from(error: NodeAlertRuleError) -> Self {
        match &error {
            NodeAlertRuleError::NodeNotFound { .. } => not_found()
                .title("Node Not Found")
                .detail(error.to_string())
                .build(),
            NodeAlertRuleError::RuleNotFound { .. } => not_found()
                .title("Alert Rule Not Found")
                .detail(error.to_string())
                .build(),
            NodeAlertRuleError::AlreadyExists { .. } => ErrorBuilder::new(StatusCode::CONFLICT)
                .type_("https://temps.sh/probs/node-alert-rule-exists")
                .title("Alert Rule Already Exists")
                .detail(error.to_string())
                .build(),
            NodeAlertRuleError::ControlPlaneRuleProtected { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .type_("https://temps.sh/probs/control-plane-alert-rule-protected")
                    .title("Control-Plane Rule Cannot Be Deleted")
                    .detail(error.to_string())
                    .build()
            }
            NodeAlertRuleError::DefaultRuleProtected { .. } => {
                ErrorBuilder::new(StatusCode::CONFLICT)
                    .type_("https://temps.sh/probs/default-alert-rule-protected")
                    .title("Default Rule Cannot Be Deleted")
                    .detail(error.to_string())
                    .build()
            }
            NodeAlertRuleError::Validation { .. } => bad_request()
                .title("Invalid Alert Rule")
                .detail(error.to_string())
                .build(),
            NodeAlertRuleError::Database { .. } => internal_server_error()
                .title("Alert Rule Operation Failed")
                .detail(error.to_string())
                .build(),
        }
    }
}

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

fn validate_comparator(comp: &str) -> Result<(), Problem> {
    match comp {
        ">" | "<" | ">=" | "<=" => Ok(()),
        _ => Err(bad_request()
            .detail("comparator must be one of: >, <, >=, <=")
            .build()),
    }
}

fn validate_severity(sev: &str) -> Result<(), Problem> {
    match sev {
        "warning" | "critical" => Ok(()),
        _ => Err(bad_request()
            .detail("severity must be one of: warning, critical")
            .build()),
    }
}

// ---------------------------------------------------------------------------
// Authorization helpers
// ---------------------------------------------------------------------------

/// Verify that `service_id` belongs to the requesting user's project.
///
/// # SECURITY(metrics-security-6): IDOR on metrics endpoints
///
/// Without this check, any authenticated user with `ExternalServicesRead`
/// permission can fetch metrics for any service ID — including services owned
/// by other projects/tenants.  This violates row-level access control.
///
/// The check joins `project_services` against the service ID. A session caller
/// may also access an unlinked service while its authenticated creator marker
/// belongs to that caller; this is the bootstrap window between creating a
/// database and selecting it for a project. Linking consumes that marker.
///
/// For deployment tokens, the token's bound `project_id` is checked directly
/// against `project_services`. For session/API-key/CLI callers there is no
/// single bound project, so ownership is expressed through team-based access:
/// the caller must be able to access at least one of the projects the
/// service is linked to, via the [`temps_core::ProjectAccessChecker`]
/// extension point (ADR-028) — a no-op in OSS (no team-access concept
/// exists), real enforcement in EE when a team-access checker is registered.
/// This mirrors [`require_service_parameter_project_access`] in
/// `handlers.rs`, which enforces the same rule for the credential-reveal
/// endpoint.
///
/// Returns `Ok(())` if the caller may access the service, or `Err(Problem)`
/// with a 404 (service not found / not linked to caller's project) or 403
/// (linked, but caller's team has no grant on any of its projects).
///
/// For handlers that read a service. One that changes it calls
/// [`assert_service_permission_for_caller`].
pub(crate) async fn assert_service_owned_by_caller(
    service_id: i32,
    auth: &temps_auth::AuthContext,
    state: &AppState,
) -> Result<(), Problem> {
    authorize_service_caller(service_id, auth, state, None).await
}

/// [`assert_service_owned_by_caller`], plus: when project-scoped roles are
/// configured, a session/API-key/CLI caller must hold `required` *within* a
/// project the service is linked to, not just be a member of one. Any one
/// linked project is enough, as for linking the service to another project. The
/// instance-level `permission_guard!` alone would let a member whose project
/// role is read-only change a service of that project.
pub(crate) async fn assert_service_permission_for_caller(
    service_id: i32,
    auth: &temps_auth::AuthContext,
    state: &AppState,
    required: Permission,
) -> Result<(), Problem> {
    authorize_service_caller(service_id, auth, state, Some(required)).await
}

async fn authorize_service_caller(
    service_id: i32,
    auth: &temps_auth::AuthContext,
    state: &AppState,
    required: Option<Permission>,
) -> Result<(), Problem> {
    use temps_entities::project_services;

    // For deployment tokens, check against the token's bound project.
    if let Some(token_project_id) = auth.project_id() {
        let linked = project_services::Entity::find()
            .filter(project_services::Column::ServiceId.eq(service_id))
            .filter(project_services::Column::ProjectId.eq(token_project_id))
            .one(state.db.as_ref())
            .await
            .map_err(|e| {
                error!(service_id, error = %e, "assert_service_owned: DB error");
                internal_server_error()
                    .detail("Failed to verify service ownership")
                    .build()
            })?;

        if linked.is_none() {
            return Err(not_found()
                .detail(format!("External service {} not found", service_id))
                .build());
        }
        return Ok(());
    }

    // Session/API-key/CLI caller: verify the service exists (same check as
    // before this fix), then resolve which projects it's linked to for the
    // access decision below.
    //
    // Deliberately a direct `project_services` query, not
    // `ExternalServiceManager::list_service_projects` — that also fetches
    // full project metadata with a `projects` table lookup per linked row,
    // which is unneeded N+1 cost here (only the IDs matter) on a path now
    // shared by every session/API-key/CLI request across 30+ handlers.
    let service = state
        .external_service_manager
        .get_service(service_id)
        .await
        .map_err(|error| match error {
            crate::services::ExternalServiceError::ServiceNotFound { .. } => not_found()
                .detail(format!("External service {} not found", service_id))
                .build(),
            error => {
                tracing::error!(service_id, error = %error, "assert_service_owned: service lookup failed");
                internal_server_error()
                    .detail("Failed to verify service ownership")
                    .build()
            }
        })?;

    let project_ids: Vec<i32> = project_services::Entity::find()
        .filter(project_services::Column::ServiceId.eq(service_id))
        .all(state.db.as_ref())
        .await
        .map_err(|e| {
            error!(service_id, error = %e, "assert_service_owned: failed to resolve linked projects");
            internal_server_error()
                .detail("Failed to verify service ownership")
                .build()
        })?
        .into_iter()
        .map(|link| link.project_id)
        .collect();

    if unlinked_service_creator_may_access(auth.user_id(), &project_ids, service.created_by_user_id)
    {
        return Ok(());
    }

    let checker = state.project_access_checker.as_deref();
    match required {
        None => session_caller_may_access_linked_projects(auth, &project_ids, checker).await,
        Some(required) => {
            session_caller_has_permission_on_linked_projects(
                service_id,
                auth,
                &project_ids,
                checker,
                &required,
            )
            .await
        }
    }
}

fn unlinked_service_creator_may_access(
    user_id: i32,
    project_ids: &[i32],
    created_by_user_id: Option<i32>,
) -> bool {
    project_ids.is_empty() && created_by_user_id == Some(user_id)
}

/// Pure authorization decision for the session/API-key/CLI branch of
/// [`assert_service_owned_by_caller`]: given the projects a service is
/// linked to, may this caller access it?
///
/// * Instance-wide Admin/PlatformAdmin bypasses, matching the documented
///   contract of [`temps_core::ProjectAccessChecker`] (implementations are
///   not required to duplicate that check themselves).
/// * No checker registered (plain OSS, or EE before any team-access grant
///   exists) → allow. This "fail-open-when-unconfigured" behaviour is a
///   documented property of the extension point, not a bug: it's what keeps
///   an EE binary with no grants configured yet behaving identically to OSS.
/// * Checker registered → allow iff the caller can access at least one of
///   the linked projects.
///
/// Extracted as its own function — taking already-resolved data instead of
/// `AppState` — so the decision is unit-testable without a database round
/// trip, the same reasoning as [`deployment_visible_to_caller`] below.
async fn session_caller_may_access_linked_projects(
    auth: &temps_auth::AuthContext,
    project_ids: &[i32],
    checker: Option<&dyn temps_core::ProjectAccessChecker>,
) -> Result<(), Problem> {
    if auth.bypasses_project_membership() {
        return Ok(());
    }

    match checker {
        Some(checker) => {
            require_access_to_any_linked_project(auth.user_id(), project_ids, checker).await
        }
        None => Ok(()),
    }
}

/// Require a project-scoped permission on at least one project linked to the
/// service. Installations without scoped project roles retain the existing
/// membership behavior, while configured roles cannot use an instance-level
/// permission to mutate a service outside their effective project grants.
///
/// Per linked project: `Some(perms)` decides on its own (holds `required` or
/// not); `None` (no scoped opinion) falls back to membership. Both lookups
/// are batched, and any checker error or omitted project denies.
///
/// A refusal is recorded once per request, with the permission that no linked
/// project gave. A failed lookup is logged here; the answer only says that the
/// check could not be made.
async fn session_caller_has_permission_on_linked_projects(
    service_id: i32,
    auth: &temps_auth::AuthContext,
    project_ids: &[i32],
    checker: Option<&dyn temps_core::ProjectAccessChecker>,
    required: &Permission,
) -> Result<(), Problem> {
    if auth.bypasses_project_membership() {
        return Ok(());
    }

    let Some(checker) = checker else {
        return Ok(());
    };
    let required = required.to_string();
    let effective = checker
        .effective_project_permissions_batch(auth.user_id(), project_ids)
        .await
        .map_err(|error| {
            error!(
                service_id,
                user_id = auth.user_id(),
                required_permission = %required,
                project_ids = ?project_ids,
                error = %error,
                "external service permission resolution failed closed"
            );
            internal_server_error()
                .title("Project Permission Check Failed")
                .detail("Could not verify project permissions; please try again")
                .build()
        })?;
    if effective.values().any(
        |permissions| matches!(permissions, Some(permissions) if permissions.contains(&required)),
    ) {
        return Ok(());
    }

    // Projects the checker returned no scoped opinion for. A project it
    // omitted is not in this list, so it can only deny.
    let membership_only: Vec<i32> = effective
        .iter()
        .filter(|(_, permissions)| permissions.is_none())
        .map(|(project_id, _)| *project_id)
        .collect();
    if !membership_only.is_empty() {
        let access = checker
            .user_can_access_projects(auth.user_id(), &membership_only)
            .await
            .map_err(|error| {
                error!(
                    service_id,
                    user_id = auth.user_id(),
                    required_permission = %required,
                    project_ids = ?membership_only,
                    error = %error,
                    "external service membership resolution failed closed"
                );
                internal_server_error()
                    .title("Project Access Check Failed")
                    .detail("Could not verify project access; please try again")
                    .build()
            })?;
        if membership_only
            .iter()
            .any(|project_id| access.get(project_id).copied().unwrap_or(false))
        {
            return Ok(());
        }
    }

    Err(forbidden()
        .detail(format!(
            "The external service is not linked to a project where you have the {required} permission"
        ))
        .permission_denial(PermissionDenialKind::ProjectPermission, Some(required))
        .build())
}

/// Allow iff `user_id` can access at least one of `project_ids`, per the
/// registered [`temps_core::ProjectAccessChecker`]. Fails closed (denies) on
/// any infrastructure error from the checker — a checker that can't verify
/// access must never be treated as "access granted".
///
/// Shared with the credential-reveal path
/// (`handlers::require_service_parameter_project_access`), which enforces
/// the identical rule for a different endpoint.
pub(crate) async fn require_access_to_any_linked_project(
    user_id: i32,
    project_ids: &[i32],
    checker: &dyn temps_core::ProjectAccessChecker,
) -> Result<(), Problem> {
    let mut infrastructure_error = None;
    for project_id in project_ids {
        match checker.user_can_access_project(user_id, *project_id).await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => infrastructure_error = Some(error),
        }
    }

    if let Some(error) = infrastructure_error {
        error!(user_id, error = %error, "Project access check failed");
        return Err(internal_server_error()
            .title("Project Access Check Failed")
            .detail("Could not verify project access; please try again")
            .build());
    }

    Err(forbidden()
        .title("Project Access Denied")
        .detail("Your team membership does not include access to this service")
        .build())
}

/// Pure authorization policy: may a caller see/act on a deployment?
///
/// `caller_project_id` is the project a deployment token is bound to
/// (`AuthContext::project_id()`), or `None` for a session user.
///
/// * `None` (session user) — visible. For the current single-project model a
///   session user may access any project; the strict multi-tenant
///   `project_members` check is tracked in the FIXME on
///   `assert_service_owned_by_caller`.
/// * `Some(pid)` (deployment token) — visible only if the deployment lives in
///   that bound project.
///
/// Extracted as a pure fn so the security rule is unit-testable without
/// constructing an `AppState`.
fn deployment_visible_to_caller(
    deployment_project_id: i32,
    caller_project_id: Option<i32>,
) -> bool {
    match caller_project_id {
        None => true,
        Some(pid) => deployment_project_id == pid,
    }
}

/// A plugin reading a deployment reads the project it belongs to. Entering
/// that project is what lets a grant limited to some projects allow the read,
/// and it is refused when the grant does not cover the project. Nothing
/// happens for a caller that is not a plugin.
fn enter_deployment_project(
    auth: &temps_auth::AuthContext,
    project_id: i32,
) -> Result<(), Problem> {
    match auth.refuse_delegated_project(project_id) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// Verify the caller is allowed to act on the given deployment.
///
/// SECURITY(metrics-security-6): deployment metrics handlers take a deployment
/// `{id}` from the path and check a `Deployments*` permission, but without this
/// they never verify the deployment belongs to the caller — letting any holder
/// of the permission read or toggle metrics on another tenant's deployment by
/// changing the URL id (IDOR). Mirrors `assert_service_owned_by_caller`.
///
/// Returns 404 (not 403) when the deployment isn't visible to the caller, so we
/// don't leak the existence of other tenants' deployments.
async fn assert_deployment_owned_by_caller(
    deployment_id: i32,
    auth: &temps_auth::AuthContext,
    state: &AppState,
) -> Result<(), Problem> {
    use temps_entities::deployments;

    let deployment = deployments::Entity::find_by_id(deployment_id)
        .one(state.db.as_ref())
        .await
        .map_err(|e| {
            error!(deployment_id, error = %e, "assert_deployment_owned: DB error");
            internal_server_error()
                .detail("Failed to verify deployment ownership")
                .build()
        })?;

    let Some(deployment) = deployment else {
        return Err(not_found()
            .detail(format!("Deployment {} not found", deployment_id))
            .build());
    };

    if !deployment_visible_to_caller(deployment.project_id, auth.project_id()) {
        return Err(not_found()
            .detail(format!("Deployment {} not found", deployment_id))
            .build());
    }
    enter_deployment_project(auth, deployment.project_id)?;

    // Session/API-key/CLI caller: `deployment_visible_to_caller` only binds
    // deployment *tokens* to their project, so on its own it let any holder of
    // `DeploymentsRead`/`DeploymentsWrite` read or mutate monitoring state on
    // another tenant's deployment by changing the URL id. Apply the same
    // team-access rule the external-service path already uses — a no-op in OSS
    // where no checker is registered, real enforcement once one is (ADR-028).
    if auth.project_id().is_none() {
        session_caller_may_access_linked_projects(
            auth,
            &[deployment.project_id],
            state.project_access_checker.as_deref(),
        )
        .await
        .map_err(|_| {
            // Mirror the 404 above: don't confirm that a deployment with this
            // id exists in a project the caller cannot see.
            not_found()
                .detail(format!("Deployment {} not found", deployment_id))
                .build()
        })?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Route builder
// ---------------------------------------------------------------------------

pub fn configure_metrics_routes() -> Router<Arc<AppState>> {
    Router::new()
        // External service metrics
        .route(
            "/external-services/{id}/metrics",
            get(get_service_metrics_range),
        )
        .route(
            "/external-services/{id}/metrics/latest",
            get(get_service_metrics_latest),
        )
        .route(
            "/external-services/{id}/metrics/status",
            get(get_service_metrics_status),
        )
        .route(
            "/external-services/{id}/metrics/by-database",
            get(get_service_metrics_by_database),
        )
        .route(
            "/external-services/{id}/metrics/alert-rules",
            get(list_service_alert_rules).post(create_service_alert_rule),
        )
        .route(
            "/external-services/{id}/metrics/alert-rules/{rule_id}",
            put(update_service_alert_rule).delete(delete_service_alert_rule),
        )
        .route(
            "/external-services/{id}/metrics/enable",
            patch(toggle_service_metrics),
        )
        // Deployment metrics
        .route(
            "/deployments/{id}/metrics",
            get(get_deployment_metrics_range),
        )
        .route(
            "/deployments/{id}/metrics/latest",
            get(get_deployment_metrics_latest),
        )
        .route(
            "/deployments/{id}/metrics/enable",
            patch(toggle_deployment_metrics),
        )
        // Node metrics
        .route("/nodes/metrics/cluster", get(get_cluster_metrics_range))
        .route(
            "/nodes/metrics/cluster/latest",
            get(get_cluster_metrics_latest),
        )
        .route("/nodes/metrics/reporting", get(get_node_metrics_reporting))
        .route("/nodes/{id}/metrics", get(get_node_metrics_range))
        .route("/nodes/{id}/metrics/latest", get(get_node_metrics_latest))
        .route("/nodes/{id}/metrics/disk-health", get(get_node_disk_health))
        .route(
            "/nodes/{id}/metrics/alert-rules",
            get(list_node_alert_rules).post(create_node_alert_rule),
        )
        .route(
            "/nodes/{id}/metrics/alert-rules/{rule_id}",
            get(get_node_alert_rule)
                .patch(update_node_alert_rule)
                .delete(delete_node_alert_rule),
        )
}

// ---------------------------------------------------------------------------
// OpenAPI schema contribution
// ---------------------------------------------------------------------------

#[derive(OpenApi)]
#[openapi(
    paths(
        get_service_metrics_range,
        get_service_metrics_latest,
        get_service_metrics_status,
        get_service_metrics_by_database,
        list_service_alert_rules,
        create_service_alert_rule,
        update_service_alert_rule,
        delete_service_alert_rule,
        toggle_service_metrics,
        get_deployment_metrics_range,
        get_deployment_metrics_latest,
        toggle_deployment_metrics,
        get_node_metrics_range,
        get_node_metrics_latest,
        get_node_disk_health,
        get_cluster_metrics_range,
        get_cluster_metrics_latest,
        get_node_metrics_reporting,
        list_node_alert_rules,
        get_node_alert_rule,
        create_node_alert_rule,
        update_node_alert_rule,
        delete_node_alert_rule,
    ),
    components(schemas(
        MetricDataPoint,
        MetricsRangeQuery,
        ClusterMetricsRangeQuery,
        ClusterMetricsLatestQuery,
        NodeMetricsReportingStatus,
        MetricsStatusResponse,
        DatabaseMetricsRow,
        DatabaseMetricsResponse,
        AlertRuleResponse,
        CreateAlertRuleRequest,
        UpdateAlertRuleRequest,
        CreateNodeAlertRuleRequest,
        ToggleServiceMetricsRequest,
        ToggleDeploymentMetricsRequest,
        NodeDiskHealthResponse,
        RaidArrayHealth,
        DriveHealthRow,
    )),
    info(
        title = "Metrics API",
        description = "Time-series metric queries and alert rule management for external services, \
                        deployments, and nodes.",
        version = "1.0.0"
    ),
    tags(
        (name = "Metrics", description = "Metrics query and alert rule endpoints")
    )
)]
pub struct MetricsApiDoc;

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: the per-database breakdown only ever queried Postgres
    /// series, so a MariaDB service's per-schema metrics were never shown.
    #[test]
    fn mariadb_breakdown_reads_per_schema_series() {
        let layout = per_database_layout("mariadb").expect("mariadb has a breakdown");
        assert_eq!(layout.label_key, "schema");
        assert_eq!(layout.size_metric, "mariadb.database_size_bytes");
        assert!(layout.metrics.contains(&layout.size_metric));
        assert!(layout.metrics.iter().all(|m| m.starts_with("mariadb.")));
        assert_eq!(per_database_layout(" MariaDB "), Some(layout));
    }

    #[test]
    fn postgres_breakdown_reads_per_datname_series() {
        let layout = per_database_layout("postgres").expect("postgres has a breakdown");
        assert_eq!(layout.label_key, "datname");
        assert!(layout.metrics.contains(&layout.size_metric));
        assert!(layout.metrics.iter().all(|m| m.starts_with("pg.")));
        // The UI needs the ratio's own volume to tell a stale ratio from a
        // current one.
        assert!(layout.metrics.contains(&"pg.cache_hit_ratio"));
        assert!(layout.metrics.contains(&"pg.cache_blocks_accessed_15m"));
    }

    #[test]
    fn engines_without_per_database_series_have_no_breakdown() {
        for engine in ["redis", "mongodb", "s3", "rustfs", ""] {
            assert_eq!(per_database_layout(engine), None, "{engine}");
        }
    }

    #[test]
    fn cluster_node_ids_are_bounded_and_deduplicated() {
        assert_eq!(parse_node_ids("0, 2,2,5").unwrap(), vec![0, 2, 5]);
        assert!(parse_node_ids("").is_err());
        assert!(parse_node_ids("1,x").is_err());
        assert!(parse_node_ids("-1").is_err());
        let too_many: Vec<String> = (0..=MAX_CLUSTER_NODES as i32)
            .map(|i| i.to_string())
            .collect();
        assert!(parse_node_ids(&too_many.join(",")).is_err());
        let max: Vec<String> = (0..MAX_CLUSTER_NODES as i32)
            .map(|i| i.to_string())
            .collect();
        assert_eq!(
            parse_node_ids(&max.join(",")).unwrap().len(),
            MAX_CLUSTER_NODES
        );
    }

    #[test]
    fn reporting_timestamps_are_utc_with_a_z() {
        use chrono::TimeZone;
        let at = Utc.with_ymd_and_hms(2026, 10, 23, 19, 40, 0).unwrap();
        assert_eq!(iso8601(at), "2026-10-23T19:40:00Z");
        assert_eq!(
            reporting_state_name(temps_metrics::WorkerReportState::AgentTooOld),
            "agent_too_old"
        );
    }

    #[test]
    fn test_histogram_quantile_p50() {
        // Simple 3-bucket histogram: [0,1), [1,2), [2,3)
        let bounds = vec![1.0, 2.0, 3.0];
        let counts = vec![10u64, 20, 10];
        let q50 = histogram_quantile(0.5, &bounds, &counts);
        // 50% of 40 = 20 — falls inside [1,2)
        assert!(
            (1.0..=2.0).contains(&q50),
            "p50 should be in [1,2), got {}",
            q50
        );
    }

    #[test]
    fn test_histogram_quantile_empty_returns_nan() {
        let result = histogram_quantile(0.99, &[], &[]);
        assert!(result.is_nan());
    }

    #[test]
    fn test_histogram_quantile_all_zero_counts_returns_nan() {
        let result = histogram_quantile(0.5, &[1.0, 2.0], &[0, 0]);
        assert!(result.is_nan());
    }

    fn range_query(start: DateTime<Utc>, end: DateTime<Utc>) -> MetricsRangeQuery {
        MetricsRangeQuery {
            metric: "node.cpu_percent".into(),
            range: "1h".into(),
            percentile: None,
            start_time: Some(start),
            end_time: Some(end),
        }
    }

    /// Regression: `percentile` was documented as switching to a histogram
    /// quantile, but every range endpoint ignored it and returned the plain
    /// series. No histogram buckets are collected, so it is refused with the
    /// reason, and no longer documented.
    #[test]
    fn a_percentile_is_refused_instead_of_silently_ignored() {
        let start = Utc::now() - Duration::hours(1);
        let query = MetricsRangeQuery {
            percentile: Some(95.0),
            ..range_query(start, Utc::now())
        };
        let problem = resolve_range_window(&query).expect_err("percentile is not supported");
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        let body = serde_json::to_string(&problem.body).unwrap();
        assert!(body.contains("percentile=95"), "{body}");
        assert!(body.contains("node.cpu_percent"), "{body}");
        assert!(body.contains("proxy.request_duration_p95_ms"), "{body}");

        let spec = serde_json::to_string(&MetricsApiDoc::openapi()).unwrap();
        assert!(
            !spec.contains("\"percentile\""),
            "percentile must not be documented on the range endpoints"
        );
        for path in [
            "/external-services/{id}/metrics",
            "/deployments/{id}/metrics",
            "/nodes/{id}/metrics",
        ] {
            assert!(
                spec.contains(&format!("\"{path}\"")),
                "{path} missing from the spec"
            );
        }
    }

    #[test]
    fn custom_seven_day_window_uses_hourly_step() {
        let start = DateTime::parse_from_rfc3339("2026-08-06T00:00:00Z")
            .expect("valid fixture")
            .with_timezone(&Utc);
        let end = start + Duration::days(7);
        let (_, _, step) = resolve_range_window(&range_query(start, end)).expect("within cap");
        assert_eq!(step, Duration::hours(1));
        let points = (end - start).num_seconds() / step.num_seconds().max(1);
        assert!(points <= temps_core::time_window::MAX_SERIES_POINTS);
    }

    #[test]
    fn custom_one_hour_window_uses_minute_step() {
        let start = DateTime::parse_from_rfc3339("2026-08-13T11:00:00Z")
            .expect("valid fixture")
            .with_timezone(&Utc);
        let end = start + Duration::hours(1);
        let (_, _, step) = resolve_range_window(&range_query(start, end)).expect("within cap");
        assert_eq!(step, Duration::minutes(1));
    }

    #[test]
    fn test_validate_comparator_valid() {
        assert!(validate_comparator(">").is_ok());
        assert!(validate_comparator("<").is_ok());
        assert!(validate_comparator(">=").is_ok());
        assert!(validate_comparator("<=").is_ok());
    }

    #[test]
    fn test_validate_comparator_invalid() {
        assert!(validate_comparator("!=").is_err());
        assert!(validate_comparator("==").is_err());
        assert!(validate_comparator("").is_err());
    }

    #[test]
    fn test_validate_severity_valid() {
        assert!(validate_severity("warning").is_ok());
        assert!(validate_severity("critical").is_ok());
    }

    #[test]
    fn test_validate_severity_invalid() {
        assert!(validate_severity("info").is_err());
        assert!(validate_severity("").is_err());
    }

    // ── alert rule limit (resource exhaustion) ─────────────────────────────

    fn rule_for(service_id: i32, metric: &str) -> monitoring_alert_rules::ActiveModel {
        monitoring_alert_rules::ActiveModel {
            service_id: Set(Some(service_id)),
            deployment_id: Set(None),
            name: Set(format!("rule {metric}")),
            metric_name: Set(metric.to_string()),
            threshold: Set(1.0),
            comparator: Set(">".to_string()),
            severity: Set("warning".to_string()),
            for_duration_secs: Set(0),
            enabled: Set(true),
            silenced_until: Set(None),
            ..Default::default()
        }
    }

    #[test]
    fn alert_rule_limit_maps_to_conflict_with_actionable_detail() {
        let problem = Problem::from(AlertRuleCreateError::LimitReached {
            service_id: 12,
            existing: 100,
            limit: 100,
        });
        assert_eq!(problem.status_code, StatusCode::CONFLICT);
        let body = serde_json::to_value(&problem.body).expect("problem body serializes");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("12") && detail.contains("100"), "{detail}");
        assert_eq!(MAX_ALERT_RULES_PER_SERVICE, 100);
    }

    #[tokio::test]
    async fn alert_rule_creation_stops_at_the_per_service_limit() {
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Skipping alert rule limit test: {error}");
                return;
            }
            Err(error) => panic!("alert rule limit test database setup failed: {error}"),
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let mut service_ids = Vec::new();
        for name in ["limit-a", "limit-b"] {
            let svc = external_services::ActiveModel {
                name: Set(name.to_string()),
                service_type: Set("postgres".to_string()),
                status: Set("running".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                topology: Set("standalone".to_string()),
                consecutive_health_failures: Set(0),
                metrics_enabled: Set(true),
                default_backup_provisioned: Set(false),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("insert external service");
            service_ids.push(svc.id);
        }
        let (a, b) = (service_ids[0], service_ids[1]);

        for metric in ["m.one", "m.two"] {
            insert_alert_rule_within_limit(db.as_ref(), a, rule_for(a, metric), 2)
                .await
                .expect("under the limit");
        }
        let err = insert_alert_rule_within_limit(db.as_ref(), a, rule_for(a, "m.three"), 2)
            .await
            .expect_err("third rule exceeds a limit of 2");
        assert!(
            matches!(
                err,
                AlertRuleCreateError::LimitReached {
                    service_id,
                    existing: 2,
                    limit: 2
                } if service_id == a
            ),
            "unexpected error: {err}"
        );

        // Default seeding and custom rules share the same row lock and budget.
        for index in 2..99 {
            insert_alert_rule_within_limit(
                db.as_ref(),
                a,
                rule_for(a, &format!("custom.{index}")),
                MAX_ALERT_RULES_PER_SERVICE,
            )
            .await
            .expect("fill to one slot below the cap");
        }
        let (seeded, custom) = tokio::join!(
            temps_alarms::seed_default_rules(db.as_ref(), a, "postgres"),
            insert_alert_rule_within_limit(
                db.as_ref(),
                a,
                rule_for(a, "custom.raced"),
                MAX_ALERT_RULES_PER_SERVICE
            ),
        );
        assert!(matches!(
            seeded,
            Err(temps_alarms::DefaultRuleSeedError::Capacity { .. })
        ));
        assert!(custom.is_ok() || matches!(custom, Err(AlertRuleCreateError::LimitReached { .. })));
        let error = temps_alarms::seed_default_rules(db.as_ref(), a, "postgres")
            .await
            .expect_err("full custom-rule budget must report missing defaults");
        assert!(matches!(
            error,
            temps_alarms::DefaultRuleSeedError::Capacity { existing: 100, .. }
        ));
        use sea_orm::PaginatorTrait;
        assert_eq!(
            monitoring_alert_rules::Entity::find()
                .filter(monitoring_alert_rules::Column::ServiceId.eq(a))
                .count(db.as_ref())
                .await
                .unwrap(),
            MAX_ALERT_RULES_PER_SERVICE
        );

        // A failed seed inserts no partial default set. Free capacity and retry:
        // all built-ins are installed, and the retry remains idempotent.
        assert_eq!(
            monitoring_alert_rules::Entity::find()
                .filter(monitoring_alert_rules::Column::ServiceId.eq(a))
                .filter(monitoring_alert_rules::Column::MetricName.like("pg.%"))
                .count(db.as_ref())
                .await
                .unwrap(),
            0
        );
        for index in 2..12 {
            monitoring_alert_rules::Entity::delete_many()
                .filter(monitoring_alert_rules::Column::ServiceId.eq(a))
                .filter(monitoring_alert_rules::Column::MetricName.eq(format!("custom.{index}")))
                .exec(db.as_ref())
                .await
                .unwrap();
        }
        temps_alarms::seed_default_rules(db.as_ref(), a, "postgres")
            .await
            .expect("complete defaults fit after freeing capacity");
        let after_seed = monitoring_alert_rules::Entity::find()
            .filter(monitoring_alert_rules::Column::ServiceId.eq(a))
            .count(db.as_ref())
            .await
            .unwrap();
        assert!(after_seed > 90 && after_seed <= 100);
        temps_alarms::seed_default_rules(db.as_ref(), a, "postgres")
            .await
            .expect("idempotent retry");
        assert_eq!(
            monitoring_alert_rules::Entity::find()
                .filter(monitoring_alert_rules::Column::ServiceId.eq(a))
                .count(db.as_ref())
                .await
                .unwrap(),
            after_seed
        );

        // The limit is per service: another service is unaffected.
        insert_alert_rule_within_limit(db.as_ref(), b, rule_for(b, "m.one"), 2)
            .await
            .expect("other service has its own budget");

        let missing = insert_alert_rule_within_limit(db.as_ref(), -1, rule_for(-1, "m.x"), 2)
            .await
            .expect_err("unknown service");
        assert!(matches!(
            missing,
            AlertRuleCreateError::ServiceNotFound { service_id: -1 }
        ));
    }

    // ── deployment ownership policy (SECURITY metrics-security-6 / IDOR) ───────
    //
    // `deployment_visible_to_caller` is the pure policy behind
    // `assert_deployment_owned_by_caller`. The IDOR fix hinges on a
    // deployment-token caller only seeing deployments in its own bound project,
    // so these assert that rule directly (no AppState needed).

    #[test]
    fn deployment_token_can_see_its_own_project_deployment() {
        // Token bound to project 7, deployment lives in project 7 → visible.
        assert!(deployment_visible_to_caller(7, Some(7)));
    }

    #[test]
    fn deployment_token_cannot_see_other_project_deployment() {
        // Token bound to project 7, deployment lives in project 8 → IDOR blocked.
        assert!(!deployment_visible_to_caller(8, Some(7)));
        // And the symmetric case, to be explicit.
        assert!(!deployment_visible_to_caller(7, Some(8)));
    }

    #[test]
    fn session_user_can_see_any_deployment() {
        // No bound project (session user) → visible under the current
        // single-project model, regardless of the deployment's project.
        assert!(deployment_visible_to_caller(1, None));
        assert!(deployment_visible_to_caller(999, None));
    }

    // ── session-caller project access (SECURITY metrics-security-6) ────────
    //
    // `session_caller_may_access_linked_projects` is the pure policy behind
    // the session/API-key/CLI branch of `assert_service_owned_by_caller`.
    // Unlike deployment tokens (checked above via a direct project_services
    // row match), these callers have no single bound project, so ownership
    // is expressed through the `ProjectAccessChecker` EE extension point —
    // a no-op in OSS, real team-based enforcement in EE.

    #[test]
    fn creator_access_only_applies_while_service_is_unlinked() {
        assert!(unlinked_service_creator_may_access(42, &[], Some(42)));
        assert!(!unlinked_service_creator_may_access(42, &[], Some(7)));
        assert!(!unlinked_service_creator_may_access(42, &[9], Some(42)));
        assert!(!unlinked_service_creator_may_access(42, &[], None));
    }

    struct TestProjectAccessChecker {
        allowed_project_ids: Vec<i32>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for TestProjectAccessChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            if self.fail {
                return Err("checker infrastructure failure".into());
            }
            Ok(self.allowed_project_ids.contains(&project_id))
        }
    }

    struct EffectiveServicePermissionChecker {
        permissions: Option<Vec<String>>,
        member: bool,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for EffectiveServicePermissionChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(self.member)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            _project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(self.permissions.clone())
        }
    }

    fn test_session_auth(role: temps_auth::Role) -> temps_auth::AuthContext {
        let now = chrono::Utc::now();
        let user = temps_entities::users::Model {
            id: 1,
            name: "Test User".to_string(),
            email: "test@example.com".to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        };
        temps_auth::AuthContext::new_session(user, role)
    }

    #[tokio::test]
    async fn session_user_allowed_with_no_checker_registered() {
        // OSS has no team-access concept: an unregistered checker must
        // fail open, identical to the pre-fix behaviour (existence-only).
        let result = session_caller_may_access_linked_projects(
            &test_session_auth(temps_auth::Role::User),
            &[10, 11],
            None,
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn session_admin_bypasses_a_denying_checker() {
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![],
            fail: false,
        };
        let result = session_caller_may_access_linked_projects(
            &test_session_auth(temps_auth::Role::Admin),
            &[10, 11],
            Some(&checker),
        )
        .await;
        assert!(result.is_ok());
    }

    #[test]
    fn a_plugin_limited_to_some_projects_reads_a_deployment_of_one_of_them() {
        let limited = || {
            test_session_auth(temps_auth::Role::Admin).delegated_to_plugin(
                [Permission::DeploymentsRead],
                [(
                    Permission::DeploymentsRead,
                    temps_auth::GrantedProjects::Only([10].into_iter().collect()),
                )],
            )
        };
        // The deployment's project is entered, so the answer is tied to a
        // granted project and may be handed to the plugin.
        let (auth, delegation) = limited();
        assert!(auth.has_permission(&Permission::DeploymentsRead));
        assert!(enter_deployment_project(&auth, 10).is_ok());
        assert!(delegation.verify().is_ok(), "{:?}", delegation.verify());

        // A deployment of another project is refused, administrator or not.
        let (auth, _) = limited();
        assert!(auth.has_permission(&Permission::DeploymentsRead));
        let problem = enter_deployment_project(&auth, 11).expect_err("not granted for 11");
        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);

        // Any other caller is not affected.
        assert!(enter_deployment_project(&test_session_auth(temps_auth::Role::User), 11).is_ok());
    }

    #[tokio::test]
    async fn a_plugin_acting_for_an_administrator_keeps_the_membership_exemption() {
        // A plugin's call carries no role of its own, so a check on the role
        // alone refused an administrator's granted read for a missing team
        // membership the administrator never needed.
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![],
            fail: false,
        };
        let (for_admin, _) = test_session_auth(temps_auth::Role::Admin).delegated_to_plugin(
            [Permission::ExternalServicesRead],
            [(
                Permission::ExternalServicesRead,
                temps_auth::GrantedProjects::All,
            )],
        );
        let result =
            session_caller_may_access_linked_projects(&for_admin, &[10, 11], Some(&checker)).await;
        assert!(result.is_ok());

        // It is the person behind the call who is exempt, not the plugin.
        let (for_user, _) = test_session_auth(temps_auth::Role::User).delegated_to_plugin(
            [Permission::ExternalServicesRead],
            [(
                Permission::ExternalServicesRead,
                temps_auth::GrantedProjects::All,
            )],
        );
        let problem =
            session_caller_may_access_linked_projects(&for_user, &[10, 11], Some(&checker))
                .await
                .expect_err("a member without access to a linked project is refused");
        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn session_user_denied_when_checker_grants_no_linked_project() {
        // This is the actual EE-enforced fix: a non-admin member whose team
        // has no grant on any project the service is linked to is denied,
        // instead of the pre-fix behaviour of "any session user may access
        // any service that exists".
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![99],
            fail: false,
        };
        let problem = session_caller_may_access_linked_projects(
            &test_session_auth(temps_auth::Role::User),
            &[10, 11],
            Some(&checker),
        )
        .await
        .expect_err("no linked project is accessible — must deny");
        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn service_mutation_is_denied_when_project_role_removes_write_permission() {
        let checker = EffectiveServicePermissionChecker {
            permissions: Some(vec![Permission::ExternalServicesRead.to_string()]),
            member: true,
        };

        let problem = session_caller_has_permission_on_linked_projects(
            17,
            &test_session_auth(temps_auth::Role::User),
            &[99],
            Some(&checker),
            &Permission::ExternalServicesWrite,
        )
        .await
        .expect_err("coarse membership must not authorize a service mutation");

        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    /// Project 10 has scoped roles (read only); project 11 has none, so its
    /// membership decides. Failing to resolve permissions denies.
    struct MixedServicePermissionChecker {
        fail: bool,
    }

    #[async_trait::async_trait]
    impl temps_core::ProjectAccessChecker for MixedServicePermissionChecker {
        async fn user_can_access_project(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
            Ok(project_id == 11)
        }

        async fn effective_project_permissions(
            &self,
            _user_id: i32,
            project_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            if self.fail {
                return Err("permission store unavailable".into());
            }
            Ok((project_id == 10).then(|| vec![Permission::ExternalServicesRead.to_string()]))
        }
    }

    #[tokio::test]
    async fn service_mutation_uses_membership_only_where_no_scoped_role_applies() {
        let auth = test_session_auth(temps_auth::Role::User);
        let checker = MixedServicePermissionChecker { fail: false };
        let required = Permission::ExternalServicesWrite;

        session_caller_has_permission_on_linked_projects(
            17,
            &auth,
            &[10, 11],
            Some(&checker),
            &required,
        )
        .await
        .expect("membership of the unscoped project 11 authorizes");

        let problem = session_caller_has_permission_on_linked_projects(
            17,
            &auth,
            &[10],
            Some(&checker),
            &required,
        )
        .await
        .expect_err("project 10's read-only role must not authorize a write");
        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn service_mutation_fails_closed_when_permissions_cannot_be_resolved() {
        let checker = MixedServicePermissionChecker { fail: true };
        let problem = session_caller_has_permission_on_linked_projects(
            17,
            &test_session_auth(temps_auth::Role::User),
            &[11],
            Some(&checker),
            &Permission::ExternalServicesWrite,
        )
        .await
        .expect_err("an unverifiable permission must deny");
        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn service_mutation_falls_back_to_membership_without_scoped_permissions() {
        let checker = EffectiveServicePermissionChecker {
            permissions: None,
            member: true,
        };

        session_caller_has_permission_on_linked_projects(
            17,
            &test_session_auth(temps_auth::Role::User),
            &[99],
            Some(&checker),
            &Permission::ExternalServicesWrite,
        )
        .await
        .expect("unconfigured project roles preserve coarse membership semantics");
    }

    #[tokio::test]
    async fn session_user_allowed_when_checker_grants_one_linked_project() {
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![11],
            fail: false,
        };
        let result = session_caller_may_access_linked_projects(
            &test_session_auth(temps_auth::Role::User),
            &[10, 11],
            Some(&checker),
        )
        .await;
        assert!(result.is_ok());
    }

    // ── OpenAPI registration ───────────────────────────────────────────────
    //
    // `MetricsApiDoc` is NOT the document the server serves. The plugin
    // contributes `ExternalServiceApiDoc` (handlers.rs), which re-lists every
    // metrics operation by hand. A handler added to `MetricsApiDoc` alone
    // compiles, routes, and answers requests — but is absent from
    // `/api-docs/openapi.json`, so `bun run openapi-ts` generates no binding
    // for it and neither the console nor the CLI can call it. That is a silent
    // failure with no compile error and no runtime error; these tests are the
    // only thing that catches it.

    /// `operation_id`s declared by an OpenAPI document, keyed by the path they
    /// sit on so a failure message points at the endpoint, not just the name.
    fn operation_keys(doc: &utoipa::openapi::OpenApi) -> std::collections::BTreeSet<String> {
        doc.paths
            .paths
            .iter()
            .flat_map(|(path, item)| {
                [
                    &item.get,
                    &item.put,
                    &item.post,
                    &item.delete,
                    &item.patch,
                    &item.head,
                    &item.options,
                    &item.trace,
                ]
                .into_iter()
                .flatten()
                .filter_map(move |op| op.operation_id.as_ref().map(|id| format!("{id} ({path})")))
            })
            .collect()
    }

    #[test]
    fn served_openapi_doc_declares_every_metrics_operation() {
        use utoipa::OpenApi as _;

        let metrics = operation_keys(&MetricsApiDoc::openapi());
        let served = operation_keys(&crate::handlers::handlers::ExternalServiceApiDoc::openapi());

        let missing: Vec<_> = metrics.difference(&served).cloned().collect();
        assert!(
            missing.is_empty(),
            "these metrics operations are routed but absent from the served OpenAPI \
             document (ExternalServiceApiDoc in handlers.rs), so no SDK binding is \
             generated for them: {missing:?}"
        );
    }

    #[test]
    fn node_alert_rule_endpoints_are_in_the_served_openapi_doc() {
        use utoipa::OpenApi as _;

        let served = operation_keys(&crate::handlers::handlers::ExternalServiceApiDoc::openapi());
        for expected in [
            "NodeMetricsGetAlertRules (/nodes/{id}/metrics/alert-rules)",
            "NodeMetricsCreateAlertRule (/nodes/{id}/metrics/alert-rules)",
            "NodeMetricsUpdateAlertRule (/nodes/{id}/metrics/alert-rules/{rule_id})",
            "NodeMetricsDeleteAlertRule (/nodes/{id}/metrics/alert-rules/{rule_id})",
        ] {
            assert!(
                served.contains(expected),
                "{expected} missing from the served OpenAPI document; \
                 declared operations: {served:?}"
            );
        }
    }

    #[test]
    fn disk_health_response_explains_unread_drives() {
        use temps_metrics::collector::disk_health::{DriveHealth, NodeDiskHealth};

        let now = Utc::now();
        let none = NodeDiskHealthResponse::new(0, NodeDiskHealth::default(), now);
        assert_eq!(none.setup_path, "/monitoring/server");
        assert_eq!(
            NodeDiskHealthResponse::new(4, NodeDiskHealth::default(), now).setup_path,
            "/settings/nodes/4"
        );
        assert!(!none.reported);
        assert!(none
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("not reported"));

        let partial = NodeDiskHealthResponse::new(
            0,
            NodeDiskHealth {
                reported: true,
                drives: vec![DriveHealth {
                    device: "nvme0".into(),
                    wear_percent: Some(12.0),
                    ..Default::default()
                }],
                drives_detected: 3,
                drives_read: 1,
                reported_at: Some(now - Duration::minutes(1)),
                ..Default::default()
            },
            now,
        );
        let reason = partial.reason.expect("two drives were not read");
        assert!(reason.contains("2 of 3"), "{reason}");
        assert!(reason.contains("smartctl"), "{reason}");
        assert_eq!(partial.drives[0].wear_percent, Some(12.0));

        let complete = NodeDiskHealthResponse::new(
            0,
            NodeDiskHealth {
                reported: true,
                drives_detected: 1,
                drives_read: 1,
                ..Default::default()
            },
            now,
        );
        assert!(complete.reason.is_none());
    }

    /// The store keeps returning the last values a node sent after it stops
    /// reporting, so old health must be called out instead of passing as
    /// current.
    #[test]
    fn disk_health_from_a_node_that_stopped_reporting_is_marked_stale() {
        use temps_metrics::collector::disk_health::{NodeDiskHealth, RaidArrayStatus};

        let now = Utc::now();
        let health = |age_minutes: i64| NodeDiskHealth {
            reported: true,
            raid_arrays: vec![RaidArrayStatus {
                name: "md0".into(),
                degraded: false,
                devices_failed: 0,
            }],
            drives_detected: 1,
            drives_read: 1,
            reported_at: Some(now - Duration::minutes(age_minutes)),
            ..Default::default()
        };

        let stale = NodeDiskHealthResponse::new(3, health(DISK_HEALTH_MAX_AGE_MINUTES + 50), now);
        assert!(
            stale.stale,
            "old health must be flagged, not only explained"
        );
        let reason = stale.reason.expect("old health must be explained");
        assert!(reason.contains("not reported metrics since"), "{reason}");
        assert!(reason.contains("not its current state"), "{reason}");
        assert_eq!(
            stale.raid_arrays.len(),
            1,
            "the last values are still shown"
        );

        let fresh = NodeDiskHealthResponse::new(3, health(2), now);
        assert!(!fresh.stale);
        assert!(fresh.reason.is_none(), "{:?}", fresh.reason);
    }

    #[test]
    fn disk_health_endpoint_is_in_the_served_openapi_doc() {
        use utoipa::OpenApi as _;

        let served = operation_keys(&crate::handlers::handlers::ExternalServiceApiDoc::openapi());
        assert!(
            served.contains("NodeMetricsGetDiskHealth (/nodes/{id}/metrics/disk-health)"),
            "disk-health endpoint missing from the served OpenAPI document: {served:?}"
        );
    }

    #[tokio::test]
    async fn session_user_denied_when_checker_infrastructure_fails() {
        // Fail-closed: a checker that cannot verify access must never be
        // treated as "access granted".
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![],
            fail: true,
        };
        let problem = session_caller_may_access_linked_projects(
            &test_session_auth(temps_auth::Role::User),
            &[10],
            Some(&checker),
        )
        .await
        .expect_err("checker infrastructure failure must deny, not allow");
        assert_eq!(
            problem.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// Deployment metrics used the same team-access rule only for deployment
    /// tokens; a session user with `DeploymentsRead` could read or toggle
    /// monitoring on any deployment id (IDOR). The session path now runs
    /// through the checker too, so a member with no grant on the deployment's
    /// project is denied.
    #[tokio::test]
    async fn session_user_denied_for_deployment_in_unreachable_project() {
        let checker = TestProjectAccessChecker {
            allowed_project_ids: vec![7],
            fail: false,
        };
        // The deployment lives in project 42, which this member cannot reach.
        let problem = session_caller_may_access_linked_projects(
            &test_session_auth(temps_auth::Role::User),
            &[42],
            Some(&checker),
        )
        .await
        .expect_err("deployment's project is not accessible — must deny");
        assert_eq!(problem.into_response().status(), StatusCode::FORBIDDEN);
    }

    /// The pure visibility rule still binds deployment tokens to their own
    /// project, and (by itself) says nothing about session users — which is
    /// exactly why the session path needs the checker above.
    #[test]
    fn deployment_token_is_bound_to_its_own_project() {
        assert!(deployment_visible_to_caller(42, Some(42)));
        assert!(!deployment_visible_to_caller(42, Some(7)));
        assert!(
            deployment_visible_to_caller(42, None),
            "session users are not constrained by this fn — the checker is"
        );
    }

    mod node_alert_rule_reads {
        use super::*;
        use sea_orm::MockDatabase;
        use tower::ServiceExt;

        struct NoopAuditLogger;

        #[async_trait::async_trait]
        impl temps_core::AuditLogger for NoopAuditLogger {
            async fn create_audit_log(
                &self,
                _operation: &dyn temps_core::AuditOperation,
            ) -> temps_core::AuditResult<()> {
                Ok(())
            }
        }

        fn state(db: MockDatabase) -> Arc<AppState> {
            let db = Arc::new(db.into_connection());
            let encryption_service = Arc::new(temps_core::EncryptionService::new_from_password(
                "node-alert-rule-read-test",
            ));
            let docker = Arc::new(
                bollard::Docker::connect_with_local_defaults()
                    .expect("Docker client configuration should be available"),
            );
            let manager = Arc::new(crate::services::ExternalServiceManager::new(
                db.clone(),
                encryption_service,
                docker,
                Arc::new(temps_dns::DnsRegistry::new(db.clone())),
            ));
            Arc::new(AppState {
                external_service_manager: manager.clone(),
                data_import_service: crate::handlers::types::test_support::data_import_service(
                    manager.clone(),
                    db.clone(),
                ),
                sensitive_action_authorizer:
                    crate::handlers::types::test_support::allow_sensitive_actions(),
                audit_service: Arc::new(NoopAuditLogger),
                query_service: Arc::new(crate::QueryService::new(manager)),
                health_monitor: None,
                metrics_store: None,
                worker_metrics_status: None,
                db: db.clone(),
                api_key_service: Arc::new(temps_auth::ApiKeyService::new(db)),
                config_service: None,
                telemetry: Arc::new(temps_core::NoopTelemetryReporter),
                project_access_checker: None,
                application_network_reconciler: None,
                notification_service: Arc::new(crate::handlers::types::StaticNotificationService {
                    destinations: Some(0),
                }),
            })
        }

        fn rule(id: i32, node_id: i32) -> monitoring_alert_rules::Model {
            monitoring_alert_rules::Model {
                id,
                service_id: None,
                deployment_id: None,
                node_id: Some(node_id),
                name: "High disk".to_string(),
                metric_name: "node.disk_percent".to_string(),
                threshold: 90.0,
                comparator: ">".to_string(),
                severity: "critical".to_string(),
                for_duration_secs: 300,
                enabled: true,
                silenced_until: None,
                breach_started_at: None,
            }
        }

        async fn get(
            state: Arc<AppState>,
            auth: Option<temps_auth::AuthContext>,
        ) -> (StatusCode, serde_json::Value) {
            let mut request = axum::http::Request::builder()
                .uri("/nodes/7/metrics/alert-rules/5")
                .body(axum::body::Body::empty())
                .expect("request");
            if let Some(auth) = auth {
                request.extensions_mut().insert(auth);
            }
            let response = configure_metrics_routes()
                .with_state(state)
                .oneshot(request)
                .await
                .expect("router answers");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            (status, serde_json::from_slice(&bytes).unwrap_or_default())
        }

        #[tokio::test]
        async fn one_node_rule_needs_a_token_and_settings_read() {
            let empty = || state(MockDatabase::new(sea_orm::DatabaseBackend::Postgres));
            let (status, _) = get(empty(), None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            // A plain user cannot read platform settings; nothing is queried.
            let (status, _) = get(empty(), Some(test_session_auth(temps_auth::Role::User))).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn one_node_rule_reads_back_or_is_a_404_naming_it() {
            let found = state(
                MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([vec![rule(5, 7)]]),
            );
            let (status, body) = get(found, Some(test_session_auth(temps_auth::Role::Admin))).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["id"], 5);
            assert_eq!(body["metric_name"], "node.disk_percent");

            let missing = state(
                MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                    .append_query_results([Vec::<monitoring_alert_rules::Model>::new()]),
            );
            let (status, body) =
                get(missing, Some(test_session_auth(temps_auth::Role::Admin))).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let detail = body["detail"].as_str().unwrap_or_default();
            assert!(detail.contains('5') && detail.contains('7'), "{detail}");
        }
    }
}
