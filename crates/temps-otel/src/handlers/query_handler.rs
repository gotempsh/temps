// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Query handlers for the monitoring UI.
//!
//! These endpoints are authenticated via the standard RequireAuth flow
//! (JWT/session) since they are accessed by the Temps dashboard, not by
//! OTel collectors.

use crate::error::OtelError;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tracing::warn;
use utoipa::ToSchema;

use crate::handlers::audit::{CrossProjectTraceSiblingsReadAudit, UnifiedTraceReadAudit};
use crate::services::cross_project::is_valid_trace_id;
use crate::services::{CrossProjectTraceError, SiblingRef, UnifiedTrace};
use crate::types::*;
use crate::OtelAppState;
use temps_authz::{
    deny_deployment_token, permission_guard, project_access_guard, project_scope_guard, RequireAuth,
};
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, ProblemDetails, RequestMetadata};

// ── Request DTOs ────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct MetricQueryParams {
    pub project_id: i32,
    pub metric_name: Option<String>,
    pub service_name: Option<String>,
    pub environment: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub bucket_interval: Option<String>,
    pub limit: Option<u64>,
    /// Restrict to a single metric type: gauge | sum | histogram |
    /// exponential_histogram | summary. Unknown values are ignored (no filter).
    pub metric_type: Option<String>,
    /// Aggregation applied per bucket: avg (default) | sum | min | max | count |
    /// rate | p50/p95/p99 | quantile:0.95. Unknown values fall back to avg.
    pub aggregation: Option<String>,
    /// Exact-match data-point label filters as comma-separated `key=value`
    /// pairs, e.g. `http.method=GET,http.status_code=200`. Keys must match the
    /// metric-name allowlist `[a-zA-Z0-9_.:-]`.
    pub label_filters: Option<String>,
    /// Comma-separated label keys to group the series by, e.g.
    /// `http.method,http.route`. Each key must match the allowlist.
    pub group_by: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MetricLabelKeysParams {
    pub project_id: i32,
    pub metric_name: String,
    /// Window start (RFC 3339). Defaults to 24h before `end_time`.
    pub start_time: Option<String>,
    /// Window end (RFC 3339). Defaults to now.
    pub end_time: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MetricLabelValuesParams {
    pub project_id: i32,
    pub metric_name: String,
    pub label_key: String,
    /// Window start (RFC 3339). Defaults to 24h before `end_time`.
    pub start_time: Option<String>,
    /// Window end (RFC 3339). Defaults to now.
    pub end_time: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TraceQueryParams {
    pub project_id: i32,
    pub trace_id: Option<String>,
    pub service_name: Option<String>,
    pub status: Option<String>,
    pub min_duration_ms: Option<f64>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    /// Filter by span attributes as comma-separated key=value pairs.
    /// e.g. "gen_ai.system=openai,gen_ai.request.model=gpt-4"
    pub attributes: Option<String>,
    /// Filter by span name pattern (ILIKE).
    pub name_pattern: Option<String>,
    /// Sort field for the trace-summaries list: "start_time" (default) or
    /// "duration". Anything else falls back to start_time.
    pub sort_by: Option<String>,
    /// Sort direction: "asc" or "desc" (default).
    pub sort_order: Option<String>,
    /// Whether to compute `total` on the trace-summaries list. Defaults to
    /// true. Set false when the caller only needs the page itself (an
    /// existence probe, a poll, an infinite-scroll feed): the total is a
    /// second aggregation over the whole window, and skipping it removes one
    /// of the two queries the endpoint would otherwise issue.
    pub include_total: Option<bool>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

/// Query parameters for `GET /otel/span-stats`.
///
/// Every filter is optional. With no project selection, report across all accessible
/// projects. Pass `project_id` for
/// one project, or `project_ids` (comma-separated) to rank operations across
/// several at once. Each project is access-checked individually.
#[derive(Debug, Deserialize)]
pub struct SpanStatsQueryParams {
    /// Single project to report on. Ignored when `project_ids` is given.
    pub project_id: Option<i32>,
    /// Comma-separated project ids, e.g. `4,5,6`. At most
    /// [`SPAN_STATS_MAX_PROJECTS`].
    pub project_ids: Option<String>,
    /// Window start (RFC 3339). Defaults to 24h before `end_time`.
    pub start_time: Option<String>,
    /// Window end (RFC 3339). Defaults to now.
    pub end_time: Option<String>,
    pub service_name: Option<String>,
    /// Exact span name — "how slow did *this* operation get?".
    pub span_name: Option<String>,
    /// Substring match on the span name (case-insensitive).
    pub name_pattern: Option<String>,
    /// `server` | `client` | `internal` | `producer` | `consumer`.
    pub kind: Option<String>,
    /// `ok` | `error` | `unset`. `error` answers "how slow are the failures?".
    pub status: Option<String>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    /// Span attribute filters as comma-separated `key=value` pairs.
    pub attributes: Option<String>,
    /// Ignore spans faster than this before aggregating.
    pub min_duration_ms: Option<f64>,
    /// Drop operations with fewer than this many samples (default 1).
    pub min_count: Option<u64>,
    /// `total_time` (default) | `p50` | `p95` | `p99` | `max` | `avg` |
    /// `stddev` | `count` | `errors` | `error_rate` | `variability` | `tail_ratio`.
    pub sort_by: Option<String>,
    /// `asc` | `desc` (default).
    pub sort_order: Option<String>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    /// Apdex threshold `T` in milliseconds (default
    /// [`DEFAULT_APDEX_THRESHOLD_MS`]): spans at or under `T` satisfy, up to
    /// `4T` tolerate, slower ones frustrate.
    pub apdex_threshold_ms: Option<f64>,
}

/// The Apdex threshold when the caller names none: half a second, the
/// conventional default for a web request.
pub const DEFAULT_APDEX_THRESHOLD_MS: f64 = 500.0;
/// The largest Apdex threshold accepted: ten minutes.
pub const MAX_APDEX_THRESHOLD_MS: f64 = 600_000.0;

/// The Apdex threshold to score with, or a 400 naming the bad value.
fn apdex_threshold(requested: Option<f64>) -> Result<f64, Problem> {
    let threshold = requested.unwrap_or(DEFAULT_APDEX_THRESHOLD_MS);
    if !threshold.is_finite() || threshold <= 0.0 || threshold > MAX_APDEX_THRESHOLD_MS {
        return Err(temps_core::error_builder::bad_request()
            .title("Invalid Apdex threshold")
            .detail(format!(
                "apdex_threshold_ms must be greater than 0 and at most {MAX_APDEX_THRESHOLD_MS}, got {threshold}"
            ))
            .build());
    }
    Ok(threshold)
}

/// Response for `GET /otel/span-stats`.
#[derive(Debug, Serialize, ToSchema)]
pub struct SpanStatsResponse {
    pub data: Vec<SpanStats>,
    /// Total number of distinct operations matching the filters, for pagination.
    pub total: u64,
    /// The window actually aggregated, echoed back because it is defaulted
    /// server-side when the caller omits it.
    #[schema(value_type = String, format = DateTime)]
    pub start_time: DateTime<Utc>,
    #[schema(value_type = String, format = DateTime)]
    pub end_time: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub struct LogQueryParams {
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub severity: Option<String>,
    pub service_name: Option<String>,
    pub search: Option<String>,
    pub trace_id: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub attribute_key: Option<String>,
    pub attribute_value: Option<String>,
    pub attribute_type: Option<LogAttributeType>,
    pub attribute_op: Option<LogAttributeOperator>,
    /// Only what the platform recorded about this workload (its kind and
    /// numeric id), within the project. Pair with `workload_id`.
    pub workload_kind: Option<String>,
    pub workload_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct InsightQueryParams {
    pub status: Option<String>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct HealthQueryParams {
    pub environment_id: Option<i32>,
}

// ── Response DTOs ───────────────────────────────────────────────────

#[derive(Debug, Serialize, ToSchema)]
pub struct OtelMetricsResponse {
    pub data: Vec<MetricBucket>,
    pub count: usize,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OtelMetricNamesResponse {
    pub names: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OtelMetricLabelKeysResponse {
    pub keys: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OtelMetricLabelValuesResponse {
    pub values: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TracesResponse {
    pub data: Vec<SpanRecord>,
    pub count: usize,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TraceSummariesResponse {
    pub data: Vec<TraceSummary>,
    /// Total traces matching the filters, ignoring pagination. Omitted when
    /// the request passed `include_total=false`, in which case the caller
    /// asked not to pay for the count — treat its absence as "unknown", not
    /// as zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LogsResponse {
    pub data: Vec<LogRecord>,
    pub count: usize,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct InsightsResponse {
    pub data: Vec<Insight>,
    pub count: usize,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HealthResponse {
    pub summaries: Vec<HealthSummary>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct QuotaResponse {
    pub quota: StorageQuota,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HasTracesResponse {
    pub has_traces: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineStatsResponse {
    pub stats: PipelineStats,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct IngestErrorsResponse {
    /// Failure groups, most recently seen first.
    pub errors: Vec<IngestErrorSummary>,
}

#[derive(Debug, Deserialize)]
pub struct IngestErrorsQuery {
    /// Max groups to return. Defaults to 20, capped at 100.
    pub limit: Option<u32>,
}

/// One `(timestamp, value)` sample in a pipeline series.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PipelineHistoryPoint {
    /// ISO 8601 timestamp with `Z` suffix (bucket start).
    pub time: String,
    /// Bucket value — the mean per-sample delta, see [`PipelineSeries`].
    pub value: f64,
}

/// One charted counter over the requested window.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PipelineSeries {
    /// Metric name, e.g. `otel.spans_dropped`.
    pub name: String,
    /// Buckets in ascending time order. Empty when the window predates the
    /// first sample (a freshly started server has no history yet).
    pub points: Vec<PipelineHistoryPoint>,
}

/// Time-series history for every counter the pipeline-stats sampler publishes.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PipelineHistoryResponse {
    /// One entry per sampled counter, always the full set in a stable order —
    /// a counter with no data yet is present with an empty `points`, never
    /// omitted, so the client can render an empty chart instead of dropping
    /// the panel.
    pub series: Vec<PipelineSeries>,
    /// Resolved window start (ISO 8601, `Z`).
    pub start_time: String,
    /// Resolved window end (ISO 8601, `Z`).
    pub end_time: String,
    /// Bucket width actually used, in seconds. Server-derived from the window
    /// so a caller cannot request 1-minute buckets over 7 days.
    pub step_seconds: i64,
    /// Interval the sampler writes at, in seconds. The client needs this to
    /// label values honestly: a bucket is the *mean delta per sample*, so
    /// "events per `sample_interval_seconds`", not a bucket total.
    pub sample_interval_seconds: i64,
}

#[derive(Debug, Deserialize)]
pub struct PipelineHistoryQuery {
    /// Preset window: `1h` | `6h` | `24h` | `7d`. Ignored when both
    /// `start_time` and `end_time` are given.
    pub range: Option<String>,
    /// Explicit window start (RFC 3339). Must be paired with `end_time`.
    pub start_time: Option<DateTime<Utc>>,
    /// Explicit window end (RFC 3339). Must be paired with `start_time`.
    pub end_time: Option<DateTime<Utc>>,
}

// ── GenAI-specific DTOs ─────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct GenAiQueryParams {
    pub project_id: i32,
    pub service_name: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    /// Filter by gen_ai.system (e.g. "openai", "anthropic").
    pub gen_ai_system: Option<String>,
    /// Filter by gen_ai.request.model (e.g. "gpt-6.2-sol", "claude-sonnet-5-5").
    pub gen_ai_model: Option<String>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GenAiTraceSummariesResponse {
    pub data: Vec<GenAiTraceSummary>,
    pub total: u64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GenAiTraceDetailResponse {
    pub trace_id: String,
    pub spans: Vec<GenAiSpanDetail>,
    pub span_count: usize,
    pub events: Vec<GenAiEvent>,
    pub event_count: usize,
}

// ── Handlers ────────────────────────────────────────────────────────

fn parse_datetime(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc))
}

type OptionalTimeWindow = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

fn trace_summary_window(
    exact_trace: bool,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<OptionalTimeWindow, Problem> {
    if exact_trace {
        return Ok((start, end));
    }
    let end = end.unwrap_or(now);
    let start = start.unwrap_or_else(|| end - chrono::Duration::hours(24));
    if start >= end || end - start > chrono::Duration::days(31) {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Trace Time Range")
            .with_detail("Use a trace time window greater than zero and no longer than 31 days"));
    }
    Ok((Some(start), Some(end)))
}

/// Resolve an optional RFC-3339 (start, end) pair into a concrete window for the
/// label-discovery queries. Missing `end` → now; missing `start` → 24h before
/// `end`. Keeping the window bounded is what keeps the sampled scans cheap.
fn discovery_window(
    start: Option<&str>,
    end: Option<&str>,
) -> (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) {
    let end = end
        .and_then(parse_datetime)
        .unwrap_or_else(chrono::Utc::now);
    let start = start
        .and_then(parse_datetime)
        .unwrap_or_else(|| end - chrono::Duration::hours(24));
    (start, end)
}

#[derive(Debug, Deserialize)]
pub struct TraceDetailWindowParams {
    pub start_time: Option<String>,
    pub end_time: Option<String>,
}

async fn detail_window(
    state: &OtelAppState,
    project_id: i32,
    trace_id: &str,
    params: &TraceDetailWindowParams,
) -> Result<(DateTime<Utc>, DateTime<Utc>), Problem> {
    let invalid = || {
        problemdetails::new(StatusCode::BAD_REQUEST)
        .with_title("Invalid Trace Time Range")
        .with_detail("Provide both start_time and end_time as RFC 3339 dates, with a window greater than zero and no longer than 31 days")
    };
    match (&params.start_time, &params.end_time) {
        (Some(start), Some(end)) => {
            let start = parse_datetime(start).ok_or_else(invalid)?;
            let end = parse_datetime(end).ok_or_else(invalid)?;
            if start >= end || end - start > chrono::Duration::days(31) {
                return Err(invalid());
            }
            Ok((start, end))
        }
        (None, None) => {
            let hint = state
                .otel_service
                .trace_window_hint(project_id, trace_id)
                .await?;
            if let Some(first_seen) = hint {
                let start = first_seen - chrono::Duration::minutes(5);
                Ok((start, start + chrono::Duration::hours(24)))
            } else {
                let end = Utc::now();
                Ok((end - chrono::Duration::hours(24), end))
            }
        }
        _ => Err(invalid()),
    }
}

pub(super) fn parse_attributes(s: &str) -> BTreeMap<String, String> {
    s.split(',')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let key = parts.next()?.trim();
            let value = parts.next()?.trim();
            if key.is_empty() {
                return None;
            }
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

/// Parse a metric type query token into the typed enum. Unknown → `None`.
fn parse_metric_type(s: &str) -> Option<MetricType> {
    match s.trim().to_ascii_lowercase().as_str() {
        "gauge" => Some(MetricType::Gauge),
        "sum" | "counter" => Some(MetricType::Sum),
        "histogram" => Some(MetricType::Histogram),
        "exponential_histogram" | "exp_histogram" => Some(MetricType::ExponentialHistogram),
        "summary" => Some(MetricType::Summary),
        _ => None,
    }
}

/// Parse a comma-separated list of label keys, trimming and dropping empties.
fn parse_label_keys(s: &str) -> Vec<String> {
    s.split(',')
        .map(|k| k.trim())
        .filter(|k| !k.is_empty())
        .map(|k| k.to_string())
        .collect()
}

/// Parse comma-separated `key=value` label filters into ordered pairs.
fn parse_label_filters(s: &str) -> Vec<(String, String)> {
    parse_attributes(s).into_iter().collect()
}

/// Query metrics with time bucketing.
#[utoipa::path(
    tag = "Telemetry Metrics",
    get,
    path = "/otel/metrics",
    params(
        ("project_id" = i32, Query, description = "Project ID"),
        ("metric_name" = Option<String>, Query, description = "Filter by metric name"),
        ("service_name" = Option<String>, Query, description = "Filter by service name"),
        ("environment" = Option<String>, Query, description = "Filter by deployment environment"),
        ("start_time" = Option<String>, Query, description = "Start time (RFC 3339)"),
        ("end_time" = Option<String>, Query, description = "End time (RFC 3339)"),
        ("bucket_interval" = Option<String>, Query, description = "Bucket interval (e.g. '1 hour', '5 minutes')"),
        ("limit" = Option<u64>, Query, description = "Max buckets to return (default: 1000)"),
        ("metric_type" = Option<String>, Query, description = "Filter by metric type (gauge, sum, histogram, exponential_histogram, summary)"),
        ("aggregation" = Option<String>, Query, description = "Per-bucket aggregation: avg (default), sum, min, max, count, rate, p50/p95/p99, quantile:0.95"),
        ("label_filters" = Option<String>, Query, description = "Comma-separated key=value data-point label filters (keys must match [a-zA-Z0-9_.:-])"),
        ("group_by" = Option<String>, Query, description = "Comma-separated label keys to group series by"),
    ),
    responses(
        (status = 200, description = "Metrics data", body = OtelMetricsResponse),
        (status = 400, description = "Invalid label key", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn query_metrics(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<MetricQueryParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, params.project_id);
    project_access_guard!(auth, params.project_id, state.project_access_checker);

    let query = MetricQuery {
        project_id: params.project_id,
        metric_name: params.metric_name,
        service_name: params.service_name,
        environment: params.environment,
        start_time: params.start_time.as_deref().and_then(parse_datetime),
        end_time: params.end_time.as_deref().and_then(parse_datetime),
        bucket_interval: params.bucket_interval,
        limit: params.limit,
        metric_type: params.metric_type.as_deref().and_then(parse_metric_type),
        label_filters: params
            .label_filters
            .as_deref()
            .map(parse_label_filters)
            .unwrap_or_default(),
        group_by: params
            .group_by
            .as_deref()
            .map(parse_label_keys)
            .unwrap_or_default(),
        aggregation: params
            .aggregation
            .as_deref()
            .map(MetricAggregation::parse)
            .unwrap_or_default(),
    };

    let data = state.otel_service.query_metrics(query).await?;
    let count = data.len();

    Ok(Json(OtelMetricsResponse { data, count }))
}

/// List distinct metric names for a project.
#[utoipa::path(
    tag = "Telemetry Metrics",
    get,
    path = "/otel/metric-names/{project_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
    ),
    responses(
        (status = 200, description = "List of metric names", body = OtelMetricNamesResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_metric_names(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let names = state.otel_service.list_metric_names(project_id).await?;
    Ok(Json(OtelMetricNamesResponse { names }))
}

/// List the attribute (label) keys observed on a metric — powers the
/// label-filter key autocomplete.
#[utoipa::path(
    tag = "Telemetry Metrics",
    get,
    path = "/otel/metric-label-keys",
    params(
        ("project_id" = i32, Query, description = "Project ID"),
        ("metric_name" = String, Query, description = "Metric to inspect"),
        ("start_time" = Option<String>, Query, description = "Window start (RFC 3339); defaults to 24h before end"),
        ("end_time" = Option<String>, Query, description = "Window end (RFC 3339); defaults to now"),
    ),
    responses(
        (status = 200, description = "Distinct label keys", body = OtelMetricLabelKeysResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_metric_label_keys(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<MetricLabelKeysParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project's telemetry
    // (no-op for user/API-key/session auth).
    project_scope_guard!(auth, params.project_id);
    project_access_guard!(auth, params.project_id, state.project_access_checker);

    let (start, end) = discovery_window(params.start_time.as_deref(), params.end_time.as_deref());
    let keys = state
        .otel_service
        .list_metric_label_keys(params.project_id, &params.metric_name, start, end)
        .await?;
    Ok(Json(OtelMetricLabelKeysResponse { keys }))
}

/// List the distinct values seen for a label key on a metric — powers value
/// autocomplete once a key is chosen.
#[utoipa::path(
    tag = "Telemetry Metrics",
    get,
    path = "/otel/metric-label-values",
    params(
        ("project_id" = i32, Query, description = "Project ID"),
        ("metric_name" = String, Query, description = "Metric to inspect"),
        ("label_key" = String, Query, description = "Label key whose values to list (must match [a-zA-Z0-9_.:-])"),
        ("start_time" = Option<String>, Query, description = "Window start (RFC 3339); defaults to 24h before end"),
        ("end_time" = Option<String>, Query, description = "Window end (RFC 3339); defaults to now"),
    ),
    responses(
        (status = 200, description = "Distinct label values", body = OtelMetricLabelValuesResponse),
        (status = 400, description = "Invalid label key", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_metric_label_values(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<MetricLabelValuesParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project's telemetry
    // (no-op for user/API-key/session auth).
    project_scope_guard!(auth, params.project_id);
    project_access_guard!(auth, params.project_id, state.project_access_checker);

    let (start, end) = discovery_window(params.start_time.as_deref(), params.end_time.as_deref());
    let values = state
        .otel_service
        .list_metric_label_values(
            params.project_id,
            &params.metric_name,
            &params.label_key,
            start,
            end,
        )
        .await?;
    Ok(Json(OtelMetricLabelValuesResponse { values }))
}

/// Query trace spans with optional filters.
///
/// Each returned span has a `duration_ms` field (float, milliseconds) — this is
/// the ONLY field guaranteed to be in milliseconds. Spans also carry an
/// `attributes` map of raw key/value pairs exactly as reported by the
/// instrumenting library: numeric attribute values may be seconds, milliseconds,
/// microseconds, or nanoseconds depending on that library's convention, and
/// nothing in this response labels the unit. Never assume an attribute's
/// numeric value shares `duration_ms`'s unit, and never state a duration in
/// milliseconds unless it came from a `duration_ms` field.
#[utoipa::path(
    tag = "Traces",
    get,
    path = "/otel/traces",
    params(
        ("project_id" = i32, Query, description = "Project ID"),
        ("trace_id" = Option<String>, Query, description = "Filter by trace ID"),
        ("service_name" = Option<String>, Query, description = "Filter by service name"),
        ("status" = Option<String>, Query, description = "Filter by status (OK, ERROR, UNSET)"),
        ("min_duration_ms" = Option<f64>, Query, description = "Minimum span duration in ms"),
        ("start_time" = Option<String>, Query, description = "Start time (RFC 3339)"),
        ("end_time" = Option<String>, Query, description = "End time (RFC 3339)"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("deployment_id" = Option<i32>, Query, description = "Filter by deployment ID"),
        ("attributes" = Option<String>, Query, description = "Filter by span attributes as comma-separated key=value pairs, e.g. \"gen_ai.system=openai,gen_ai.request.model=gpt-4\""),
        ("name_pattern" = Option<String>, Query, description = "Filter by span name pattern (ILIKE)"),
        ("limit" = Option<u64>, Query, description = "Max spans to return (default: 100, max: 1000)"),
        ("offset" = Option<u64>, Query, description = "Offset for pagination"),
    ),
    responses(
        (status = 200, description = "Trace spans", body = TracesResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn query_traces(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<TraceQueryParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, params.project_id);
    project_access_guard!(auth, params.project_id, state.project_access_checker);

    let status = params.status.as_deref().map(|s| match s {
        "OK" | "ok" => SpanStatusCode::Ok,
        "ERROR" | "error" => SpanStatusCode::Error,
        _ => SpanStatusCode::Unset,
    });

    let query = TraceQuery {
        attribute_path: None,
        project_id: params.project_id,
        trace_id: params.trace_id,
        service_name: params.service_name,
        status,
        min_duration_ms: params.min_duration_ms,
        start_time: params.start_time.as_deref().and_then(parse_datetime),
        end_time: params.end_time.as_deref().and_then(parse_datetime),
        environment_id: params.environment_id,
        deployment_id: params.deployment_id,
        attributes: params
            .attributes
            .as_deref()
            .map(parse_attributes)
            .filter(|m| !m.is_empty()),
        name_pattern: params.name_pattern.clone(),
        root_only: false,
        // Sorting only applies to the trace-summaries list, not raw span queries.
        sort_by: TraceSortField::default(),
        sort_order: SortOrder::default(),
        limit: params.limit,
        offset: params.offset,
    };

    let data = state.otel_service.query_spans(query).await?;
    let count = data.len();

    Ok(Json(TracesResponse { data, count }))
}

/// Query trace summaries — one row per trace with span count, error count,
/// root span info, and proper trace-level pagination.
#[utoipa::path(
    tag = "Traces",
    get,
    path = "/otel/trace-summaries",
    params(
        ("project_id" = i32, Query, description = "Project ID"),
        ("trace_id" = Option<String>, Query, description = "Filter by trace ID"),
        ("service_name" = Option<String>, Query, description = "Filter by service name"),
        ("status" = Option<String>, Query, description = "Filter by status (OK, ERROR)"),
        ("min_duration_ms" = Option<f64>, Query, description = "Minimum trace duration in ms"),
        ("start_time" = Option<String>, Query, description = "Start time (RFC 3339)"),
        ("end_time" = Option<String>, Query, description = "End time (RFC 3339)"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
        ("deployment_id" = Option<i32>, Query, description = "Filter by deployment ID"),
        ("attributes" = Option<String>, Query, description = "Filter by span attributes as comma-separated key=value pairs, e.g. \"gen_ai.system=openai,gen_ai.request.model=gpt-4\""),
        ("name_pattern" = Option<String>, Query, description = "Filter by span name pattern (ILIKE)"),
        ("sort_by" = Option<String>, Query, description = "Sort field: 'start_time' (default) or 'duration'"),
        ("sort_order" = Option<String>, Query, description = "Sort direction: 'asc' or 'desc' (default)"),
        ("include_total" = Option<bool>, Query, description = "Compute the `total` count (default: true). Set false to skip the second aggregation when only the page is needed"),
        ("limit" = Option<u64>, Query, description = "Max traces to return (default: 50, max: 100)"),
        ("offset" = Option<u64>, Query, description = "Offset for pagination"),
    ),
    responses(
        (status = 200, description = "Trace summaries", body = TraceSummariesResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn query_trace_summaries(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<TraceQueryParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, params.project_id);
    project_access_guard!(auth, params.project_id, state.project_access_checker);

    let status = params.status.as_deref().map(|s| match s {
        "OK" | "ok" => SpanStatusCode::Ok,
        "ERROR" | "error" => SpanStatusCode::Error,
        _ => SpanStatusCode::Unset,
    });

    let (start_time, end_time) = trace_summary_window(
        params.trace_id.is_some(),
        params.start_time.as_deref().and_then(parse_datetime),
        params.end_time.as_deref().and_then(parse_datetime),
        Utc::now(),
    )?;

    let query = TraceQuery {
        attribute_path: None,
        project_id: params.project_id,
        trace_id: params.trace_id,
        service_name: params.service_name,
        status,
        min_duration_ms: params.min_duration_ms,
        start_time,
        end_time,
        environment_id: params.environment_id,
        deployment_id: params.deployment_id,
        attributes: params
            .attributes
            .as_deref()
            .map(parse_attributes)
            .filter(|m| !m.is_empty()),
        name_pattern: params.name_pattern.clone(),
        root_only: false,
        sort_by: params
            .sort_by
            .as_deref()
            .map(TraceSortField::parse)
            .unwrap_or_default(),
        sort_order: params
            .sort_order
            .as_deref()
            .map(SortOrder::parse)
            .unwrap_or_default(),
        limit: params.limit,
        offset: params.offset,
    };

    // The page and the total are independent aggregations over the same
    // window, so issue them concurrently rather than paying for both in
    // series. `include_total=false` skips the second one entirely.
    let (mut data, total) = if params.include_total.unwrap_or(true) {
        // Clone query for the count call (which ignores limit/offset)
        let count_query = TraceQuery {
            limit: None,
            offset: None,
            ..query.clone()
        };
        let (data, total) = tokio::try_join!(
            state.otel_service.query_trace_summaries(query),
            state.otel_service.count_traces(count_query),
        )?;
        (data, Some(total))
    } else {
        (state.otel_service.query_trace_summaries(query).await?, None)
    };

    // Name cross-project trace rows whose root span lives in a sibling project:
    // when this project holds only child spans, the summary has no root and would
    // render as "(unnamed)". Backfill the root name/service from the root-owning
    // (sharing) project. Best-effort — a failure leaves the rows as-is.
    let unnamed: Vec<String> = data
        .iter()
        .filter(|s| s.root_span_name.trim().is_empty())
        .map(|s| s.trace_id.clone())
        .collect();
    if !unnamed.is_empty() {
        match state
            .cross_project_service
            .resolve_root_names(&unnamed)
            .await
        {
            Ok(names) => {
                for s in data.iter_mut() {
                    if let Some((name, svc)) = names.get(&s.trace_id) {
                        if s.root_span_name.trim().is_empty() {
                            s.root_span_name = name.clone();
                        }
                        if s.service_name.trim().is_empty() {
                            s.service_name = svc.clone();
                        }
                    }
                }
            }
            Err(e) => warn!("cross-project trace name backfill failed: {e}"),
        }
    }

    Ok(Json(TraceSummariesResponse { data, total }))
}

/// Rank operations by latency, volume, or inconsistency.
///
/// Groups spans by `(project, service, span name)` over a bounded window and
/// returns count, error rate, total/min/max/avg/stddev duration, p50/p95/p99,
/// and two variability ratios per operation. Sorting is what makes it useful:
///
/// - `sort_by=total_time` (default) — where the wall-clock actually goes.
/// - `sort_by=p95` / `p99` — what users actually feel.
/// - `sort_by=variability` or `tail_ratio` — operations whose *spread* is the
///   problem: the ones that take 40ms most of the time and 4s the rest.
/// - `span_name=payments.charge` — the worst this one operation ever got, in
///   `max_duration_ms`.
///
/// Pair the variability sorts with `min_count` — a ratio computed from three
/// samples is noise, and without a floor it outranks every real signal.
///
/// Two bounds are enforced rather than clamped, so a result never claims to
/// cover more than it does: at most 50 projects, and a window no wider than
/// 31 days. Both return 400. Unlike the trace list this report has no early
/// exit — it aggregates every span in the window before it can rank anything.
#[utoipa::path(
    tag = "Traces",
    get,
    path = "/otel/span-stats",
    params(
        ("project_id" = Option<i32>, Query, description = "Single project to report on"),
        ("project_ids" = Option<String>, Query, description = "Comma-separated project ids, e.g. `4,5,6` (max 50)"),
        ("start_time" = Option<String>, Query, description = "Window start (RFC 3339); defaults to 24h before end_time. The window may not exceed 31 days"),
        ("end_time" = Option<String>, Query, description = "Window end (RFC 3339); defaults to now"),
        ("service_name" = Option<String>, Query, description = "Restrict to one service"),
        ("span_name" = Option<String>, Query, description = "Restrict to one operation by exact span name"),
        ("name_pattern" = Option<String>, Query, description = "Case-insensitive substring match on the span name"),
        ("kind" = Option<String>, Query, description = "server | client | internal | producer | consumer"),
        ("status" = Option<String>, Query, description = "ok | error | unset"),
        ("environment_id" = Option<i32>, Query, description = "Restrict to one environment"),
        ("deployment_id" = Option<i32>, Query, description = "Restrict to one deployment"),
        ("attributes" = Option<String>, Query, description = "Comma-separated key=value span attribute filters"),
        ("min_duration_ms" = Option<f64>, Query, description = "Ignore spans faster than this"),
        ("min_count" = Option<u64>, Query, description = "Drop operations with fewer samples than this"),
        ("sort_by" = Option<String>, Query, description = "total_time | p50 | p95 | p99 | max | avg | stddev | count | errors | error_rate | variability | tail_ratio"),
        ("sort_order" = Option<String>, Query, description = "asc | desc (default)"),
        ("limit" = Option<u64>, Query, description = "Page size (default 20, max 100)"),
        ("offset" = Option<u64>, Query, description = "Page offset"),
        ("apdex_threshold_ms" = Option<f64>, Query, description = "Apdex threshold T in ms (default 500, at most 600000): at or under T satisfies, up to 4T tolerates"),
    ),
    responses(
        (status = 200, description = "Per-operation latency statistics", body = SpanStatsResponse),
        (status = 400, description = "Invalid query (no project, empty window)", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn query_span_stats(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<SpanStatsQueryParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    let apdex_threshold_ms = apdex_threshold(params.apdex_threshold_ms)?;

    let (start_time, end_time) =
        discovery_window(params.start_time.as_deref(), params.end_time.as_deref());
    let project_ids = if params.project_id.is_none() && params.project_ids.is_none() {
        let mut hidden = Vec::new();
        if !auth.is_deployment_token() && !auth.is_instance_admin() {
            if let Some(checker) = &state.project_access_checker {
                let user = auth.user_id_opt().ok_or_else(|| {
                    temps_core::error_builder::forbidden()
                        .title("Project access denied")
                        .build()
                })?;
                hidden = checker
                    .hidden_project_ids(user)
                    .await
                    .map_err(|_| {
                        temps_core::error_builder::internal_server_error()
                            .title("Project access check failed")
                            .build()
                    })?
                    .unwrap_or_default();
            }
        }
        state
            .telemetry_write_modes
            .global_trace_scopes(auth.project_id(), &hidden, start_time, end_time)
            .await
            .map_err(|_| {
                temps_core::error_builder::internal_server_error()
                    .title("Could not resolve operation scopes")
                    .build()
            })?
            .0
            .into_iter()
            .map(|s| s.project_id)
            .collect()
    } else {
        let ids = parse_project_ids(&params)?;
        for id in &ids {
            project_scope_guard!(auth, *id);
            project_access_guard!(auth, *id, state.project_access_checker);
        }
        ids
    };

    if project_ids.is_empty() {
        return Ok(Json(SpanStatsResponse {
            data: Vec::new(),
            total: 0,
            start_time,
            end_time,
        }));
    }
    let query = SpanStatsQuery {
        project_ids,
        start_time,
        end_time,
        service_name: params.service_name.clone(),
        span_name: params.span_name.clone(),
        name_pattern: params.name_pattern.clone().filter(|p| !p.is_empty()),
        kind: params.kind.as_deref().and_then(parse_span_kind_param),
        status: params.status.as_deref().and_then(parse_span_status_param),
        environment_id: params.environment_id,
        deployment_id: params.deployment_id,
        attributes: params
            .attributes
            .as_deref()
            .map(parse_attributes)
            .filter(|m| !m.is_empty()),
        min_duration_ms: params.min_duration_ms,
        min_count: params.min_count.unwrap_or(1).max(1),
        sort_by: params
            .sort_by
            .as_deref()
            .map(SpanStatsSortField::parse)
            .unwrap_or_default(),
        sort_order: params
            .sort_order
            .as_deref()
            .map(SortOrder::parse)
            .unwrap_or_default(),
        limit: params.limit,
        offset: params.offset,
        apdex_threshold_ms: Some(apdex_threshold_ms),
    };

    // The count ignores limit/offset but must keep every other filter, or the
    // total disagrees with the page.
    let count_query = SpanStatsQuery {
        limit: None,
        offset: None,
        ..query.clone()
    };

    let (data, total) = tokio::try_join!(
        state.otel_service.query_span_stats(query),
        state.otel_service.count_span_stats(count_query),
    )?;

    Ok(Json(SpanStatsResponse {
        data,
        total,
        start_time,
        end_time,
    }))
}

/// Resolve the requested projects from `project_ids` (preferred) or the
/// single-project `project_id`.
///
/// Rejects an empty selection with a 400 rather than silently reporting on
/// nothing: a typo in `project_ids` would otherwise return an empty table that
/// looks exactly like "this project has no traces".
fn parse_project_ids(params: &SpanStatsQueryParams) -> Result<Vec<i32>, Problem> {
    let mut ids: Vec<i32> = match params.project_ids.as_deref() {
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<i32>().map_err(|_| {
                    problemdetails::new(StatusCode::BAD_REQUEST)
                        .with_title("Invalid Project Ids")
                        .with_detail(format!("'{s}' in project_ids is not an integer"))
                })
            })
            .collect::<Result<Vec<i32>, Problem>>()?,
        None => params.project_id.into_iter().collect(),
    };
    ids.sort_unstable();
    ids.dedup();

    if ids.is_empty() {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Project Required")
            .with_detail(
                "Provide project_id, or project_ids as a comma-separated list of project ids",
            ));
    }
    // Rejected here, before the per-project access checks run, so an oversized
    // list costs one string parse rather than one authorization round-trip per
    // id. The service re-checks the same bound for non-HTTP callers.
    if ids.len() > SPAN_STATS_MAX_PROJECTS {
        return Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Too Many Projects")
            .with_detail(format!(
                "span-stats accepts at most {} projects per query, got {}",
                SPAN_STATS_MAX_PROJECTS,
                ids.len()
            )));
    }
    Ok(ids)
}

/// Parse a span-kind query token. Unknown → `None` (no filter).
fn parse_span_kind_param(s: &str) -> Option<SpanKind> {
    match s.trim().to_ascii_lowercase().as_str() {
        "server" => Some(SpanKind::Server),
        "client" => Some(SpanKind::Client),
        "internal" => Some(SpanKind::Internal),
        "producer" => Some(SpanKind::Producer),
        "consumer" => Some(SpanKind::Consumer),
        "unspecified" => Some(SpanKind::Unspecified),
        _ => None,
    }
}

/// Parse a span-status query token. Unknown → `None` (no filter).
fn parse_span_status_param(s: &str) -> Option<SpanStatusCode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "ok" => Some(SpanStatusCode::Ok),
        "error" => Some(SpanStatusCode::Error),
        "unset" => Some(SpanStatusCode::Unset),
        _ => None,
    }
}

/// Get all spans for a specific trace.
///
/// Each span has a `duration_ms` field (float, milliseconds) — the ONLY field
/// guaranteed to be in milliseconds — plus an `attributes` map of raw
/// key/value pairs exactly as the instrumenting library reported them.
/// Numeric attribute values (e.g. connection-pool wait times, queue delays)
/// may be in seconds, milliseconds, microseconds, or nanoseconds depending on
/// that library's own convention; this response never labels the unit. When
/// explaining what a span spent time on, only quote milliseconds from
/// `duration_ms` (or from `start_time`/`end_time` deltas) — never assume a raw
/// attribute number is already in milliseconds.
#[utoipa::path(
    tag = "Traces",
    get,
    path = "/otel/traces/{project_id}/{trace_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("trace_id" = String, Path, description = "Trace ID (hex)"),
        ("start_time" = Option<String>, Query, description = "Window start (RFC 3339); pair with end_time, max 31 days"),
        ("end_time" = Option<String>, Query, description = "Window end (RFC 3339); pair with start_time, max 31 days"),
    ),
    responses(
        (status = 200, description = "Trace spans tree", body = TracesResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_trace(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Path((project_id, trace_id)): Path<(i32, String)>,
    Query(params): Query<TraceDetailWindowParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let (start, end) = detail_window(&state, project_id, &trace_id, &params).await?;
    let data = state
        .otel_service
        .get_trace_in_window(project_id, &trace_id, start, end)
        .await?;
    let count = data.len();

    Ok(Json(TracesResponse { data, count }))
}

/// Query log records with optional filters.
#[utoipa::path(
    tag = "Telemetry Logs",
    get,
    path = "/otel/logs",
    params(
        ("project_id" = i32, Query, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Only this environment's logs: by the log's deployment, or for a log with no deployment (an External project) by its deployment.environment resource attribute matching the environment's name or slug, ignoring case; also the outbound connections the platform records for the environment"),
        ("severity" = Option<String>, Query, description = "Filter by severity (TRACE, DEBUG, INFO, WARN, ERROR, FATAL)"),
        ("service_name" = Option<String>, Query, description = "Filter by service name"),
        ("search" = Option<String>, Query, description = "Full-text search in log body (ILIKE)"),
        ("attribute_key" = Option<String>, Query, description = "Exact attribute key; pair with attribute_value"),
        ("attribute_value" = Option<String>, Query, description = "Exact string or numeric text, preserving int64 precision"),
        ("attribute_type" = Option<LogAttributeType>, Query, description = "Optional native declared type; older records without type metadata do not match"),
        ("attribute_op" = Option<LogAttributeOperator>, Query, description = "Default eq; numeric types also support lt/lte/gt/gte"),
        ("trace_id" = Option<String>, Query, description = "Filter by correlated trace ID"),
        ("workload_kind" = Option<String>, Query, description = "Only what the platform recorded about one workload of the project (sandbox, deployment, ...); pair with workload_id. Its own logs never match"),
        ("workload_id" = Option<i64>, Query, description = "The workload's numeric id; pair with workload_kind"),
        ("start_time" = Option<String>, Query, description = "Start time (RFC 3339)"),
        ("end_time" = Option<String>, Query, description = "End time (RFC 3339)"),
        ("limit" = Option<u64>, Query, description = "Max logs to return (default: 100, max: 1000)"),
        ("offset" = Option<u64>, Query, description = "Offset for pagination"),
    ),
    responses(
        (status = 200, description = "Log records", body = LogsResponse),
        (status = 400, description = "Invalid log attribute or workload filter", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn query_logs(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<LogQueryParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // No project has an id of 0 or below: such a request names no project,
    // and is refused before any access check could pass for it.
    if params.project_id <= 0 {
        return Err(OtelError::Validation {
            message: format!("project_id must name a project, got {}", params.project_id),
        }
        .into());
    }
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, params.project_id);
    project_access_guard!(auth, params.project_id, state.project_access_checker);

    let severity = params.severity.as_deref().map(|s| match s {
        "TRACE" | "trace" => LogSeverity::Trace,
        "DEBUG" | "debug" => LogSeverity::Debug,
        "INFO" | "info" => LogSeverity::Info,
        "WARN" | "warn" => LogSeverity::Warn,
        "ERROR" | "error" => LogSeverity::Error,
        "FATAL" | "fatal" => LogSeverity::Fatal,
        _ => LogSeverity::Info,
    });

    let attribute_filter = if params.attribute_key.is_some()
        || params.attribute_value.is_some()
        || params.attribute_type.is_some()
        || params.attribute_op.is_some()
    {
        let invalid = || OtelError::Validation {
            message: "Provide both attribute_key and attribute_value for a log attribute filter"
                .into(),
        };
        Some(LogAttributeFilter {
            key: params.attribute_key.ok_or_else(invalid)?,
            value: params.attribute_value.ok_or_else(invalid)?,
            ty: params.attribute_type,
            operator: params.attribute_op.unwrap_or_default(),
        })
    } else {
        None
    };
    let workload = match (params.workload_kind.as_deref(), params.workload_id) {
        (None, None) => None,
        (Some(kind), Some(id)) => Some(temps_workload::WorkloadRef::new(
            kind.parse().map_err(|_| OtelError::Validation {
                message: format!("Unknown workload_kind '{kind}'"),
            })?,
            id,
        )),
        _ => {
            return Err(OtelError::Validation {
                message: "Provide both workload_kind and workload_id for a workload filter".into(),
            }
            .into())
        }
    };
    // A workload filter never reaches past the project: with a project
    // set, the store applies both.
    let query = LogQuery {
        workload,
        // A request never lifts the project: the store applies both.
        workload_in_any_project: false,
        project_id: params.project_id,
        environment_id: params.environment_id,
        attribute_filter,
        severity,
        service_name: params.service_name,
        search: params.search,
        trace_id: params.trace_id,
        start_time: params.start_time.as_deref().and_then(parse_datetime),
        end_time: params.end_time.as_deref().and_then(parse_datetime),
        limit: params.limit,
        offset: params.offset,
    };

    let data = state.otel_service.query_logs(query).await?;
    let count = data.len();

    Ok(Json(LogsResponse { data, count }))
}

/// List anomaly insights for a project.
#[utoipa::path(
    tag = "Insights",
    get,
    path = "/otel/insights/{project_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("status" = Option<String>, Query, description = "Filter by status (active, resolved)"),
        ("limit" = Option<u64>, Query, description = "Max insights to return (default: 20, max: 100)"),
        ("offset" = Option<u64>, Query, description = "Offset for pagination"),
    ),
    responses(
        (status = 200, description = "Insights list", body = InsightsResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_insights(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Path(project_id): Path<i32>,
    Query(params): Query<InsightQueryParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let status = params.status.as_deref().map(|s| match s {
        "resolved" => InsightStatus::Resolved,
        _ => InsightStatus::Active,
    });

    let limit = params.limit.unwrap_or(20).min(100);
    let offset = params.offset.unwrap_or(0);

    let data = state
        .otel_service
        .list_insights(project_id, status, limit, offset)
        .await?;
    let count = data.len();

    Ok(Json(InsightsResponse { data, count }))
}

/// Get health summaries for a project.
#[utoipa::path(
    tag = "OTel",
    get,
    path = "/otel/health/{project_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("environment_id" = Option<i32>, Query, description = "Filter by environment ID"),
    ),
    responses(
        (status = 200, description = "Health summaries", body = HealthResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_health(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Path(project_id): Path<i32>,
    Query(params): Query<HealthQueryParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let summaries = state
        .otel_service
        .get_health_summaries(project_id, params.environment_id)
        .await?;

    Ok(Json(HealthResponse { summaries }))
}

/// Get storage quota for a project.
#[utoipa::path(
    tag = "OTel",
    get,
    path = "/otel/quota/{project_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
    ),
    responses(
        (status = 200, description = "Storage quota", body = QuotaResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_quota(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let quota = state.otel_service.get_storage_quota(project_id).await?;
    Ok(Json(QuotaResponse { quota }))
}

/// Whether a project has ever received at least one trace span.
///
/// A pure existence check for onboarding/setup UI (e.g. "has this project
/// set up OpenTelemetry yet?"). Deliberately not `/otel/trace-summaries`
/// with `limit=1`: that endpoint aggregates by trace (`GROUP BY trace_id`,
/// `argMax`) and, without a time bound, that aggregation runs over every
/// span the project has ever ingested. This endpoint answers the same
/// yes/no question in O(1) — see `OtelStorage::has_traces`.
#[utoipa::path(
    tag = "OTel",
    get,
    path = "/otel/has-traces/{project_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
    ),
    responses(
        (status = 200, description = "Trace existence check", body = HasTracesResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn has_traces(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Path(project_id): Path<i32>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let has_traces = state.otel_service.has_traces(project_id).await?;
    Ok(Json(HasTracesResponse { has_traces }))
}

/// Get OTel pipeline statistics (admin/system view).
#[utoipa::path(
    tag = "OTel",
    get,
    path = "/otel/pipeline-stats",
    responses(
        (status = 200, description = "Pipeline statistics", body = PipelineStatsResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_pipeline_stats(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);

    let stats = state.otel_service.pipeline_stats();
    Ok(Json(PipelineStatsResponse { stats }))
}

/// Resolve `(from, to, step)` from either an explicit `[start_time, end_time]`
/// pair or a preset `range`.
///
/// Mirrors `resolve_range_window` in `temps-providers`' node-metrics handler
/// (same presets, same `duration_to_step` derivation, same width cap) so both
/// time-series endpoints answer identically to the same query string. It is
/// duplicated rather than shared because that helper is private to a crate
/// this one does not — and should not — depend on.
///
/// `step` is always server-derived: a caller cannot ask for 1-minute buckets
/// over a 7-day window and pull 10,080 points onto a 4 GB box.
fn resolve_pipeline_window(
    params: &PipelineHistoryQuery,
) -> Result<(DateTime<Utc>, DateTime<Utc>, chrono::Duration), Problem> {
    match (params.start_time, params.end_time) {
        (Some(start), Some(end)) => {
            if start >= end {
                return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Time Range")
                    .with_detail("start_time must be before end_time"));
            }
            let span = end - start;
            let max = chrono::Duration::days(temps_core::time_window::MAX_WINDOW_DAYS);
            if span > max {
                return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Time Range Too Wide")
                    .with_detail(format!(
                        "Requested time range spans {} days, which exceeds the {}-day \
                         maximum for this endpoint. Older data is still available — \
                         request it {} days at a time by moving start_time/end_time back.",
                        span.num_days().max(1),
                        temps_core::time_window::MAX_WINDOW_DAYS,
                        temps_core::time_window::MAX_WINDOW_DAYS
                    )));
            }
            Ok((start, end, temps_metrics::duration_to_step(span)))
        }
        (None, None) => {
            let (window, step) = temps_metrics::range_to_step(
                params.range.as_deref().unwrap_or(DEFAULT_HISTORY_RANGE),
            );
            let now = Utc::now();
            Ok((now - window, now, step))
        }
        _ => Err(problemdetails::new(StatusCode::BAD_REQUEST)
            .with_title("Invalid Time Range")
            .with_detail("start_time and end_time must both be provided")),
    }
}

/// Default window for `/otel/pipeline-history`.
///
/// 24h rather than the node endpoint's 1h: the sampler writes one point per
/// minute, so an hour is only 60 samples — enough to see a spike in progress
/// but not enough to tell whether it is unusual.
const DEFAULT_HISTORY_RANGE: &str = "24h";

/// Chart the OTel pipeline counters over time.
///
/// `/otel/pipeline-stats` gives lifetime totals and `/otel/ingest-errors`
/// gives failure reasons; this gives the shape over time — whether drops are a
/// past incident that already recovered or an ongoing bleed, which a
/// cumulative counter can never show.
///
/// Reads the delta series the background sampler writes to the shared metrics
/// store (`SourceKind::Node`, node 0). Values are **mean deltas per sample
/// interval**, not bucket totals — `sample_interval_seconds` in the response
/// carries the unit so the client can label them.
///
/// System-scoped like the other two pipeline endpoints: these counters are
/// process-wide, so there is no project parameter to scope by.
#[utoipa::path(
    tag = "OTel",
    get,
    path = "/otel/pipeline-history",
    params(
        ("range" = Option<String>, Query, description = "Preset window: 1h | 6h | 24h | 7d (default 24h). Ignored when start_time and end_time are both set."),
        ("start_time" = Option<String>, Query, description = "Explicit window start (RFC 3339); must be paired with end_time"),
        ("end_time" = Option<String>, Query, description = "Explicit window end (RFC 3339); must be paired with start_time"),
    ),
    responses(
        (status = 200, description = "Pipeline counter history", body = PipelineHistoryResponse),
        (status = 400, description = "Invalid time range", body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 503, description = "Metrics store not available", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_pipeline_history(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<PipelineHistoryQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);

    // Validate the caller's own input BEFORE checking server capability.
    // Reversing these hides a fixable mistake behind an unrelated one: on a
    // server without metric collection, a malformed range would answer
    // "Metrics Unavailable" and the caller would never learn their start_time
    // was after their end_time.
    let (from, to, step) = resolve_pipeline_window(&params)?;

    // Metric collection is optional. Say so explicitly rather than returning
    // an empty chart, which would read as "nothing was dropped".
    let store = state.metrics_store.as_ref().ok_or_else(|| {
        problemdetails::new(StatusCode::SERVICE_UNAVAILABLE)
            .with_title("Metrics Unavailable")
            .with_detail(
                "Metric collection is not enabled on this server, so pipeline history \
                 is not being recorded. Live counters are still available at \
                 /otel/pipeline-stats.",
            )
    })?;

    let mut series = Vec::with_capacity(crate::plugin::OTEL_PIPELINE_STAT_COUNT);
    for name in crate::plugin::OTEL_PIPELINE_METRIC_NAMES {
        let query = temps_metrics::RangeQuery {
            source_kind: temps_metrics::SourceKind::Node,
            source_id: crate::plugin::CONTROL_PLANE_NODE_ID,
            name: name.to_string(),
            from,
            to,
            step,
            // The sampler already writes per-cycle deltas, so there is nothing
            // to LAG-difference at read time. Treating these as cumulative
            // would subtract successive deltas and render mostly zeros.
            monotonic: false,
        };

        // Queried sequentially rather than with a join_all fan-out: 13
        // concurrent connections from one dashboard poll is a meaningful
        // fraction of the pool on the small boxes this targets, and each
        // query is a bounded aggregate over at most MAX_SERIES_POINTS rows.
        let points = store.query_range(query).await.map_err(|e| {
            warn!(metric = %name, error = %e, "Failed to query OTel pipeline history");
            problemdetails::new(StatusCode::SERVICE_UNAVAILABLE)
                .with_title("Metrics Unavailable")
                .with_detail(format!("Failed to query pipeline history for '{name}'"))
        })?;

        series.push(PipelineSeries {
            name: name.to_string(),
            points: points
                .into_iter()
                .map(|(time, value)| PipelineHistoryPoint {
                    time: time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    value,
                })
                .collect(),
        });
    }

    Ok(Json(PipelineHistoryResponse {
        series,
        start_time: from.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        end_time: to.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        step_seconds: step.num_seconds(),
        sample_interval_seconds: crate::plugin::OTEL_STATS_SAMPLE_INTERVAL_SECS as i64,
    }))
}

/// List recent OTel ingest failures, grouped by signal and error class.
///
/// The companion to `/otel/pipeline-stats`: that endpoint reports *how many*
/// records were dropped, this one reports *why*, so an operator can tell a
/// ClickHouse outage from a schema mismatch without reading server logs.
///
/// Read-only and system-scoped (no project parameter), matching
/// `get_pipeline_stats` — the counters it explains are process-wide.
#[utoipa::path(
    tag = "OTel",
    get,
    path = "/otel/ingest-errors",
    params(
        ("limit" = Option<u32>, Query, description = "Max groups to return (default 20, max 100)")
    ),
    responses(
        (status = 200, description = "Recent ingest failure groups", body = IngestErrorsResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_ingest_errors(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<IngestErrorsQuery>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);

    // `0`/absent both mean "unspecified"; the storage layer clamps into
    // 1..=100 so an oversized limit can't turn into an unbounded scan.
    let errors = state
        .otel_service
        .recent_ingest_errors(params.limit.unwrap_or(0))
        .await?;

    Ok(Json(IngestErrorsResponse { errors }))
}

// ── GenAI Agent Activity Handlers ──────────────────────────────────

/// Query GenAI trace summaries — traces containing spans with `gen_ai.*` attributes.
///
/// `duration_ms` is the only field guaranteed to be milliseconds. `gen_ai.*`
/// span attributes (e.g. time-to-first-token, token latency) often follow the
/// OTel GenAI semantic conventions, which use **seconds** (a fractional
/// double), not milliseconds — do not read them as ms without converting.
#[utoipa::path(
    tag = "GenAI",
    get,
    path = "/otel/genai/traces",
    params(
        ("project_id" = i32, Query, description = "Project ID"),
        ("service_name" = Option<String>, Query, description = "Filter by service name"),
        ("gen_ai_system" = Option<String>, Query, description = "Filter by AI system (openai, anthropic, etc.)"),
        ("gen_ai_model" = Option<String>, Query, description = "Filter by model (gpt-6.2-sol, claude-sonnet-5-5, etc.)"),
        ("start_time" = Option<String>, Query, description = "Start time (RFC 3339)"),
        ("end_time" = Option<String>, Query, description = "End time (RFC 3339)"),
        ("limit" = Option<u64>, Query, description = "Max traces to return (default: 50, max: 100)"),
        ("offset" = Option<u64>, Query, description = "Offset for pagination"),
    ),
    responses(
        (status = 200, description = "GenAI trace summaries", body = GenAiTraceSummariesResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn query_genai_traces(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Query(params): Query<GenAiQueryParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, params.project_id);
    project_access_guard!(auth, params.project_id, state.project_access_checker);

    // Build attribute filters. For gen_ai_system, we use gen_ai.provider.name (current)
    // but the SQL also handles the deprecated gen_ai.system via COALESCE.
    // For direct attribute filtering, we match on gen_ai.provider.name since the
    // base WHERE clause already matches spans with either attribute.
    let mut attrs = BTreeMap::new();
    if let Some(ref system) = params.gen_ai_system {
        attrs.insert("gen_ai.system".to_string(), system.clone());
    }
    if let Some(ref model) = params.gen_ai_model {
        attrs.insert("gen_ai.request.model".to_string(), model.clone());
    }

    let parsed_start = params
        .start_time
        .as_deref()
        .map(|value| {
            parse_datetime(value).ok_or_else(|| {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid GenAI Time Range")
                    .with_detail("start_time must be an RFC 3339 date")
            })
        })
        .transpose()?;
    let parsed_end = params
        .end_time
        .as_deref()
        .map(|value| {
            parse_datetime(value).ok_or_else(|| {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid GenAI Time Range")
                    .with_detail("end_time must be an RFC 3339 date")
            })
        })
        .transpose()?;
    let (start_time, end_time) = trace_summary_window(false, parsed_start, parsed_end, Utc::now())?;

    let query = TraceQuery {
        project_id: params.project_id,
        service_name: params.service_name,
        start_time,
        end_time,
        attributes: if attrs.is_empty() {
            None
        } else {
            Some(attrs.clone())
        },
        limit: params.limit,
        offset: params.offset,
        ..Default::default()
    };

    let count_query = TraceQuery {
        limit: None,
        offset: None,
        ..query.clone()
    };

    let data = state
        .otel_service
        .query_genai_trace_summaries(query)
        .await?;
    let total = state.otel_service.count_genai_traces(count_query).await?;

    Ok(Json(GenAiTraceSummariesResponse { data, total }))
}

/// Get GenAI span details for a specific trace.
///
/// `duration_ms` is the only field guaranteed to be milliseconds. `gen_ai.*`
/// span attributes (e.g. time-to-first-token, token latency) often follow the
/// OTel GenAI semantic conventions, which use **seconds** (a fractional
/// double), not milliseconds — do not read them as ms without converting.
#[utoipa::path(
    tag = "GenAI",
    get,
    path = "/otel/genai/traces/{project_id}/{trace_id}",
    params(
        ("project_id" = i32, Path, description = "Project ID"),
        ("trace_id" = String, Path, description = "Trace ID (hex)"),
        ("start_time" = Option<String>, Query, description = "Window start (RFC 3339); pair with end_time, max 31 days"),
        ("end_time" = Option<String>, Query, description = "Window end (RFC 3339); pair with start_time, max 31 days"),
    ),
    responses(
        (status = 200, description = "GenAI trace span details", body = GenAiTraceDetailResponse),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions", body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_genai_trace(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Path((project_id, trace_id)): Path<(i32, String)>,
    Query(params): Query<TraceDetailWindowParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    // Confine a project-scoped deployment token to its own project (no-op for
    // user/API-key/session auth).
    project_scope_guard!(auth, project_id);
    project_access_guard!(auth, project_id, state.project_access_checker);

    let (start, end) = detail_window(&state, project_id, &trace_id, &params).await?;
    let spans = state
        .otel_service
        .get_genai_trace_spans_in_window(project_id, &trace_id, start, end)
        .await?;
    let span_count = spans.len();

    let events = state
        .otel_service
        .get_genai_trace_events_in_window(project_id, &trace_id, start, end)
        .await?;
    let event_count = events.len();

    Ok(Json(GenAiTraceDetailResponse {
        trace_id,
        spans,
        span_count,
        events,
        event_count,
    }))
}

// ── Cross-project trace endpoints (ADR-027) ─────────────────────────

/// Convert `CrossProjectTraceError` into an RFC-7807 Problem response.
///
/// `InvalidTraceId` → 400; all database/storage errors → 500.
/// The match is exhaustive with no catch-all arm per CLAUDE.md rules.
impl From<CrossProjectTraceError> for Problem {
    fn from(error: CrossProjectTraceError) -> Self {
        match error {
            CrossProjectTraceError::InvalidTraceId { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid Trace ID")
                    .with_detail(error.to_string())
            }
            CrossProjectTraceError::QuerySiblings { .. }
            | CrossProjectTraceError::QueryProjects { .. }
            | CrossProjectTraceError::Database(_)
            | CrossProjectTraceError::Storage(_) => {
                // Log the real error server-side only — DB/storage error text
                // can contain schema/table names or paths that must not reach
                // the caller. Same pattern as `ingest_handler`'s
                // `From<OtelError> for Problem`.
                warn!(error = %error, "Cross-project trace query internal error");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Internal Server Error")
                    .with_detail("An internal error occurred")
            }
        }
    }
}

// ── Response DTOs ───────────────────────────────────────────────────

/// A sibling project that shares the same `trace_id`, returned by the
/// Phase 1 cross-project banner endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct CrossProjectSiblingRef {
    pub project_id: i32,
    pub project_name: String,
    /// URL slug used to link into the sibling project's single-project trace view.
    pub project_slug: String,
    /// ISO 8601 timestamp (UTC, `Z` suffix) of first span ingest for this
    /// `(trace_id, project_id)` pair.
    #[schema(value_type = String, format = DateTime)]
    pub first_seen: DateTime<Utc>,
}

impl From<SiblingRef> for CrossProjectSiblingRef {
    fn from(s: SiblingRef) -> Self {
        Self {
            project_id: s.project_id,
            project_name: s.project_name,
            project_slug: s.project_slug,
            first_seen: s.first_seen,
        }
    }
}

/// Response body for `GET /otel/traces/cross-project/{trace_id}`.
///
/// An empty `siblings` vec is the normal single-project case — never 404.
#[derive(Debug, Serialize, ToSchema)]
pub struct CrossProjectTraceResponse {
    /// The trace_id that was queried (echoed back for client convenience).
    pub trace_id: String,
    /// Projects other than the caller's that hold spans for this trace,
    /// ordered by `first_seen ASC`.
    pub siblings: Vec<CrossProjectSiblingRef>,
}

/// Query parameters for `GET /otel/traces/cross-project/{trace_id}`.
#[derive(Debug, Deserialize)]
pub struct CrossProjectSiblingsParams {
    /// The caller's own project ID — excluded from the sibling list so the
    /// UI does not render a self-link.
    pub exclude_project_id: Option<i32>,
}

// ── Handlers ────────────────────────────────────────────────────────

/// Projects out of `project_ids` the caller is entitled to read telemetry for.
///
/// A trace id is not an authorization boundary — it travels in `traceparent`
/// headers, appears in logs and client-visible integrations, and an attacker
/// can make an instrumented endpoint record a trace id of their choosing. So
/// both cross-project endpoints intersect their results with the caller's
/// actual project access instead of trusting the id.
///
/// Instance-wide Admin/PlatformAdmin bypass, matching the documented contract
/// of [`temps_core::ProjectAccessChecker`]. With no checker registered (plain
/// OSS) every project is readable, which is the documented
/// fail-open-when-unconfigured behaviour of the extension point — there is no
/// team model in OSS to scope against. Infrastructure errors from the checker
/// drop the project (fail closed) rather than disclosing its spans.
async fn readable_project_ids(
    auth: &temps_authz::AuthContext,
    state: &OtelAppState,
    project_ids: impl IntoIterator<Item = i32>,
) -> std::collections::HashSet<i32> {
    let project_ids: std::collections::HashSet<i32> = project_ids.into_iter().collect();

    if auth.bypasses_project_membership() {
        return project_ids;
    }
    let Some(checker) = state.project_access_checker.as_deref() else {
        return project_ids;
    };

    let mut readable = std::collections::HashSet::new();
    for project_id in project_ids {
        match checker
            .user_can_access_project(auth.user_id(), project_id)
            .await
        {
            Ok(true) => {
                readable.insert(project_id);
            }
            Ok(false) => {}
            Err(error) => {
                warn!(
                    project_id,
                    error = %error,
                    "Project access check failed while scoping a cross-project trace; \
                     excluding the project"
                );
            }
        }
    }
    readable
}

/// Drop everything in `unified` that belongs to a project outside `readable`,
/// and recompute the trace-level aggregates over what remains.
///
/// Mirrors the sharing-opt-out redaction the service already performs: the
/// response still describes the same trace, it just stops carrying spans (and
/// project names/ids) the caller may not see. `has_redacted_spans` is set so
/// the UI can say the waterfall is partial rather than implying the trace was
/// this short. Pure so the arithmetic is testable without storage.
fn redact_unreadable_projects(
    unified: &mut UnifiedTrace,
    readable: &std::collections::HashSet<i32>,
) {
    let projects_before = unified.projects.len();
    let spans_before = unified.spans.len();
    let truncated_before = unified.truncated_projects.len();

    unified
        .projects
        .retain(|project| readable.contains(&project.project_id));
    unified
        .spans
        .retain(|span| readable.contains(&span.project_id));
    unified
        .truncated_projects
        .retain(|project_id| readable.contains(project_id));

    // Only claim redaction when something was actually removed. This function
    // is now called on every trace, and flagging a fully-readable one would
    // tell the UI that spans are missing when none are.
    unified.has_redacted_spans = unified.projects.len() != projects_before
        || unified.spans.len() != spans_before
        || unified.truncated_projects.len() != truncated_before;
    unified.start_time = unified.spans.iter().map(|a| a.span.start_time).min();
    unified.end_time = unified.spans.iter().map(|a| a.span.end_time).max();
    unified.total_duration_ms = match (unified.start_time, unified.end_time) {
        (Some(start), Some(end)) if end >= start => (end - start).num_milliseconds().max(0) as f64,
        _ => 0.0,
    };
    unified.span_count = unified.spans.len();
    unified.error_count = unified
        .spans
        .iter()
        .filter(|a| matches!(a.span.status_code, crate::types::SpanStatusCode::Error))
        .count();
}

/// Discover sibling projects that share the same `trace_id` (Phase 1 banner).
///
/// Returns an empty `siblings` list when the trace is single-project — never
/// 404. Project names are included so the UI can render navigation links
/// without a second round-trip.  See ADR-027 §3 for the full auth model and
/// topology-disclosure trade-offs.
#[utoipa::path(
    tag = "Traces",
    get,
    path = "/otel/traces/cross-project/{trace_id}",
    operation_id = "getCrossProjectTraceSiblings",
    params(
        ("trace_id" = String, Path, description = "Trace ID (32 lowercase hex characters)"),
        ("exclude_project_id" = Option<i32>, Query,
         description = "Project ID to exclude (the caller's own project) so the UI \
                        does not render a self-link"),
    ),
    responses(
        (status = 200, description = "Sibling projects sharing this trace",
         body = CrossProjectTraceResponse),
        (status = 400, description = "trace_id is not 32 lowercase hex characters",
         body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions or deployment token",
         body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_cross_project_trace_siblings(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(trace_id): Path<String>,
    Query(params): Query<CrossProjectSiblingsParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    deny_deployment_token!(auth);

    if !is_valid_trace_id(&trace_id) {
        return Err(CrossProjectTraceError::InvalidTraceId {
            trace_id: trace_id.clone(),
        }
        .into());
    }

    // Emit audit log before any database access (ADR-027 §1).
    // Failure is warn!-logged and never propagates to the caller.
    let audit = CrossProjectTraceSiblingsReadAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        trace_id: trace_id.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        warn!(
            error = %e,
            trace_id = %trace_id,
            "Failed to write cross-project trace siblings audit log (non-fatal)"
        );
    }

    let siblings = state
        .cross_project_service
        .find_sibling_projects(&trace_id, params.exclude_project_id)
        .await
        .map_err(Problem::from)?;

    // Scope to what the caller may actually read — the trace id alone proves
    // nothing about entitlement, and the sibling list discloses project
    // names/slugs as well as topology.
    let readable = readable_project_ids(&auth, &state, siblings.iter().map(|s| s.project_id)).await;
    let siblings: Vec<CrossProjectSiblingRef> = siblings
        .into_iter()
        .filter(|sibling| readable.contains(&sibling.project_id))
        .map(CrossProjectSiblingRef::from)
        .collect();

    Ok(Json(CrossProjectTraceResponse { trace_id, siblings }))
}

/// Assemble a unified cross-project span waterfall (Phase 2).
///
/// Fans out to every project that holds spans for `trace_id` (up to 20
/// projects, 10,000 total spans).  Spans are annotated with
/// `project_id`/`project_name` and sorted by `start_time ASC`.
/// `truncated: true` signals a hit on either cap; `truncated_projects`
/// lists the dropped project IDs.  See ADR-027 §4 for the full design.
#[utoipa::path(
    tag = "Traces",
    get,
    path = "/otel/global/traces/{trace_id}",
    operation_id = "getUnifiedTrace",
    params(
        ("trace_id" = String, Path, description = "Trace ID (32 lowercase hex characters)"),
        ("start_time" = Option<String>, Query, description = "Window start (RFC 3339); pair with end_time, max 31 days"),
        ("end_time" = Option<String>, Query, description = "Window end (RFC 3339); pair with start_time, max 31 days"),
    ),
    responses(
        (status = 200, description = "Unified cross-project trace waterfall",
         body = UnifiedTrace),
        (status = 400, description = "trace_id is not 32 lowercase hex characters",
         body = ProblemDetails),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 403, description = "Insufficient permissions or deployment token",
         body = ProblemDetails),
        (status = 500, description = "Internal server error", body = ProblemDetails),
        (status = 503, description = "Storage unavailable, try again", body = ProblemDetails),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_unified_trace(
    RequireAuth(auth): RequireAuth,
    State(state): State<OtelAppState>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(trace_id): Path<String>,
    Query(params): Query<TraceDetailWindowParams>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, OtelRead);
    deny_deployment_token!(auth);

    if !is_valid_trace_id(&trace_id) {
        return Err(CrossProjectTraceError::InvalidTraceId {
            trace_id: trace_id.clone(),
        }
        .into());
    }

    // Emit audit log before fan-out begins (ADR-027 §1).
    // Failure is warn!-logged and never propagates to the caller.
    let audit = UnifiedTraceReadAudit {
        context: AuditContext {
            user_id: auth.user_id(),
            ip_address: Some(metadata.ip_address.clone()),
            user_agent: metadata.user_agent.clone(),
        },
        trace_id: trace_id.clone(),
    };
    if let Err(e) = state.audit_service.create_audit_log(&audit).await {
        warn!(
            error = %e,
            trace_id = %trace_id,
            "Failed to write unified trace audit log (non-fatal)"
        );
    }

    let window = match (&params.start_time, &params.end_time) {
        (Some(start), Some(end)) => {
            let invalid = || {
                problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Trace Time Range")
                .with_detail("Provide both start_time and end_time as RFC 3339 dates, with a window greater than zero and no longer than 31 days")
            };
            let start = parse_datetime(start).ok_or_else(invalid)?;
            let end = parse_datetime(end).ok_or_else(invalid)?;
            if start >= end || end - start > chrono::Duration::days(31) {
                return Err(invalid());
            }
            Some((start, end))
        }
        (None, None) => None,
        _ => {
            return Err(problemdetails::new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Trace Time Range")
                .with_detail("start_time and end_time must both be provided"))
        }
    };
    let mut unified: UnifiedTrace = state
        .cross_project_service
        .get_unified_trace_in_window(&trace_id, window)
        .await
        .map_err(Problem::from)?;

    // Over the union of both id sources, not just `projects`.
    //
    // `truncated_projects` is populated *before* fan-out, from projects dropped
    // at the cap, so those ids never appear in `projects`. Deriving the readable
    // set from `projects` alone meant a truncated id could never be in it, and
    // the `len() != len()` short-circuit then skipped redaction altogether — so
    // a caller who could read every project that contributed spans still got
    // the ids of the ones that were dropped.
    let readable = readable_project_ids(
        &auth,
        &state,
        unified
            .projects
            .iter()
            .map(|project| project.project_id)
            .chain(unified.truncated_projects.iter().copied()),
    )
    .await;
    // Unconditional: the short-circuit above was the bug, and redaction on an
    // already-fully-readable trace is a no-op.
    redact_unreadable_projects(&mut unified, &readable);

    Ok(Json(unified))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::services::cross_project::{AnnotatedSpan, ProjectRef};

    #[test]
    fn apdex_threshold_defaults_to_half_a_second_and_rejects_nonsense() {
        assert_eq!(apdex_threshold(None).unwrap(), DEFAULT_APDEX_THRESHOLD_MS);
        assert_eq!(apdex_threshold(Some(250.0)).unwrap(), 250.0);
        assert_eq!(
            apdex_threshold(Some(MAX_APDEX_THRESHOLD_MS)).unwrap(),
            MAX_APDEX_THRESHOLD_MS
        );
        for bad in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            MAX_APDEX_THRESHOLD_MS + 1.0,
        ] {
            let problem = apdex_threshold(Some(bad)).expect_err("rejected");
            assert_eq!(problem.status_code, axum::http::StatusCode::BAD_REQUEST);
            let detail = problem.body.get("detail").and_then(|d| d.as_str());
            assert!(
                detail.is_some_and(|d| d.contains("apdex_threshold_ms")),
                "detail names the parameter: {detail:?}"
            );
        }
    }
    use crate::types::{SpanKind, SpanRecord, SpanStatusCode};
    use std::collections::{BTreeMap, HashSet};

    #[test]
    fn trace_summary_window_is_bounded_unless_trace_id_is_exact() {
        let now = DateTime::parse_from_rfc3339("2026-09-16T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let (start, end) = trace_summary_window(false, None, None, now).unwrap();
        assert_eq!(end, Some(now));
        assert_eq!(start, Some(now - chrono::Duration::hours(24)));
        assert!(trace_summary_window(
            false,
            Some(now - chrono::Duration::days(32)),
            Some(now),
            now,
        )
        .is_err());
        assert!(trace_summary_window(false, Some(now), Some(now), now).is_err());
        assert_eq!(
            trace_summary_window(true, None, None, now).unwrap(),
            (None, None)
        );
    }

    fn span_for(project_id: i32, offset_ms: i64, status: SpanStatusCode) -> AnnotatedSpan {
        let start_time = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0)
            .expect("valid timestamp")
            + chrono::Duration::milliseconds(offset_ms);
        AnnotatedSpan {
            project_id,
            project_name: format!("project-{project_id}"),
            span: SpanRecord {
                ingest_identity: None,
                project_id,
                deployment_id: None,
                resource: crate::types::ResourceInfo {
                    service_name: "svc".to_string(),
                    service_version: None,
                    deployment_environment: None,
                    attributes: BTreeMap::new(),
                },
                trace_id: "a".repeat(32),
                span_id: format!("span-{project_id}-{offset_ms}"),
                parent_span_id: None,
                name: "op".to_string(),
                kind: SpanKind::Server,
                start_time,
                end_time: start_time + chrono::Duration::milliseconds(100),
                duration_ms: 100.0,
                status_code: status,
                status_message: String::new(),
                attributes: BTreeMap::new(),
                events: Vec::new(),
            },
        }
    }

    fn unified_fixture() -> UnifiedTrace {
        UnifiedTrace {
            trace_id: "a".repeat(32),
            projects: vec![
                ProjectRef {
                    project_id: 1,
                    project_name: "project-1".to_string(),
                    project_slug: "project-1".to_string(),
                },
                ProjectRef {
                    project_id: 2,
                    project_name: "project-2".to_string(),
                    project_slug: "project-2".to_string(),
                },
            ],
            spans: vec![
                span_for(1, 0, SpanStatusCode::Ok),
                span_for(2, 500, SpanStatusCode::Error),
            ],
            start_time: None,
            end_time: None,
            total_duration_ms: 600.0,
            span_count: 2,
            error_count: 1,
            has_redacted_spans: false,
            truncated: false,
            truncated_projects: vec![2],
        }
    }

    // ── Pipeline history endpoint ───────────────────────────────────────

    fn history_query(
        range: Option<&str>,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
    ) -> PipelineHistoryQuery {
        PipelineHistoryQuery {
            range: range.map(str::to_string),
            start_time: start,
            end_time: end,
        }
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(secs, 0).expect("valid timestamp")
    }

    /// An absent range must resolve to the documented 24h default, not the
    /// node endpoint's 1h — 60 samples is too few to judge a spike.
    #[test]
    fn pipeline_window_defaults_to_24h() {
        let (from, to, step) =
            resolve_pipeline_window(&history_query(None, None, None)).expect("resolves");
        let span = to - from;
        assert_eq!(span.num_hours(), 24);
        // 24h → 15m buckets per the shared duration_to_step presets.
        assert_eq!(step.num_minutes(), 15);
    }

    #[test]
    fn pipeline_window_honours_presets() {
        for (range, hours) in [("1h", 1), ("6h", 6), ("24h", 24), ("7d", 168)] {
            let (from, to, _) = resolve_pipeline_window(&history_query(Some(range), None, None))
                .expect("preset resolves");
            assert_eq!((to - from).num_hours(), hours, "range {range}");
        }
    }

    /// Explicit bounds win over the preset, and the step is derived from the
    /// actual span rather than the ignored `range`.
    #[test]
    fn pipeline_window_explicit_bounds_override_range() {
        let start = at(1_700_000_000);
        let end = start + chrono::Duration::hours(6);
        let (from, to, step) =
            resolve_pipeline_window(&history_query(Some("7d"), Some(start), Some(end)))
                .expect("resolves");
        assert_eq!(from, start);
        assert_eq!(to, end);
        assert_eq!(step.num_minutes(), 5, "6h span → 5m buckets");
    }

    #[test]
    fn pipeline_window_rejects_inverted_bounds() {
        let start = at(1_700_000_000);
        let end = start - chrono::Duration::hours(1);
        let err = resolve_pipeline_window(&history_query(None, Some(start), Some(end)))
            .expect_err("inverted range must be rejected");
        assert_eq!(err.status_code, StatusCode::BAD_REQUEST);
    }

    /// One bound without the other is ambiguous — reject rather than silently
    /// substituting "now" for the missing side.
    #[test]
    fn pipeline_window_rejects_a_half_specified_range() {
        let start = at(1_700_000_000);
        assert_eq!(
            resolve_pipeline_window(&history_query(None, Some(start), None))
                .expect_err("start alone must be rejected")
                .status_code,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            resolve_pipeline_window(&history_query(None, None, Some(start)))
                .expect_err("end alone must be rejected")
                .status_code,
            StatusCode::BAD_REQUEST
        );
    }

    /// The width cap protects a 4 GB box from an unbounded scan; it must be
    /// enforced on explicit bounds, which are the only way to exceed it.
    #[test]
    fn pipeline_window_rejects_a_span_wider_than_the_cap() {
        let start = at(1_700_000_000);
        let end = start
            + chrono::Duration::days(temps_core::time_window::MAX_WINDOW_DAYS)
            + chrono::Duration::hours(1);
        let err = resolve_pipeline_window(&history_query(None, Some(start), Some(end)))
            .expect_err("over-wide range must be rejected");
        assert_eq!(err.status_code, StatusCode::BAD_REQUEST);
    }

    /// Every preset must stay under the series-point cap, so no preset can
    /// ever return an unbounded number of buckets.
    #[test]
    fn every_preset_stays_under_the_series_point_cap() {
        for range in ["1h", "6h", "24h", "7d"] {
            let (from, to, step) = resolve_pipeline_window(&history_query(Some(range), None, None))
                .expect("preset resolves");
            let buckets = temps_core::time_window::bucket_count(
                (to - from).num_seconds(),
                step.num_seconds(),
            );
            assert!(
                buckets <= temps_core::time_window::MAX_SERIES_POINTS,
                "range {range} would emit {buckets} buckets"
            );
        }
    }

    /// An unknown range must fall back to a valid window rather than erroring
    /// or producing a zero-width span.
    #[test]
    fn pipeline_window_unknown_range_falls_back() {
        let (from, to, _) = resolve_pipeline_window(&history_query(Some("nonsense"), None, None))
            .expect("unknown range falls back rather than failing");
        assert!(to > from);
    }

    /// The response must carry the sample interval: a bucket is a mean delta
    /// per sample, so a value is meaningless without its unit.
    #[test]
    fn pipeline_history_response_serializes_with_units_and_iso_timestamps() {
        let json = serde_json::to_value(PipelineHistoryResponse {
            series: vec![PipelineSeries {
                name: "otel.spans_dropped".to_string(),
                points: vec![PipelineHistoryPoint {
                    time: at(1_700_000_000).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    value: 12.0,
                }],
            }],
            start_time: at(1_700_000_000).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            end_time: at(1_700_003_600).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            step_seconds: 900,
            sample_interval_seconds: 60,
        })
        .expect("serializes");

        assert_eq!(json["series"][0]["name"], "otel.spans_dropped");
        assert_eq!(json["series"][0]["points"][0]["value"], 12.0);
        assert_eq!(json["step_seconds"], 900);
        assert_eq!(json["sample_interval_seconds"], 60);
        for field in ["start_time", "end_time"] {
            let ts = json[field].as_str().unwrap_or_default();
            assert!(
                ts.ends_with('Z'),
                "{field} must be ISO-8601 UTC, got {ts:?}"
            );
        }
        let point_ts = json["series"][0]["points"][0]["time"]
            .as_str()
            .unwrap_or_default();
        assert!(point_ts.ends_with('Z'), "point time must be UTC");
    }

    /// A counter with no samples yet must serialize as an empty array, so the
    /// client renders an empty chart rather than dropping the panel.
    #[test]
    fn pipeline_history_empty_series_serializes_as_array() {
        let json = serde_json::to_value(PipelineSeries {
            name: "otel.logs_dropped".to_string(),
            points: vec![],
        })
        .expect("serializes");
        assert!(json["points"].is_array());
        assert_eq!(json["points"].as_array().map(Vec::len), Some(0));
    }

    // ── Ingest errors endpoint ──────────────────────────────────────────

    fn ingest_error_fixture() -> IngestErrorSummary {
        let ts = chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0)
            .expect("valid timestamp");
        IngestErrorSummary {
            signal_type: "spans".to_string(),
            error_class: "clickhouse_network".to_string(),
            sample_message: "ClickHouse store_spans failed: network error".to_string(),
            count: 7,
            first_seen: ts,
            last_seen: ts + chrono::Duration::seconds(60),
        }
    }

    /// The response must expose the fields the dashboard needs, with ISO-8601
    /// `Z` timestamps per the workspace date convention.
    #[test]
    fn ingest_errors_response_serializes_the_expected_shape() {
        let json = serde_json::to_value(IngestErrorsResponse {
            errors: vec![ingest_error_fixture()],
        })
        .expect("serializes");

        let entry = &json["errors"][0];
        assert_eq!(entry["signal_type"], "spans");
        assert_eq!(entry["error_class"], "clickhouse_network");
        assert_eq!(entry["count"], 7);
        assert!(entry["sample_message"]
            .as_str()
            .is_some_and(|m| m.contains("network error")));

        for field in ["first_seen", "last_seen"] {
            let ts = entry[field].as_str().unwrap_or_default();
            assert!(
                ts.ends_with('Z'),
                "{field} must be ISO-8601 UTC, got {ts:?}"
            );
        }
    }

    /// An empty report must serialize as `[]`, never `null` — a client doing
    /// `errors.map(...)` should not have to null-guard a healthy pipeline.
    #[test]
    fn ingest_errors_response_serializes_empty_as_array() {
        let json =
            serde_json::to_value(IngestErrorsResponse { errors: vec![] }).expect("serializes");
        assert!(json["errors"].is_array());
        assert_eq!(json["errors"].as_array().map(Vec::len), Some(0));
    }

    /// An absent `limit` must deserialize to `None`, which the handler maps to
    /// "unspecified" (→ default page) rather than zero results.
    #[test]
    fn ingest_errors_query_limit_is_optional() {
        let empty: IngestErrorsQuery = serde_json::from_str("{}").expect("absent limit is valid");
        assert_eq!(empty.limit, None);

        let explicit: IngestErrorsQuery =
            serde_json::from_str(r#"{"limit":50}"#).expect("valid query");
        assert_eq!(explicit.limit, Some(50));
    }

    /// A trace id is not an authorization boundary — it travels in
    /// `traceparent` headers. Spans, project identities and the aggregates
    /// computed from them must all be scoped to what the caller can read.
    #[test]
    fn unreadable_projects_are_stripped_from_a_unified_trace() {
        let mut unified = unified_fixture();
        redact_unreadable_projects(&mut unified, &HashSet::from([1]));

        assert_eq!(unified.spans.len(), 1);
        assert_eq!(unified.spans[0].project_id, 1);
        assert!(unified.projects.iter().all(|p| p.project_id == 1));
        assert!(
            unified.truncated_projects.is_empty(),
            "truncated_projects must not disclose a project the caller cannot read"
        );
        assert!(unified.has_redacted_spans);

        // Aggregates are recomputed over the remaining spans, not carried
        // over from the full trace.
        assert_eq!(unified.span_count, 1);
        assert_eq!(unified.error_count, 0);
        assert_eq!(unified.total_duration_ms, 100.0);
    }

    /// Nothing readable at all must yield an empty, self-consistent trace
    /// rather than the original aggregates.
    #[test]
    fn redaction_of_every_project_leaves_an_empty_trace() {
        let mut unified = unified_fixture();
        redact_unreadable_projects(&mut unified, &HashSet::new());

        assert!(unified.spans.is_empty());
        assert!(unified.projects.is_empty());
        assert_eq!(unified.span_count, 0);
        assert_eq!(unified.error_count, 0);
        assert_eq!(unified.total_duration_ms, 0.0);
        assert!(unified.start_time.is_none());
        assert!(unified.end_time.is_none());
    }

    /// `include_total=false` must OMIT the key rather than report 0. A client
    /// that reads `total ?? 0` would otherwise render "0 traces" over a full
    /// page of results.
    #[test]
    fn trace_summaries_response_omits_total_when_not_requested() {
        let json = serde_json::to_value(TraceSummariesResponse {
            data: vec![],
            total: None,
        })
        .expect("serialize");

        assert!(
            json.get("total").is_none(),
            "absent total must mean 'not computed', never zero: {json}"
        );
    }

    #[test]
    fn trace_summaries_response_includes_total_when_computed() {
        let json = serde_json::to_value(TraceSummariesResponse {
            data: vec![],
            total: Some(0),
        })
        .expect("serialize");

        assert_eq!(
            json.get("total").and_then(|t| t.as_u64()),
            Some(0),
            "a genuinely-zero total must still be serialized: {json}"
        );
    }

    #[test]
    fn cross_project_trace_error_internal_variants_do_not_leak_db_error_text() {
        let err = CrossProjectTraceError::Database(sea_orm::DbErr::Custom(
            "column \"trace_id\" not found in table \"cross_project_trace_refs\"".into(),
        ));
        let problem: Problem = err.into();
        assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        let detail = problem
            .body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert_eq!(detail, "An internal error occurred");
        assert!(
            !detail.contains("cross_project_trace_refs"),
            "detail leaked: {detail}"
        );
    }

    #[test]
    fn cross_project_trace_error_invalid_trace_id_keeps_user_facing_detail() {
        let err = CrossProjectTraceError::InvalidTraceId {
            trace_id: "not-hex".into(),
        };
        let problem: Problem = err.into();
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
        let detail = problem
            .body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(detail.contains("not-hex"), "detail: {detail}");
    }

    #[test]
    fn test_parse_attributes_single_pair() {
        let result = parse_attributes("gen_ai.system=openai");
        assert_eq!(result.len(), 1);
        assert_eq!(result.get("gen_ai.system").unwrap(), "openai");
    }

    #[test]
    fn test_parse_attributes_multiple_pairs() {
        let result = parse_attributes("gen_ai.system=openai,gen_ai.request.model=gpt-4");
        assert_eq!(result.len(), 2);
        assert_eq!(result.get("gen_ai.system").unwrap(), "openai");
        assert_eq!(result.get("gen_ai.request.model").unwrap(), "gpt-4");
    }

    #[test]
    fn test_parse_attributes_with_whitespace() {
        let result = parse_attributes(" gen_ai.system = openai , gen_ai.request.model = gpt-4 ");
        assert_eq!(result.len(), 2);
        assert_eq!(result.get("gen_ai.system").unwrap(), "openai");
    }

    #[test]
    fn test_parse_attributes_empty_string() {
        let result = parse_attributes("");
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_attributes_value_with_equals() {
        let result = parse_attributes("key=value=with=equals");
        assert_eq!(result.len(), 1);
        assert_eq!(result.get("key").unwrap(), "value=with=equals");
    }

    #[test]
    fn test_parse_attributes_skips_invalid_pairs() {
        let result = parse_attributes("valid=ok,,novalue,=emptykey,good=yes");
        assert_eq!(result.len(), 2);
        assert_eq!(result.get("valid").unwrap(), "ok");
        assert_eq!(result.get("good").unwrap(), "yes");
    }

    // ── Metric query param parsing ──────────────────────────────────

    #[test]
    fn test_parse_metric_type() {
        assert_eq!(parse_metric_type("gauge"), Some(MetricType::Gauge));
        assert_eq!(parse_metric_type("Sum"), Some(MetricType::Sum));
        assert_eq!(parse_metric_type("counter"), Some(MetricType::Sum));
        assert_eq!(parse_metric_type("histogram"), Some(MetricType::Histogram));
        assert_eq!(
            parse_metric_type("exponential_histogram"),
            Some(MetricType::ExponentialHistogram)
        );
        assert_eq!(parse_metric_type("summary"), Some(MetricType::Summary));
        assert_eq!(parse_metric_type("nonsense"), None);
    }

    #[test]
    fn test_parse_label_keys() {
        let keys = parse_label_keys("http.method, http.route ,,");
        assert_eq!(
            keys,
            vec!["http.method".to_string(), "http.route".to_string()]
        );
        assert!(parse_label_keys("").is_empty());
        assert!(parse_label_keys("  ,  , ").is_empty());
    }

    #[test]
    fn test_parse_label_filters() {
        let filters = parse_label_filters("http.method=GET,http.status_code=200");
        // parse_attributes returns a BTreeMap (sorted), so order is deterministic.
        assert_eq!(
            filters,
            vec![
                ("http.method".to_string(), "GET".to_string()),
                ("http.status_code".to_string(), "200".to_string()),
            ]
        );
        assert!(parse_label_filters("").is_empty());
    }

    #[test]
    fn test_discovery_window_defaults_to_last_24h() {
        // No bounds → [now-24h, now], so the span is ~24h.
        let (start, end) = discovery_window(None, None);
        let span = end - start;
        assert_eq!(span.num_hours(), 24);
    }

    #[test]
    fn test_discovery_window_start_defaults_relative_to_end() {
        // Explicit end, missing start → start is 24h before that end (not now).
        let (start, end) = discovery_window(None, Some("2026-01-10T12:00:00Z"));
        assert_eq!(end.to_rfc3339(), "2026-01-10T12:00:00+00:00");
        assert_eq!(start.to_rfc3339(), "2026-01-09T12:00:00+00:00");
    }

    #[test]
    fn test_discovery_window_honors_both_bounds() {
        let (start, end) =
            discovery_window(Some("2026-01-01T00:00:00Z"), Some("2026-01-02T00:00:00Z"));
        assert_eq!(start.to_rfc3339(), "2026-01-01T00:00:00+00:00");
        assert_eq!(end.to_rfc3339(), "2026-01-02T00:00:00+00:00");
    }
}
