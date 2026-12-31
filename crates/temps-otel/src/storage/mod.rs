// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pluggable storage backend for OTel data.
//!
//! The [`OtelStorage`] trait defines the contract for storing and querying
//! metrics, traces, and logs. The default implementation uses TimescaleDB,
//! but alternative backends (ClickHouse, etc.) can be plugged in by
//! implementing this trait.

pub mod clickhouse;
/// Reads mirrored metrics back out of Temps Cloud through its read proxy
/// (ADR-043 §3 Phase C1).
pub mod cloud_metrics;
/// ADR-040 §2 / ADR-041 §8: routes span reads for Cloud-primary projects.
/// Extended in ADR-043 §3 to also route metric reads.
pub mod cloud_routed;
/// Reads mirrored spans back out of Temps Cloud through its read proxy.
pub mod cloud_spans;
pub mod global_traces;
pub(crate) mod histogram_window;
pub(crate) mod label_aliases;
pub(crate) mod log_merge;
pub mod receipts;
pub mod timescaledb;
/// Retention for `otel_trace_summaries`, following the `otel_spans` retention policy.
pub mod trace_summary_retention;

pub use cloud_metrics::{
    project_cloud_metric_row, run_metric_outbox_worker, CloudMetricRow, CloudTelemetryMetricSource,
};
pub use cloud_routed::{CloudMetricSource, CloudRoutedOtelStorage, CloudSpanSource};
pub use cloud_spans::CloudTelemetrySpanSource;

use async_trait::async_trait;

use crate::error::OtelError;
use crate::types::{
    GenAiEvent, GenAiSpanDetail, GenAiTraceSummary, HealthSummary, IngestErrorSummary, Insight,
    InsightStatus, LogDestination, LogDestinationQuery, LogQuery, LogRecord, MetricBucket,
    MetricPoint, MetricQuery, ReleaseSignalQuery, SpanRecord, SpanStats, SpanStatsQuery,
    StorageQuota, StoredReleaseSignals, TraceQuery, TraceSummary,
};

/// Result type for storage operations.
pub type StorageResult<T> = Result<T, OtelError>;

// ── Ingest error reporting: shared bounds ───────────────────────────

/// How far back [`OtelStorage::recent_ingest_errors`] looks.
///
/// A group whose `last_seen` is older than this is treated as resolved and
/// hidden, so a failure mode that was fixed last month does not sit on the
/// dashboard forever. The row itself is left in place — the table is bounded
/// by its unique constraint, so there is nothing to reclaim.
pub(crate) const INGEST_ERROR_WINDOW_DAYS: u32 = 7;

/// Default number of ingest-error groups returned when the caller does not
/// specify one. Matches the workspace pagination convention.
pub(crate) const INGEST_ERROR_DEFAULT_LIMIT: u32 = 20;

/// Hard ceiling on ingest-error groups per request. Matches the workspace
/// pagination convention.
pub(crate) const INGEST_ERROR_MAX_LIMIT: u32 = 100;

/// Longest `sample_message` persisted per group.
///
/// A backend can return a very large error body (a full DDL statement, a
/// serialized row). Truncating keeps one pathological failure from writing an
/// unbounded blob into a control table that is otherwise a few dozen tiny rows.
pub(crate) const INGEST_ERROR_MESSAGE_MAX_CHARS: usize = 500;

/// Clamp a caller-supplied limit into `1..=INGEST_ERROR_MAX_LIMIT`, mapping
/// `0` to the default so a missing/zero query param behaves as "unspecified"
/// rather than returning nothing.
pub(crate) fn clamp_ingest_error_limit(limit: u32) -> u32 {
    if limit == 0 {
        INGEST_ERROR_DEFAULT_LIMIT
    } else {
        limit.min(INGEST_ERROR_MAX_LIMIT)
    }
}

/// Truncate an error message to [`INGEST_ERROR_MESSAGE_MAX_CHARS`], appending
/// an ellipsis when it was cut.
///
/// Counts *characters*, not bytes, so a multi-byte message can never be split
/// mid-codepoint (which would make the column invalid UTF-8).
pub(crate) fn truncate_sample_message(message: &str) -> String {
    let mut out: String = message
        .chars()
        .take(INGEST_ERROR_MESSAGE_MAX_CHARS)
        .collect();
    if message.chars().count() > INGEST_ERROR_MESSAGE_MAX_CHARS {
        out.push('…');
    }
    out
}

/// The pluggable storage backend trait for OTel data.
///
/// All storage operations are async and return `StorageResult`.
/// Implementations must be `Send + Sync` for use across async tasks.
///
/// # Implementing a new backend
///
/// ```rust,ignore
/// struct ClickHouseStorage { /* ... */ }
///
/// #[async_trait]
/// impl OtelStorage for ClickHouseStorage {
///     async fn store_metrics(&self, points: Vec<MetricPoint>) -> StorageResult<u64> {
///         // ... ClickHouse-specific batch insert
///     }
///     // ... remaining methods
/// }
/// ```
#[async_trait]
pub trait OtelStorage: Send + Sync {
    /// Whether this backend can currently return bounded lifetime summaries.
    /// Mixed-source routing uses this to keep every source on one semantic
    /// contract without selecting an unbounded raw-span fallback.
    async fn global_lifetime_summaries_ready(&self) -> StorageResult<bool> {
        Ok(false)
    }

    /// One storage-wide ordered cursor; implementations must never fan out by project.
    async fn global_trace_stream(
        &self,
        _query: global_traces::GlobalTraceQuery,
    ) -> StorageResult<global_traces::GlobalTraceStream> {
        Err(global_traces::invalid(
            "Global trace reads are not supported by this storage backend",
        ))
    }
    async fn global_trace_page(
        &self,
        mut query: global_traces::GlobalTraceQuery,
    ) -> StorageResult<global_traces::GlobalTracePage> {
        query.source_offset = query.filter.offset.unwrap_or(0);
        let stream = self.global_trace_stream(query.clone()).await?;
        global_traces::merge(vec![stream], &query).await
    }
    // ── Write operations ────────────────────────────────────────────

    /// Batch-insert metric data points.
    /// Returns the number of points successfully stored.
    async fn store_metrics(&self, points: Vec<MetricPoint>) -> StorageResult<u64>;

    /// Batch-insert trace spans.
    /// Returns the number of spans successfully stored.
    async fn store_spans(&self, spans: Vec<SpanRecord>) -> StorageResult<u64>;

    /// Batch-insert log records of every severity into the queryable store.
    /// Returns the number of records successfully stored.
    async fn store_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64>;

    /// [`Self::store_logs`] for one attempt at storing a batch. The caller
    /// makes up `delivery` once per batch and passes the same one, with the
    /// same records, on every attempt.
    ///
    /// A backend that cannot tell whether a failed attempt was stored uses it
    /// to recognise the records that were (ClickHouse, where the rows of two
    /// attempts are the same rows). PostgreSQL commits a batch whole or not at
    /// all and is only asked again when it did not, so the default ignores it.
    async fn store_log_delivery(
        &self,
        _delivery: uuid::Uuid,
        records: Vec<LogRecord>,
    ) -> StorageResult<u64> {
        self.store_logs(records).await
    }

    /// Store log records into the cold archive (S3 as NDJSON).
    /// All severity levels are archived.
    /// Returns the number of records archived.
    async fn archive_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64>;

    // ── Ingest error reporting ──────────────────────────────────────
    //
    // Both methods are backed by Postgres on *every* backend — the
    // ClickHouse implementation delegates to its inner TimescaleDB store,
    // exactly as it already does for insights and health summaries.
    //
    // That is a deliberate choice, not an oversight: the failure being
    // recorded is most often "ClickHouse is unreachable". Writing the record
    // to ClickHouse would lose it in precisely the case it exists to explain,
    // leaving the operator with a rising `dropped` counter and no reason. If
    // Postgres is unreachable the control plane is down anyway, so there is no
    // equivalent blind spot.

    /// Record that an ingest batch was dropped after its retries were
    /// exhausted, grouped by `(signal_type, error_class)`.
    ///
    /// Callers must treat this as **best-effort**: it is invoked on a path
    /// that is already failing, so implementations should expect it to
    /// sometimes fail too, and callers must not let that change the outcome of
    /// the ingest request. See `OtelService::record_ingest_failure`.
    ///
    /// `error_class` must be a stable, low-cardinality label
    /// (`OtelError::error_class`) — never a raw error message, which would
    /// make the group set unbounded.
    async fn record_ingest_error(
        &self,
        signal_type: &str,
        error_class: &str,
        message: &str,
    ) -> StorageResult<()>;

    /// Recent ingest-failure groups, most recently seen first.
    ///
    /// Implementations bound the result by `limit` and exclude groups whose
    /// `last_seen` is outside the reporting window, so a failure mode that was
    /// fixed weeks ago does not linger on the dashboard.
    async fn recent_ingest_errors(&self, limit: u32) -> StorageResult<Vec<IngestErrorSummary>>;

    // ── Read operations ─────────────────────────────────────────────

    /// Query metric time series, returning bucketed aggregates.
    async fn query_metrics(&self, query: MetricQuery) -> StorageResult<Vec<MetricBucket>>;

    /// List distinct metric names for a project.
    async fn list_metric_names(&self, project_id: i32) -> StorageResult<Vec<String>>;

    /// List distinct attribute (label) keys observed on a metric within a time
    /// window — powers label-filter key autocomplete. Implementations sample the
    /// most recent matching rows so the call stays fast on high-volume metrics
    /// (a complete scan is intentionally traded for bounded latency).
    async fn list_metric_label_keys(
        &self,
        project_id: i32,
        metric_name: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>>;

    /// List distinct values seen for a given label key on a metric within a time
    /// window — powers value autocomplete once a key is chosen. Sampled and
    /// capped for the same latency reasons as `list_metric_label_keys`.
    async fn list_metric_label_values(
        &self,
        project_id: i32,
        metric_name: &str,
        label_key: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>>;

    /// Query trace spans matching the given filters.
    async fn query_spans(&self, query: TraceQuery) -> StorageResult<Vec<SpanRecord>>;

    /// Query trace summaries for the list view — one row per trace with
    /// span count, error count, and root span info. Pagination applies
    /// to traces (not individual spans).
    async fn query_trace_summaries(&self, query: TraceQuery) -> StorageResult<Vec<TraceSummary>>;

    /// Count distinct traces matching the given filters (for pagination).
    async fn count_traces(&self, query: TraceQuery) -> StorageResult<u64>;

    /// Whether `project_id` has ever received at least one span. A pure
    /// existence check for onboarding/setup UI — cheap on both backends
    /// because it needs no aggregation, no time bound, and no sorting;
    /// see the implementations for why each is O(1) rather than a scan.
    async fn has_traces(&self, project_id: i32) -> StorageResult<bool>;

    /// Get all spans for a single trace ID.
    async fn get_trace(&self, project_id: i32, trace_id: &str) -> StorageResult<Vec<SpanRecord>>;

    /// The first `max_spans` spans of a trace by start time, for background
    /// readers that must not load a huge trace whole (ADR 111, D2). Backends
    /// that can bound the read in their query override this; the default
    /// truncates [`Self::get_trace`].
    async fn get_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
        max_spans: usize,
    ) -> StorageResult<Vec<SpanRecord>> {
        let mut spans = self.get_trace(project_id, trace_id).await?;
        spans.truncate(max_spans);
        Ok(spans)
    }

    /// Fetch a trace in a bounded window. Local backends filter their existing
    /// trace lookup; the Cloud router applies the bounds in SQL.
    async fn get_trace_in_window(
        &self,
        project_id: i32,
        trace_id: &str,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<SpanRecord>> {
        let mut spans = self.get_trace(project_id, trace_id).await?;
        spans.retain(|span| span.start_time >= start && span.start_time <= end);
        Ok(spans)
    }

    /// Aggregate spans into per-operation latency statistics — one row per
    /// `(project, service, span name)` — for the queried window.
    ///
    /// This is the "which operations are slow, and which are *erratic*"
    /// report. Rows are already sorted and paginated by the query; use
    /// [`OtelStorage::count_span_stats`] for the total.
    async fn query_span_stats(&self, query: SpanStatsQuery) -> StorageResult<Vec<SpanStats>>;

    /// Count the distinct operations a span-stats query matches, for
    /// pagination. Must apply exactly the same filters — including
    /// `min_count` — as [`OtelStorage::query_span_stats`].
    async fn count_span_stats(&self, query: SpanStatsQuery) -> StorageResult<u64>;

    /// Query log records from the fast-query store.
    async fn query_logs(&self, query: LogQuery) -> StorageResult<Vec<LogRecord>>;

    /// How many log records [`OtelStorage::query_logs`] would match without
    /// its limit and offset, for pagination. Must apply exactly the same
    /// filters.
    async fn count_logs(&self, query: LogQuery) -> StorageResult<u64>;

    /// The destinations a workload's allowed outbound connections went to,
    /// most used first: one row per host, port and address, grouped by the
    /// store so the caller never holds the records themselves.
    async fn log_destinations(
        &self,
        query: LogDestinationQuery,
    ) -> StorageResult<Vec<LogDestination>>;

    /// Logs, spans and metric points per release, from a backend that keeps
    /// them outside PostgreSQL. `None` means they are all in PostgreSQL,
    /// where the release list reads them along with its other signals.
    async fn release_signals(
        &self,
        _query: ReleaseSignalQuery,
    ) -> StorageResult<Option<StoredReleaseSignals>> {
        Ok(None)
    }

    // ── Cross-project trace refs (ADR-027 Phase 0) ──────────────────

    /// Record that `project_id` holds spans for each `trace_id` — the
    /// reverse index behind cross-project trace discovery. First write
    /// per `(trace_id, project_id)` pair wins; re-recording an existing
    /// pair must not move its `first_seen`.
    ///
    /// Returns the number of pairs submitted (duplicates included — both
    /// backends dedupe internally).
    async fn record_trace_refs(&self, trace_ids: &[String], project_id: i32) -> StorageResult<u64>;

    /// [`Self::record_trace_refs`] for several projects at once, as
    /// `(project_id, trace_ids)` pairs. The default records each project in
    /// turn; backends where every call is its own insert (ClickHouse, where
    /// each insert is a new part to merge) override it to write one insert.
    async fn record_trace_refs_batch(&self, refs: &[(i32, Vec<String>)]) -> StorageResult<u64> {
        let mut submitted = 0;
        for (project_id, trace_ids) in refs {
            submitted += self.record_trace_refs(trace_ids, *project_id).await?;
        }
        Ok(submitted)
    }

    /// Return every `(project_id, first_seen)` pair recorded for
    /// `trace_id`, at most one entry per project (earliest `first_seen`
    /// wins), in no guaranteed order. Project metadata (name, slug,
    /// sharing flag) is NOT resolved here — callers join it from Postgres.
    async fn get_trace_ref_projects(&self, trace_id: &str) -> StorageResult<Vec<TraceRefProject>>;

    // ── GenAI queries ────────────────────────────────────────────────

    /// Query GenAI trace summaries — traces that contain spans with `gen_ai.*` attributes.
    /// Returns aggregated per-trace summaries with model, system, and token counts.
    async fn query_genai_trace_summaries(
        &self,
        query: TraceQuery,
    ) -> StorageResult<Vec<GenAiTraceSummary>>;

    /// Get all spans for a GenAI trace — includes both GenAI-attributed spans
    /// and their child spans (HTTP, DB, tool execution, etc.) to show the full
    /// trace tree. Spans are enriched with extracted semantic convention fields.
    async fn get_genai_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiSpanDetail>>;

    async fn get_genai_trace_spans_in_window(
        &self,
        project_id: i32,
        trace_id: &str,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<GenAiSpanDetail>> {
        let mut spans = self.get_genai_trace_spans(project_id, trace_id).await?;
        spans.retain(|span| span.start_time >= start && span.start_time <= end);
        Ok(spans)
    }

    /// Count distinct GenAI traces matching the given filters.
    async fn count_genai_traces(&self, query: TraceQuery) -> StorageResult<u64>;

    /// Get GenAI-related events from span events in a trace.
    /// Returns events matching `gen_ai.*` event names.
    async fn get_genai_trace_events(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiEvent>>;

    async fn get_genai_trace_events_in_window(
        &self,
        project_id: i32,
        trace_id: &str,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<GenAiEvent>> {
        let mut events = self.get_genai_trace_events(project_id, trace_id).await?;
        events.retain(|event| event.timestamp >= start && event.timestamp <= end);
        Ok(events)
    }

    // ── Insights ────────────────────────────────────────────────────

    /// Store or update an insight (anomaly correlation).
    async fn upsert_insight(&self, insight: &Insight) -> StorageResult<i64>;

    /// List insights for a project, optionally filtered by status.
    async fn list_insights(
        &self,
        project_id: i32,
        status: Option<InsightStatus>,
        limit: u64,
        offset: u64,
    ) -> StorageResult<Vec<Insight>>;

    /// Resolve an active insight.
    async fn resolve_insight(&self, insight_id: i64) -> StorageResult<()>;

    // ── Health summaries ────────────────────────────────────────────

    /// Write a pre-computed health summary.
    async fn store_health_summary(&self, summary: &HealthSummary) -> StorageResult<()>;

    /// Get the latest health summaries for a project.
    async fn get_health_summaries(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> StorageResult<Vec<HealthSummary>>;

    // ── Quota management ────────────────────────────────────────────

    /// Get current storage usage for a project.
    async fn get_storage_quota(&self, project_id: i32) -> StorageResult<StorageQuota>;

    /// Check if a project has exceeded its storage quota.
    async fn check_quota(&self, project_id: i32) -> StorageResult<bool>;

    // ── Anomaly detection helpers ───────────────────────────────────

    /// Get the average and stddev for a metric over a lookback window,
    /// grouped by hour-of-day and day-of-week for time-aware baselines.
    async fn get_metric_baseline(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        lookback_days: i32,
    ) -> StorageResult<Vec<BaselinePoint>>;

    /// Get recent 1-minute aggregates for anomaly scoring.
    async fn get_recent_minute_aggregates(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        minutes: i32,
    ) -> StorageResult<Vec<MinuteAggregate>>;

    /// Get recent deploy events for correlation.
    async fn get_recent_deploys(
        &self,
        project_id: i32,
        minutes: i32,
    ) -> StorageResult<Vec<DeployEvent>>;

    // ── Data management ─────────────────────────────────────────────

    /// Apply retention policies (delete data older than configured limits).
    /// Returns the number of rows affected.
    async fn apply_retention(&self, project_id: i32) -> StorageResult<u64>;

    /// Get P95 latency for a service over a time window (for sampling decisions).
    async fn get_p95_latency(
        &self,
        project_id: i32,
        service_name: &str,
        window_minutes: i32,
    ) -> StorageResult<f64>;
}

/// A `(project_id, first_seen)` pair from the cross-project trace ref index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceRefProject {
    pub project_id: i32,
    pub first_seen: chrono::DateTime<chrono::Utc>,
}

/// Merge trace-ref lookups from two sources into one entry per project,
/// keeping the earliest `first_seen` when both sources know a project.
///
/// Used by the ClickHouse backend to union its native rows with legacy rows
/// still sitting in the Postgres `cross_project_trace_refs` table, so
/// enabling ClickHouse needs no data migration: old traces resolve from
/// Postgres until they age out, new traces resolve from ClickHouse.
pub fn merge_trace_ref_projects(
    a: Vec<TraceRefProject>,
    b: Vec<TraceRefProject>,
) -> Vec<TraceRefProject> {
    let mut by_project: std::collections::HashMap<i32, TraceRefProject> =
        std::collections::HashMap::new();
    for r in a.into_iter().chain(b) {
        by_project
            .entry(r.project_id)
            .and_modify(|existing| {
                if r.first_seen < existing.first_seen {
                    existing.first_seen = r.first_seen;
                }
            })
            .or_insert(r);
    }
    by_project.into_values().collect()
}

/// A baseline data point for anomaly detection.
#[derive(Debug, Clone)]
pub struct BaselinePoint {
    pub hour_of_day: i32,
    pub day_of_week: i32,
    pub avg_value: f64,
    pub stddev_value: f64,
    pub sample_count: i64,
}

/// A 1-minute aggregate for recent data.
#[derive(Debug, Clone)]
pub struct MinuteAggregate {
    pub bucket: chrono::DateTime<chrono::Utc>,
    pub avg_value: f64,
    pub count: i64,
}

/// A deploy event for anomaly correlation.
#[derive(Debug, Clone)]
pub struct DeployEvent {
    pub deployment_id: i32,
    pub project_id: i32,
    pub environment_id: Option<i32>,
    pub deployed_at: chrono::DateTime<chrono::Utc>,
    pub service_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn r(project_id: i32, secs: i64) -> TraceRefProject {
        TraceRefProject {
            project_id,
            first_seen: DateTime::<Utc>::from_timestamp(secs, 0).unwrap(),
        }
    }

    #[test]
    fn merge_unions_disjoint_projects() {
        let merged = merge_trace_ref_projects(vec![r(1, 100)], vec![r(2, 200)]);
        assert_eq!(merged.len(), 2);
    }

    // ── Ingest error reporting bounds ───────────────────────────────

    /// Zero/absent means "unspecified" and must yield the default page, not an
    /// empty result — a client that omits `limit` should still see data.
    #[test]
    fn ingest_error_limit_zero_becomes_the_default() {
        assert_eq!(
            clamp_ingest_error_limit(0),
            INGEST_ERROR_DEFAULT_LIMIT,
            "0 must mean 'unspecified', never 'return nothing'"
        );
    }

    #[test]
    fn ingest_error_limit_is_capped_at_the_max() {
        assert_eq!(clamp_ingest_error_limit(101), INGEST_ERROR_MAX_LIMIT);
        assert_eq!(clamp_ingest_error_limit(u32::MAX), INGEST_ERROR_MAX_LIMIT);
    }

    #[test]
    fn ingest_error_limit_passes_through_in_range_values() {
        assert_eq!(clamp_ingest_error_limit(1), 1);
        assert_eq!(clamp_ingest_error_limit(50), 50);
        assert_eq!(
            clamp_ingest_error_limit(INGEST_ERROR_MAX_LIMIT),
            INGEST_ERROR_MAX_LIMIT
        );
    }

    /// Matches the workspace pagination convention (default 20, max 100).
    #[test]
    fn ingest_error_limits_match_the_pagination_convention() {
        assert_eq!(INGEST_ERROR_DEFAULT_LIMIT, 20);
        assert_eq!(INGEST_ERROR_MAX_LIMIT, 100);
    }

    #[test]
    fn short_sample_messages_are_left_alone() {
        let msg = "ClickHouse store_spans failed: timeout expired";
        assert_eq!(truncate_sample_message(msg), msg);
    }

    #[test]
    fn long_sample_messages_are_truncated_with_an_ellipsis() {
        let msg = "x".repeat(INGEST_ERROR_MESSAGE_MAX_CHARS + 50);
        let out = truncate_sample_message(&msg);
        assert_eq!(out.chars().count(), INGEST_ERROR_MESSAGE_MAX_CHARS + 1);
        assert!(out.ends_with('…'));
    }

    /// Truncation counts characters, not bytes, so a multi-byte message can
    /// never be split mid-codepoint into invalid UTF-8.
    #[test]
    fn truncation_never_splits_a_multibyte_character() {
        let msg = "é".repeat(INGEST_ERROR_MESSAGE_MAX_CHARS + 10);
        let out = truncate_sample_message(&msg);
        assert_eq!(out.chars().count(), INGEST_ERROR_MESSAGE_MAX_CHARS + 1);
        assert!(out.starts_with('é'));
    }

    #[test]
    fn truncation_boundary_is_exact() {
        let exact = "y".repeat(INGEST_ERROR_MESSAGE_MAX_CHARS);
        assert_eq!(truncate_sample_message(&exact), exact, "no ellipsis at N");

        let over = "y".repeat(INGEST_ERROR_MESSAGE_MAX_CHARS + 1);
        assert!(truncate_sample_message(&over).ends_with('…'));
    }

    #[test]
    fn merge_keeps_earliest_first_seen_for_shared_project() {
        // Same project known to both sources — earliest observation wins,
        // regardless of which side holds it.
        let merged = merge_trace_ref_projects(vec![r(1, 300)], vec![r(1, 100)]);
        assert_eq!(merged, vec![r(1, 100)]);

        let merged = merge_trace_ref_projects(vec![r(1, 100)], vec![r(1, 300)]);
        assert_eq!(merged, vec![r(1, 100)]);
    }

    #[test]
    fn merge_handles_empty_sides() {
        assert!(merge_trace_ref_projects(vec![], vec![]).is_empty());
        assert_eq!(merge_trace_ref_projects(vec![r(1, 1)], vec![]).len(), 1);
        assert_eq!(merge_trace_ref_projects(vec![], vec![r(1, 1)]).len(), 1);
    }
}
