// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Test support: MockOtelStorage and helper builders.
//!
//! Provides an in-memory storage backend for unit and integration tests,
//! plus helpers to construct protobuf trace trees and OtelService instances.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test support: an in-memory store whose lock is never poisoned"
)]

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::error::{OtelError, StorageErrorKind};
use crate::storage::{BaselinePoint, DeployEvent, MinuteAggregate, OtelStorage, StorageResult};
use crate::types::*;

/// Cross-project trace refs: `(trace_id, project_id)` → `first_seen`.
pub type TraceRefMap = HashMap<(String, i32), chrono::DateTime<chrono::Utc>>;

/// In-memory storage backend for tests.
///
/// Stores all data in `Arc<Mutex<...>>` collections so tests can
/// inspect what was stored after calling service methods.
#[derive(Clone, Default)]
pub struct MockOtelStorage {
    pub metrics: Arc<Mutex<Vec<MetricPoint>>>,
    pub spans: Arc<Mutex<Vec<SpanRecord>>>,
    pub logs: Arc<Mutex<Vec<LogRecord>>>,
    pub archived_logs: Arc<Mutex<Vec<LogRecord>>>,
    pub insights: Arc<Mutex<Vec<Insight>>>,
    pub health_summaries: Arc<Mutex<Vec<HealthSummary>>>,
    /// Cross-project trace refs keyed by `(trace_id, project_id)` — value is
    /// the `first_seen` of the FIRST recording (later re-recordings are no-ops).
    pub trace_refs: Arc<Mutex<TraceRefMap>>,
    pub next_insight_id: Arc<Mutex<i64>>,
    /// If set, store_spans will return this error instead.
    pub fail_store_spans: Arc<Mutex<Option<String>>>,
    /// [`StorageErrorKind`] stamped onto the injected `fail_store_spans`
    /// error. `None` defaults to a terminal kind, so a test that only sets
    /// `fail_store_spans` gets a fail-fast, no-sleep failure.
    pub fail_store_spans_kind: Arc<Mutex<Option<StorageErrorKind>>>,
    /// How many *leading* `store_spans` calls the injected failure applies to.
    /// `None` means "every call" — the original behaviour. `Some(n)` fails the
    /// first `n` calls and then succeeds, which is how a transient blip that
    /// heals on retry is simulated.
    pub fail_store_spans_times: Arc<Mutex<Option<u32>>>,
    /// Total number of `store_spans` invocations, including failed ones, so
    /// tests can assert how many retry attempts actually happened.
    pub store_spans_calls: Arc<Mutex<u32>>,
    /// If set, `store_metrics` will return this error instead. Mirrors
    /// `fail_store_spans` for the metrics ingest retry-failure-injection tests.
    pub fail_store_metrics: Arc<Mutex<Option<String>>>,
    /// [`StorageErrorKind`] stamped onto the injected `fail_store_metrics`
    /// error. `None` defaults to a terminal kind, mirroring
    /// `fail_store_spans_kind`.
    pub fail_store_metrics_kind: Arc<Mutex<Option<StorageErrorKind>>>,
    /// How many *leading* `store_metrics` calls the injected failure applies
    /// to. `None` means "every call". Mirrors `fail_store_spans_times`.
    pub fail_store_metrics_times: Arc<Mutex<Option<u32>>>,
    /// Total number of `store_metrics` invocations, including failed ones.
    /// Mirrors `store_spans_calls`.
    pub store_metrics_calls: Arc<Mutex<u32>>,
    /// When set, `store_spans` and `store_metrics` refuse every batch with
    /// [`OtelError::StorageMigrating`], as the ClickHouse store does while
    /// its schema migrations run.
    pub migrating: Arc<Mutex<bool>>,
    /// If set, `store_logs` will return this error instead. Used to exercise
    /// `ingest_logs`'s non-fatal-DB-failure contract: even a terminal DB
    /// error must not fail the overall `ingest_logs` call, because the S3
    /// archive path is attempted regardless.
    pub fail_store_logs: Arc<Mutex<Option<String>>>,
    /// [`StorageErrorKind`] stamped onto the injected `fail_store_logs` error.
    pub fail_store_logs_kind: Arc<Mutex<Option<StorageErrorKind>>>,
    /// Fail only the first N attempts when set, allowing retry recovery tests.
    pub fail_store_logs_times: Arc<Mutex<Option<u32>>>,
    /// Total number of `store_logs` invocations, including failed ones.
    /// Mirrors `store_spans_calls`.
    pub store_logs_calls: Arc<Mutex<u32>>,
    /// The delivery id of every `store_log_delivery` call, retries included.
    pub log_deliveries: Arc<Mutex<Vec<uuid::Uuid>>>,
    /// If set, archive_logs will return this error.
    pub fail_archive_logs: Arc<Mutex<Option<String>>>,
    /// Counts calls to `get_storage_quota`, so tests can assert on
    /// caching behavior in callers like `OtelService::check_quota`.
    pub get_storage_quota_calls: Arc<Mutex<u32>>,
    /// Overrides `get_storage_quota`'s `usage_pct`/`total_bytes`/`limit_bytes`
    /// for tests that need to simulate a project over its quota.
    pub quota_override: Arc<Mutex<Option<StorageQuota>>>,
    /// Recorded ingest-failure groups, keyed `(signal_type, error_class)` —
    /// mirrors the real backend's unique constraint so the mock aggregates
    /// the same way rather than appending duplicates.
    pub ingest_errors: Arc<Mutex<Vec<IngestErrorSummary>>>,
    /// If set, `record_ingest_error` returns this error. Models the realistic
    /// case where the backend recording the failure is itself the thing that
    /// is down.
    pub fail_record_ingest_error: Arc<Mutex<Option<String>>>,
    /// Attribute keys `query_spans` refuses to filter on, as a Cloud-served
    /// window does for a key outside the project's Cloud attribute
    /// allowlist: an attribute filter on one fails with
    /// `CloudUnsupportedTraceFilter::Attribute`, a request path filter with
    /// `CloudUnsupportedTraceFilter::RequestPath`.
    pub refuse_span_filter_keys: Arc<Mutex<Vec<String>>>,
}

impl MockOtelStorage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return all stored spans.
    pub fn stored_spans(&self) -> Vec<SpanRecord> {
        self.spans.lock().unwrap().clone()
    }

    /// Return all stored metrics.
    pub fn stored_metrics(&self) -> Vec<MetricPoint> {
        self.metrics.lock().unwrap().clone()
    }

    /// Return all stored logs (DB path).
    pub fn stored_logs(&self) -> Vec<LogRecord> {
        self.logs.lock().unwrap().clone()
    }

    /// Return all archived logs (S3 path).
    pub fn stored_archived_logs(&self) -> Vec<LogRecord> {
        self.archived_logs.lock().unwrap().clone()
    }

    /// Number of times `get_storage_quota` has been called.
    pub fn get_storage_quota_call_count(&self) -> u32 {
        *self.get_storage_quota_calls.lock().unwrap()
    }

    /// Number of times `store_spans` has been called (failures included).
    pub fn store_spans_call_count(&self) -> u32 {
        *self.store_spans_calls.lock().unwrap()
    }

    /// Number of times `store_metrics` has been called (failures included).
    /// Mirrors `store_spans_call_count`.
    pub fn store_metrics_call_count(&self) -> u32 {
        *self.store_metrics_calls.lock().unwrap()
    }

    /// Number of times `store_logs` has been called (failures included).
    /// Mirrors `store_spans_call_count`.
    pub fn store_logs_call_count(&self) -> u32 {
        *self.store_logs_calls.lock().unwrap()
    }

    /// Ingest-failure groups recorded so far.
    pub fn recorded_ingest_errors(&self) -> Vec<IngestErrorSummary> {
        self.ingest_errors.lock().unwrap().clone()
    }

    /// Make `store_spans` fail with a **transient** storage error on its first
    /// `times` calls, then succeed. `times: None` fails every call forever.
    pub fn fail_store_spans_transiently(&self, message: &str, times: Option<u32>) {
        *self.fail_store_spans.lock().unwrap() = Some(message.to_string());
        *self.fail_store_spans_kind.lock().unwrap() = Some(StorageErrorKind::ClickHouseNetwork);
        *self.fail_store_spans_times.lock().unwrap() = times;
    }

    /// Make `store_spans` fail with a specific [`StorageErrorKind`] on its
    /// first `times` calls (`None` = every call), for tests that assert on the
    /// retry decision for one particular kind.
    pub fn fail_store_spans_with(&self, message: &str, kind: StorageErrorKind, times: Option<u32>) {
        *self.fail_store_spans.lock().unwrap() = Some(message.to_string());
        *self.fail_store_spans_kind.lock().unwrap() = Some(kind);
        *self.fail_store_spans_times.lock().unwrap() = times;
    }

    /// Make `store_spans` fail with a **terminal** storage error on every call.
    pub fn fail_store_spans_fatally(&self, message: &str) {
        *self.fail_store_spans.lock().unwrap() = Some(message.to_string());
        *self.fail_store_spans_kind.lock().unwrap() = Some(StorageErrorKind::ClickHouseSchema);
        *self.fail_store_spans_times.lock().unwrap() = None;
    }

    /// Make `store_metrics` fail with a **transient** storage error on its
    /// first `times` calls, then succeed. `times: None` fails every call
    /// forever. Mirrors `fail_store_spans_transiently`.
    pub fn fail_store_metrics_transiently(&self, message: &str, times: Option<u32>) {
        *self.fail_store_metrics.lock().unwrap() = Some(message.to_string());
        *self.fail_store_metrics_kind.lock().unwrap() = Some(StorageErrorKind::ClickHouseNetwork);
        *self.fail_store_metrics_times.lock().unwrap() = times;
    }

    /// Make `store_metrics` fail with a **terminal** storage error on every
    /// call. Mirrors `fail_store_spans_fatally`.
    pub fn fail_store_metrics_fatally(&self, message: &str) {
        *self.fail_store_metrics.lock().unwrap() = Some(message.to_string());
        *self.fail_store_metrics_kind.lock().unwrap() = Some(StorageErrorKind::ClickHouseSchema);
        *self.fail_store_metrics_times.lock().unwrap() = None;
    }

    /// Refuse span, metric and log writes as a store whose migrations are still
    /// running does.
    pub fn refuse_writes_while_migrating(&self) {
        *self.migrating.lock().unwrap() = true;
    }

    /// Make `store_logs` fail with a **terminal** PostgreSQL error on every
    /// call: with logs in PostgreSQL, `ingest_logs` still returns
    /// `Ok(count)`, because the S3 archive path is attempted regardless.
    pub fn fail_store_logs_in_postgres(&self, message: &str) {
        *self.fail_store_logs.lock().unwrap() = Some(message.to_string());
        *self.fail_store_logs_kind.lock().unwrap() = Some(StorageErrorKind::PostgresQuery);
    }

    /// Make `store_logs` fail with a **terminal** ClickHouse error on every
    /// call. Mirrors `fail_store_spans_fatally`.
    pub fn fail_store_logs_fatally(&self, message: &str) {
        *self.fail_store_logs.lock().unwrap() = Some(message.to_string());
        *self.fail_store_logs_kind.lock().unwrap() = Some(StorageErrorKind::ClickHouseSchema);
    }

    /// Aggregate the stored spans exactly as a real backend would: filter,
    /// group by `(project, service, span name)`, apply the `min_count` floor,
    /// then sort. Shared by `query_span_stats` and `count_span_stats` so the
    /// mock cannot report a total that disagrees with its own rows.
    fn aggregate_span_stats(&self, query: &SpanStatsQuery) -> Vec<SpanStats> {
        let spans = self.spans.lock().unwrap();

        let mut groups: HashMap<(i32, String, String), Vec<SpanRecord>> = HashMap::new();
        for span in spans.iter() {
            if !query.project_ids.contains(&span.project_id) {
                continue;
            }
            if span.start_time < query.start_time || span.start_time > query.end_time {
                continue;
            }
            if let Some(ref svc) = query.service_name {
                if &span.resource.service_name != svc {
                    continue;
                }
            }
            if let Some(ref name) = query.span_name {
                if &span.name != name {
                    continue;
                }
            }
            if let Some(ref pattern) = query.name_pattern {
                if !span.name.to_lowercase().contains(&pattern.to_lowercase()) {
                    continue;
                }
            }
            if let Some(kind) = query.kind {
                if span.kind != kind {
                    continue;
                }
            }
            if let Some(status) = query.status {
                if span.status_code != status {
                    continue;
                }
            }
            if let Some(min_dur) = query.min_duration_ms {
                if span.duration_ms < min_dur {
                    continue;
                }
            }
            groups
                .entry((
                    span.project_id,
                    span.resource.service_name.clone(),
                    span.name.clone(),
                ))
                .or_default()
                .push(span.clone());
        }

        let mut rows: Vec<SpanStats> = groups
            .into_iter()
            .filter(|(_, members)| members.len() as u64 >= query.min_count)
            .map(|((project_id, service_name, span_name), members)| {
                let mut durations: Vec<f64> = members.iter().map(|s| s.duration_ms).collect();
                durations.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let count = durations.len() as i64;
                let total: f64 = durations.iter().sum();
                let avg = total / count as f64;
                // Sample standard deviation; a single sample has no spread.
                let stddev = if count > 1 {
                    (durations.iter().map(|d| (d - avg).powi(2)).sum::<f64>()
                        / (count as f64 - 1.0))
                        .sqrt()
                } else {
                    0.0
                };
                let error_count = members
                    .iter()
                    .filter(|s| s.status_code == SpanStatusCode::Error)
                    .count() as i64;
                let last_seen = members
                    .iter()
                    .map(|s| s.start_time)
                    .max()
                    .unwrap_or_else(chrono::Utc::now);
                let kind = members.last().map(|s| s.kind).unwrap_or(SpanKind::Internal);

                build_span_stats(
                    SpanStatsGroup {
                        project_id,
                        service_name,
                        span_name,
                        kind,
                        count,
                        error_count,
                    },
                    SpanDurationStats {
                        total_ms: total,
                        min_ms: durations.first().copied().unwrap_or(0.0),
                        max_ms: durations.last().copied().unwrap_or(0.0),
                        avg_ms: avg,
                        stddev_ms: stddev,
                        p50_ms: percentile(&durations, 0.50),
                        p95_ms: percentile(&durations, 0.95),
                        p99_ms: percentile(&durations, 0.99),
                    },
                    last_seen,
                    query.apdex_threshold_ms.map(|threshold_ms| ApdexCounts {
                        threshold_ms,
                        satisfied: durations.iter().filter(|d| **d <= threshold_ms).count() as i64,
                        tolerating: durations
                            .iter()
                            .filter(|d| **d > threshold_ms && **d <= threshold_ms * 4.0)
                            .count() as i64,
                    }),
                )
            })
            .collect();

        rows.sort_by(|a, b| {
            let key = |s: &SpanStats| match query.sort_by {
                SpanStatsSortField::TotalDurationMs => s.total_duration_ms,
                SpanStatsSortField::P50DurationMs => s.p50_duration_ms,
                SpanStatsSortField::P95DurationMs => s.p95_duration_ms,
                SpanStatsSortField::P99DurationMs => s.p99_duration_ms,
                SpanStatsSortField::MaxDurationMs => s.max_duration_ms,
                SpanStatsSortField::AvgDurationMs => s.avg_duration_ms,
                SpanStatsSortField::StddevDurationMs => s.stddev_duration_ms,
                SpanStatsSortField::Count => s.count as f64,
                SpanStatsSortField::ErrorCount => s.error_count as f64,
                SpanStatsSortField::ErrorRate => s.error_rate,
                SpanStatsSortField::CoefficientOfVariation => s.coefficient_of_variation,
                SpanStatsSortField::TailRatio => s.tail_ratio,
            };
            let ordering = key(a)
                .partial_cmp(&key(b))
                .unwrap_or(std::cmp::Ordering::Equal);
            let ordering = match query.sort_order {
                SortOrder::Asc => ordering,
                SortOrder::Desc => ordering.reverse(),
            };
            // Same deterministic tie-breaker the SQL backends use.
            ordering
                .then_with(|| a.project_id.cmp(&b.project_id))
                .then_with(|| a.service_name.cmp(&b.service_name))
                .then_with(|| a.span_name.cmp(&b.span_name))
        });

        rows
    }
}

/// Linear-interpolated percentile over a pre-sorted slice, matching
/// PostgreSQL's `percentile_cont`.
fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = q * (sorted.len() - 1) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    if lower == upper {
        return sorted[lower];
    }
    sorted[lower] + (sorted[upper] - sorted[lower]) * (rank - lower as f64)
}

#[async_trait]
impl OtelStorage for MockOtelStorage {
    async fn store_metrics(&self, points: Vec<MetricPoint>) -> StorageResult<u64> {
        let call_index = {
            let mut calls = self.store_metrics_calls.lock().unwrap();
            let index = *calls;
            *calls += 1;
            index
        };
        if *self.migrating.lock().unwrap() {
            return Err(OtelError::StorageMigrating {
                operation: "store_metrics".to_string(),
            });
        }

        if let Some(msg) = self.fail_store_metrics.lock().unwrap().as_ref() {
            // `fail_store_metrics_times = Some(n)` fails only the first n
            // calls, letting a test model a blip that heals on retry —
            // mirrors `store_spans`.
            let still_failing = match *self.fail_store_metrics_times.lock().unwrap() {
                Some(times) => call_index < times,
                None => true,
            };
            if still_failing {
                return Err(OtelError::Storage {
                    message: msg.clone(),
                    kind: self
                        .fail_store_metrics_kind
                        .lock()
                        .unwrap()
                        .unwrap_or(StorageErrorKind::ClickHouseSchema),
                });
            }
        }
        let count = points.len() as u64;
        self.metrics.lock().unwrap().extend(points);
        Ok(count)
    }

    async fn store_spans(&self, spans: Vec<SpanRecord>) -> StorageResult<u64> {
        let call_index = {
            let mut calls = self.store_spans_calls.lock().unwrap();
            let index = *calls;
            *calls += 1;
            index
        };
        if *self.migrating.lock().unwrap() {
            return Err(OtelError::StorageMigrating {
                operation: "store_spans".to_string(),
            });
        }

        if let Some(msg) = self.fail_store_spans.lock().unwrap().as_ref() {
            // `fail_store_spans_times = Some(n)` fails only the first n calls,
            // letting a test model a blip that heals on retry.
            let still_failing = match *self.fail_store_spans_times.lock().unwrap() {
                Some(times) => call_index < times,
                None => true,
            };
            if still_failing {
                return Err(OtelError::Storage {
                    message: msg.clone(),
                    kind: self
                        .fail_store_spans_kind
                        .lock()
                        .unwrap()
                        .unwrap_or(StorageErrorKind::ClickHouseSchema),
                });
            }
        }
        let count = spans.len() as u64;
        self.spans.lock().unwrap().extend(spans);
        Ok(count)
    }

    async fn store_log_delivery(
        &self,
        delivery: uuid::Uuid,
        records: Vec<LogRecord>,
    ) -> StorageResult<u64> {
        self.log_deliveries.lock().unwrap().push(delivery);
        self.store_logs(records).await
    }

    async fn store_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64> {
        let call = {
            let mut calls = self.store_logs_calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        if *self.migrating.lock().unwrap() {
            return Err(OtelError::StorageMigrating {
                operation: "store_logs".into(),
            });
        }

        let should_fail = self
            .fail_store_logs_times
            .lock()
            .unwrap()
            .is_none_or(|times| call <= times);
        if let Some(msg) = self
            .fail_store_logs
            .lock()
            .unwrap()
            .as_ref()
            .filter(|_| should_fail)
        {
            return Err(OtelError::Storage {
                message: msg.clone(),
                kind: self
                    .fail_store_logs_kind
                    .lock()
                    .unwrap()
                    .unwrap_or(StorageErrorKind::ClickHouseSchema),
            });
        }
        let count = records.len() as u64;
        self.logs.lock().unwrap().extend(records);
        Ok(count)
    }

    async fn record_ingest_error(
        &self,
        signal_type: &str,
        error_class: &str,
        message: &str,
    ) -> StorageResult<()> {
        if let Some(msg) = self.fail_record_ingest_error.lock().unwrap().as_ref() {
            return Err(OtelError::Storage {
                message: msg.clone(),
                kind: StorageErrorKind::PostgresConn,
            });
        }

        let sample = crate::storage::truncate_sample_message(message);
        let now = chrono::Utc::now();
        let mut groups = self.ingest_errors.lock().unwrap();

        // Same upsert semantics as the Postgres implementation: bump the
        // existing group rather than appending a second row for the same pair.
        match groups
            .iter_mut()
            .find(|g| g.signal_type == signal_type && g.error_class == error_class)
        {
            Some(existing) => {
                existing.count += 1;
                existing.last_seen = now;
                existing.sample_message = sample;
            }
            None => groups.push(IngestErrorSummary {
                signal_type: signal_type.to_string(),
                error_class: error_class.to_string(),
                sample_message: sample,
                count: 1,
                first_seen: now,
                last_seen: now,
            }),
        }

        Ok(())
    }

    async fn recent_ingest_errors(&self, limit: u32) -> StorageResult<Vec<IngestErrorSummary>> {
        let limit = crate::storage::clamp_ingest_error_limit(limit);
        // Match the real TimescaleDB backend's `WHERE last_seen > NOW() -
        // INTERVAL '{INGEST_ERROR_WINDOW_DAYS} days'` filter (see
        // `timescaledb::record_ingest_error`'s doc comment) — without this, a
        // unit test built on this mock would get a false-green on window
        // filtering, since the real backend excludes stale groups and this
        // one didn't.
        let cutoff = chrono::Utc::now()
            - chrono::Duration::days(crate::storage::INGEST_ERROR_WINDOW_DAYS as i64);
        let mut groups: Vec<IngestErrorSummary> = self
            .ingest_errors
            .lock()
            .unwrap()
            .iter()
            .filter(|g| g.last_seen > cutoff)
            .cloned()
            .collect();
        groups.sort_by_key(|g| std::cmp::Reverse(g.last_seen));
        groups.truncate(limit as usize);
        Ok(groups)
    }

    async fn archive_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64> {
        if let Some(msg) = self.fail_archive_logs.lock().unwrap().as_ref() {
            return Err(OtelError::S3 {
                project_id: records.first().and_then(|r| r.project_id).unwrap_or(0),
                reason: msg.clone(),
            });
        }
        let count = records.len() as u64;
        self.archived_logs.lock().unwrap().extend(records);
        Ok(count)
    }

    async fn query_metrics(&self, _query: MetricQuery) -> StorageResult<Vec<MetricBucket>> {
        // Return empty for now — not the focus of trace tree tests
        Ok(vec![])
    }

    async fn list_metric_names(&self, project_id: i32) -> StorageResult<Vec<String>> {
        let names: Vec<String> = self
            .metrics
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.project_id == project_id)
            .map(|m| m.metric_name.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        Ok(names)
    }

    async fn list_metric_label_keys(
        &self,
        project_id: i32,
        metric_name: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>> {
        let mut keys: Vec<String> = self
            .metrics
            .lock()
            .unwrap()
            .iter()
            .filter(|m| {
                m.project_id == project_id
                    && m.metric_name == metric_name
                    && m.timestamp >= start_time
                    && m.timestamp <= end_time
            })
            .flat_map(|m| m.attributes.keys().cloned())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        keys.sort();
        Ok(keys)
    }

    async fn list_metric_label_values(
        &self,
        project_id: i32,
        metric_name: &str,
        label_key: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>> {
        let mut values: Vec<String> = self
            .metrics
            .lock()
            .unwrap()
            .iter()
            .filter(|m| {
                m.project_id == project_id
                    && m.metric_name == metric_name
                    && m.timestamp >= start_time
                    && m.timestamp <= end_time
            })
            .filter_map(|m| m.attributes.get(label_key).cloned())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        values.sort();
        Ok(values)
    }

    async fn query_spans(&self, query: TraceQuery) -> StorageResult<Vec<SpanRecord>> {
        {
            let refused = self.refuse_span_filter_keys.lock().unwrap();
            let attribute = query
                .attributes
                .iter()
                .flat_map(|attributes| attributes.keys())
                .find(|key| refused.contains(key))
                .map(|key| crate::error::CloudUnsupportedTraceFilter::Attribute {
                    key: key.clone(),
                });
            let path = query
                .attribute_path
                .as_ref()
                .filter(|wanted| refused.contains(&wanted.key))
                .map(
                    |wanted| crate::error::CloudUnsupportedTraceFilter::RequestPath {
                        key: wanted.key.clone(),
                    },
                );
            if let Some(filter) = attribute.or(path) {
                return Err(OtelError::TraceFilterUnavailableInCloud {
                    project_id: query.project_id,
                    filter,
                });
            }
        }
        let spans = self.spans.lock().unwrap();
        let filtered: Vec<SpanRecord> = spans
            .iter()
            .filter(|s| s.project_id == query.project_id)
            .filter(|s| {
                query
                    .trace_id
                    .as_ref()
                    .map(|tid| s.trace_id == *tid)
                    .unwrap_or(true)
            })
            .filter(|s| {
                query
                    .service_name
                    .as_ref()
                    .map(|sn| s.resource.service_name == *sn)
                    .unwrap_or(true)
            })
            .filter(|s| {
                query
                    .status
                    .as_ref()
                    .map(|st| s.status_code == *st)
                    .unwrap_or(true)
            })
            .filter(|s| {
                query
                    .min_duration_ms
                    .map(|min| s.duration_ms >= min)
                    .unwrap_or(true)
            })
            .filter(|s| {
                query.attribute_path.as_ref().is_none_or(|wanted| {
                    s.attributes
                        .get(&wanted.key)
                        .is_some_and(|value| wanted.matches(value))
                })
            })
            .take(query.limit.unwrap_or(100) as usize)
            .cloned()
            .collect();
        Ok(filtered)
    }

    async fn get_trace(&self, project_id: i32, trace_id: &str) -> StorageResult<Vec<SpanRecord>> {
        let spans = self.spans.lock().unwrap();
        let filtered: Vec<SpanRecord> = spans
            .iter()
            .filter(|s| s.project_id == project_id && s.trace_id == trace_id)
            .cloned()
            .collect();
        Ok(filtered)
    }

    async fn query_span_stats(&self, query: SpanStatsQuery) -> StorageResult<Vec<SpanStats>> {
        let all = self.aggregate_span_stats(&query);
        let offset = query.effective_offset() as usize;
        let limit = query.effective_limit() as usize;
        Ok(all.into_iter().skip(offset).take(limit).collect())
    }

    async fn count_span_stats(&self, query: SpanStatsQuery) -> StorageResult<u64> {
        Ok(self.aggregate_span_stats(&query).len() as u64)
    }

    async fn query_logs(&self, query: LogQuery) -> StorageResult<Vec<LogRecord>> {
        let logs = self.logs.lock().unwrap();
        let filtered: Vec<LogRecord> = logs
            .iter()
            .filter(|l| match query.workload {
                Some(workload) => l.workload == Some(workload),
                None => l.project_id == Some(query.project_id),
            })
            .filter(|l| {
                query
                    .severity
                    .as_ref()
                    .map(|sev| l.severity == *sev)
                    .unwrap_or(true)
            })
            .filter(|l| {
                query
                    .search
                    .as_ref()
                    .map(|s| l.body.contains(s.as_str()))
                    .unwrap_or(true)
            })
            .take(query.limit.unwrap_or(100) as usize)
            .cloned()
            .collect();
        Ok(filtered)
    }

    async fn count_logs(&self, query: LogQuery) -> StorageResult<u64> {
        let query = LogQuery {
            limit: Some(u64::MAX),
            ..query
        };
        Ok(self.query_logs(query).await?.len() as u64)
    }

    async fn log_destinations(&self, _: LogDestinationQuery) -> StorageResult<Vec<LogDestination>> {
        Ok(Vec::new())
    }

    async fn record_trace_refs(&self, trace_ids: &[String], project_id: i32) -> StorageResult<u64> {
        let mut refs = self.trace_refs.lock().unwrap();
        for tid in trace_ids {
            // First write per (trace_id, project_id) wins, matching both
            // production backends.
            refs.entry((tid.clone(), project_id))
                .or_insert_with(chrono::Utc::now);
        }
        Ok(trace_ids.len() as u64)
    }

    async fn get_trace_ref_projects(
        &self,
        trace_id: &str,
    ) -> StorageResult<Vec<crate::storage::TraceRefProject>> {
        let refs = self.trace_refs.lock().unwrap();
        Ok(refs
            .iter()
            .filter(|((tid, _), _)| tid == trace_id)
            .map(
                |((_, project_id), first_seen)| crate::storage::TraceRefProject {
                    project_id: *project_id,
                    first_seen: *first_seen,
                },
            )
            .collect())
    }

    async fn upsert_insight(&self, insight: &Insight) -> StorageResult<i64> {
        let mut id_counter = self.next_insight_id.lock().unwrap();
        *id_counter += 1;
        let id = *id_counter;
        let mut stored = insight.clone();
        stored.id = id;
        self.insights.lock().unwrap().push(stored);
        Ok(id)
    }

    async fn list_insights(
        &self,
        project_id: i32,
        status: Option<InsightStatus>,
        limit: u64,
        offset: u64,
    ) -> StorageResult<Vec<Insight>> {
        let insights = self.insights.lock().unwrap();
        let filtered: Vec<Insight> = insights
            .iter()
            .filter(|i| i.project_id == project_id)
            .filter(|i| status.map(|s| i.status == s).unwrap_or(true))
            .skip(offset as usize)
            .take(limit as usize)
            .cloned()
            .collect();
        Ok(filtered)
    }

    async fn resolve_insight(&self, insight_id: i64) -> StorageResult<()> {
        let mut insights = self.insights.lock().unwrap();
        if let Some(i) = insights.iter_mut().find(|i| i.id == insight_id) {
            i.status = InsightStatus::Resolved;
            i.resolved_at = Some(chrono::Utc::now());
        }
        Ok(())
    }

    async fn store_health_summary(&self, summary: &HealthSummary) -> StorageResult<()> {
        self.health_summaries.lock().unwrap().push(summary.clone());
        Ok(())
    }

    async fn get_health_summaries(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> StorageResult<Vec<HealthSummary>> {
        let summaries = self.health_summaries.lock().unwrap();
        let filtered: Vec<HealthSummary> = summaries
            .iter()
            .filter(|s| s.project_id == project_id)
            .filter(|s| {
                environment_id
                    .map(|eid| s.environment_id == Some(eid))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        Ok(filtered)
    }

    async fn get_storage_quota(&self, project_id: i32) -> StorageResult<StorageQuota> {
        *self.get_storage_quota_calls.lock().unwrap() += 1;
        if let Some(quota) = self.quota_override.lock().unwrap().clone() {
            return Ok(quota);
        }
        Ok(StorageQuota {
            project_id,
            metrics_bytes: 0,
            traces_bytes: 0,
            logs_bytes: 0,
            total_bytes: 0,
            limit_bytes: 10 * 1024 * 1024 * 1024,
            usage_pct: 0.0,
        })
    }

    async fn check_quota(&self, _project_id: i32) -> StorageResult<bool> {
        Ok(false)
    }

    async fn get_metric_baseline(
        &self,
        _project_id: i32,
        _service_name: &str,
        _metric_name: &str,
        _environment: Option<&str>,
        _lookback_days: i32,
    ) -> StorageResult<Vec<BaselinePoint>> {
        Ok(vec![])
    }

    async fn get_recent_minute_aggregates(
        &self,
        _project_id: i32,
        _service_name: &str,
        _metric_name: &str,
        _environment: Option<&str>,
        _minutes: i32,
    ) -> StorageResult<Vec<MinuteAggregate>> {
        Ok(vec![])
    }

    async fn get_recent_deploys(
        &self,
        _project_id: i32,
        _minutes: i32,
    ) -> StorageResult<Vec<DeployEvent>> {
        Ok(vec![])
    }

    async fn query_trace_summaries(&self, query: TraceQuery) -> StorageResult<Vec<TraceSummary>> {
        let spans = self.spans.lock().unwrap();

        // Group spans by trace_id, applying the same filters as query_spans
        let mut trace_map: std::collections::HashMap<String, (Vec<&SpanRecord>, i64)> =
            std::collections::HashMap::new();

        for span in spans.iter() {
            if span.project_id != query.project_id {
                continue;
            }
            if let Some(ref tid) = query.trace_id {
                if span.trace_id != *tid {
                    continue;
                }
            }
            if let Some(ref svc) = query.service_name {
                if span.resource.service_name != *svc {
                    continue;
                }
            }
            if let Some(min_dur) = query.min_duration_ms {
                if span.duration_ms < min_dur {
                    continue;
                }
            }
            // The time window, as the real backends apply it to span starts.
            if query
                .start_time
                .is_some_and(|start| span.start_time < start)
                || query.end_time.is_some_and(|end| span.start_time > end)
            {
                continue;
            }
            trace_map
                .entry(span.trace_id.clone())
                .or_insert_with(|| (vec![], 0))
                .0
                .push(span);
        }

        // Apply status filter at trace level
        let mut summaries: Vec<TraceSummary> = trace_map
            .into_iter()
            .filter_map(|(trace_id, (spans_in_trace, _))| {
                let error_count = spans_in_trace
                    .iter()
                    .filter(|s| s.status_code == SpanStatusCode::Error)
                    .count() as i64;

                // Status filter: ERROR = traces with errors, OK = traces without
                match query.status {
                    Some(SpanStatusCode::Error) if error_count == 0 => return None,
                    Some(SpanStatusCode::Ok) if error_count > 0 => return None,
                    _ => {}
                }

                // Pick root span (no parent) or longest span
                let root = spans_in_trace
                    .iter()
                    .filter(|s| s.parent_span_id.is_none())
                    .max_by(|a, b| a.duration_ms.partial_cmp(&b.duration_ms).unwrap())
                    .or_else(|| {
                        spans_in_trace
                            .iter()
                            .max_by(|a, b| a.duration_ms.partial_cmp(&b.duration_ms).unwrap())
                    })?;

                let status_code = if error_count > 0 {
                    SpanStatusCode::Error
                } else {
                    SpanStatusCode::Ok
                };

                Some(TraceSummary {
                    trace_id,
                    root_span_name: root.name.clone(),
                    service_name: root.resource.service_name.clone(),
                    deployment_environment: root.resource.deployment_environment.clone(),
                    kind: root.kind,
                    status_code,
                    start_time: root.start_time,
                    duration_ms: root.duration_ms,
                    span_count: spans_in_trace.len() as i64,
                    error_count,
                })
            })
            .collect();

        // Sort as asked: start time (the default) or duration, descending
        // unless ascending is asked for.
        match query.sort_by {
            TraceSortField::StartTime => summaries.sort_by_key(|s| s.start_time),
            TraceSortField::Duration => {
                summaries.sort_by(|a, b| a.duration_ms.total_cmp(&b.duration_ms))
            }
        }
        if query.sort_order == SortOrder::Desc {
            summaries.reverse();
        }

        // Apply pagination
        let offset = query.offset.unwrap_or(0) as usize;
        let limit = query.limit.unwrap_or(50).min(100) as usize;
        let paged = summaries.into_iter().skip(offset).take(limit).collect();

        Ok(paged)
    }

    async fn count_traces(&self, query: TraceQuery) -> StorageResult<u64> {
        let spans = self.spans.lock().unwrap();

        let mut trace_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut trace_errors: std::collections::HashMap<String, bool> =
            std::collections::HashMap::new();

        for span in spans.iter() {
            if span.project_id != query.project_id {
                continue;
            }
            if let Some(ref tid) = query.trace_id {
                if span.trace_id != *tid {
                    continue;
                }
            }
            if let Some(ref svc) = query.service_name {
                if span.resource.service_name != *svc {
                    continue;
                }
            }
            trace_ids.insert(span.trace_id.clone());
            if span.status_code == SpanStatusCode::Error {
                trace_errors.insert(span.trace_id.clone(), true);
            }
        }

        // Apply status filter at trace level
        let count = match query.status {
            Some(SpanStatusCode::Error) => trace_ids
                .iter()
                .filter(|tid| trace_errors.contains_key(*tid))
                .count(),
            Some(SpanStatusCode::Ok) => trace_ids
                .iter()
                .filter(|tid| !trace_errors.contains_key(*tid))
                .count(),
            _ => trace_ids.len(),
        };

        Ok(count as u64)
    }

    async fn has_traces(&self, project_id: i32) -> StorageResult<bool> {
        let spans = self.spans.lock().unwrap();
        Ok(spans.iter().any(|span| span.project_id == project_id))
    }

    async fn apply_retention(&self, _project_id: i32) -> StorageResult<u64> {
        Ok(0)
    }

    async fn get_p95_latency(
        &self,
        _project_id: i32,
        _service_name: &str,
        _window_minutes: i32,
    ) -> StorageResult<f64> {
        Ok(50.0) // 50ms default
    }

    async fn query_genai_trace_summaries(
        &self,
        query: TraceQuery,
    ) -> StorageResult<Vec<GenAiTraceSummary>> {
        let spans = self.spans.lock().unwrap();
        let mut trace_map: std::collections::HashMap<String, Vec<&SpanRecord>> =
            std::collections::HashMap::new();

        for span in spans.iter() {
            if span.project_id != query.project_id {
                continue;
            }
            if !span.attributes.contains_key("gen_ai.system")
                && !span.attributes.contains_key("gen_ai.provider.name")
            {
                continue;
            }
            trace_map
                .entry(span.trace_id.clone())
                .or_default()
                .push(span);
        }

        let mut summaries: Vec<GenAiTraceSummary> = trace_map
            .into_iter()
            .map(|(trace_id, spans_in_trace)| {
                let root = spans_in_trace
                    .iter()
                    .filter(|s| s.parent_span_id.is_none())
                    .max_by(|a, b| a.duration_ms.partial_cmp(&b.duration_ms).unwrap())
                    .or_else(|| spans_in_trace.first())
                    .unwrap();

                let sum_i64_attr = |primary: &str, fallback: Option<&str>| -> Option<i64> {
                    let total: i64 = spans_in_trace
                        .iter()
                        .filter_map(|s| {
                            s.attributes
                                .get(primary)
                                .or_else(|| fallback.and_then(|fb| s.attributes.get(fb)))
                                .and_then(|v| v.parse::<i64>().ok())
                        })
                        .sum();
                    if total > 0 {
                        Some(total)
                    } else {
                        None
                    }
                };

                GenAiTraceSummary {
                    trace_id,
                    root_span_name: root.name.clone(),
                    service_name: root.resource.service_name.clone(),
                    gen_ai_system: root
                        .attributes
                        .get("gen_ai.provider.name")
                        .or_else(|| root.attributes.get("gen_ai.system"))
                        .cloned(),
                    gen_ai_model: root.attributes.get("gen_ai.request.model").cloned(),
                    gen_ai_operation: root.attributes.get("gen_ai.operation.name").cloned(),
                    start_time: root.start_time,
                    duration_ms: root.duration_ms,
                    span_count: spans_in_trace.len() as i64,
                    error_count: spans_in_trace
                        .iter()
                        .filter(|s| s.status_code == SpanStatusCode::Error)
                        .count() as i64,
                    total_input_tokens: sum_i64_attr(
                        "gen_ai.usage.input_tokens",
                        Some("gen_ai.usage.prompt_tokens"),
                    ),
                    total_output_tokens: sum_i64_attr(
                        "gen_ai.usage.output_tokens",
                        Some("gen_ai.usage.completion_tokens"),
                    ),
                    total_cache_creation_input_tokens: sum_i64_attr(
                        "gen_ai.usage.cache_creation.input_tokens",
                        None,
                    ),
                    total_cache_read_input_tokens: sum_i64_attr(
                        "gen_ai.usage.cache_read.input_tokens",
                        None,
                    ),
                }
            })
            .collect();

        summaries.sort_by_key(|s| std::cmp::Reverse(s.start_time));
        Ok(summaries)
    }

    async fn get_genai_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiSpanDetail>> {
        let spans = self.spans.lock().unwrap();
        // Return ALL spans in the trace (not just GenAI-attributed ones)
        // to show the full trace tree including HTTP, DB, and tool spans.
        let details: Vec<GenAiSpanDetail> = spans
            .iter()
            .filter(|s| s.project_id == project_id && s.trace_id == trace_id)
            .map(|s| {
                GenAiSpanDetail::from_span_attrs(
                    s.span_id.clone(),
                    s.parent_span_id.clone(),
                    s.name.clone(),
                    s.kind,
                    s.start_time,
                    s.duration_ms,
                    s.status_code,
                    s.attributes.clone(),
                )
            })
            .collect();
        Ok(details)
    }

    async fn count_genai_traces(&self, query: TraceQuery) -> StorageResult<u64> {
        let spans = self.spans.lock().unwrap();
        let trace_ids: std::collections::HashSet<String> = spans
            .iter()
            .filter(|s| {
                s.project_id == query.project_id
                    && (s.attributes.contains_key("gen_ai.system")
                        || s.attributes.contains_key("gen_ai.provider.name"))
            })
            .map(|s| s.trace_id.clone())
            .collect();
        Ok(trace_ids.len() as u64)
    }

    async fn get_genai_trace_events(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiEvent>> {
        let spans = self.spans.lock().unwrap();
        let mut events = Vec::new();
        for span in spans.iter() {
            if span.project_id != project_id || span.trace_id != trace_id {
                continue;
            }
            for event in &span.events {
                if event.name.starts_with("gen_ai.") {
                    events.push(GenAiEvent {
                        span_id: span.span_id.clone(),
                        trace_id: trace_id.to_string(),
                        event_name: event.name.clone(),
                        timestamp: event.timestamp,
                        attributes: event.attributes.clone(),
                    });
                }
            }
        }
        Ok(events)
    }
}

// ── Protobuf trace tree builders ────────────────────────────────────

use crate::proto;
use prost::Message;

/// Helper to build a KeyValue attribute.
pub fn kv(key: &str, string_value: &str) -> proto::common::v1::KeyValue {
    proto::common::v1::KeyValue {
        key: key.to_string(),
        value: Some(proto::common::v1::AnyValue {
            value: Some(proto::common::v1::any_value::Value::StringValue(
                string_value.to_string(),
            )),
        }),
    }
}

/// Build a protobuf Resource with service.name.
pub fn resource(service_name: &str) -> proto::resource::v1::Resource {
    proto::resource::v1::Resource {
        attributes: vec![kv("service.name", service_name)],
        dropped_attributes_count: 0,
    }
}

/// Build a minimal gauge `MetricPoint` for storage-level tests, with the given
/// data-point attributes. All histogram/exponential/summary fields are left
/// empty — callers that need those should construct the point directly.
pub fn metric_point(
    project_id: i32,
    metric_name: &str,
    timestamp: chrono::DateTime<chrono::Utc>,
    attributes: &[(&str, &str)],
) -> MetricPoint {
    MetricPoint {
        ingest_identity: None,
        project_id,
        deployment_id: None,
        resource: ResourceInfo {
            service_name: "svc".to_string(),
            service_version: None,
            deployment_environment: None,
            attributes: std::collections::BTreeMap::new(),
        },
        metric_name: metric_name.to_string(),
        metric_type: MetricType::Gauge,
        unit: String::new(),
        description: None,
        timestamp,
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
        exemplars: Vec::new(),
        attributes: attributes
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

/// Build a single protobuf Span.
#[allow(clippy::too_many_arguments)]
pub fn span(
    trace_id: &[u8; 16],
    span_id: &[u8; 8],
    parent_span_id: &[u8],
    name: &str,
    kind: i32,
    start_nanos: u64,
    end_nanos: u64,
    status_code: i32,
) -> proto::trace::v1::Span {
    proto::trace::v1::Span {
        trace_id: trace_id.to_vec(),
        span_id: span_id.to_vec(),
        parent_span_id: parent_span_id.to_vec(),
        name: name.to_string(),
        kind,
        start_time_unix_nano: start_nanos,
        end_time_unix_nano: end_nanos,
        attributes: vec![],
        dropped_attributes_count: 0,
        events: vec![],
        dropped_events_count: 0,
        links: vec![],
        dropped_links_count: 0,
        status: Some(proto::trace::v1::Status {
            code: status_code,
            message: String::new(),
        }),
        trace_state: String::new(),
        flags: 0,
    }
}

/// Build an ExportTraceServiceRequest from spans grouped under one resource.
pub fn trace_request(
    resource_proto: proto::resource::v1::Resource,
    spans: Vec<proto::trace::v1::Span>,
) -> proto::collector::trace::v1::ExportTraceServiceRequest {
    proto::collector::trace::v1::ExportTraceServiceRequest {
        resource_spans: vec![proto::trace::v1::ResourceSpans {
            resource: Some(resource_proto),
            scope_spans: vec![proto::trace::v1::ScopeSpans {
                scope: None,
                spans,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
}

/// Encode a protobuf message to bytes.
pub fn encode_proto<M: Message>(msg: &M) -> Vec<u8> {
    msg.encode_to_vec()
}

/// Build a 3-span trace tree:
///
/// ```text
/// root-span (SERVER)
///   ├── child-db-query (CLIENT)
///   └── child-http-call (CLIENT)
///        └── grandchild-parse (INTERNAL)
/// ```
///
/// Returns (trace_id_hex, encoded_protobuf_bytes).
pub fn build_sample_trace_tree() -> (String, Vec<u8>) {
    let trace_id: [u8; 16] = [
        0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        0x99,
    ];
    let root_id: [u8; 8] = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
    let child_db_id: [u8; 8] = [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18];
    let child_http_id: [u8; 8] = [0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28];
    let grandchild_id: [u8; 8] = [0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38];

    let base_time: u64 = 1_700_000_000_000_000_000; // ~2023-11-14

    let root = span(
        &trace_id,
        &root_id,
        &[], // no parent
        "GET /api/users",
        2, // SERVER
        base_time,
        base_time + 100_000_000, // 100ms
        1,                       // OK
    );

    let child_db = span(
        &trace_id,
        &child_db_id,
        &root_id,
        "SELECT * FROM users",
        3, // CLIENT
        base_time + 5_000_000,
        base_time + 25_000_000, // 20ms
        1,                      // OK
    );

    let child_http = span(
        &trace_id,
        &child_http_id,
        &root_id,
        "POST /external/validate",
        3, // CLIENT
        base_time + 30_000_000,
        base_time + 80_000_000, // 50ms
        1,                      // OK
    );

    let grandchild = span(
        &trace_id,
        &grandchild_id,
        &child_http_id,
        "parse_response",
        1, // INTERNAL
        base_time + 60_000_000,
        base_time + 75_000_000, // 15ms
        1,                      // OK
    );

    let res = resource("my-api-service");
    let request = trace_request(res, vec![root, child_db, child_http, grandchild]);
    let trace_id_hex = hex::encode(trace_id);

    (trace_id_hex, encode_proto(&request))
}

/// Reconstruct a trace tree from flat spans, returning a map of span_id -> children.
pub fn build_tree(spans: &[SpanRecord]) -> HashMap<String, Vec<String>> {
    let mut tree: HashMap<String, Vec<String>> = HashMap::new();
    for span in spans {
        if let Some(parent) = &span.parent_span_id {
            tree.entry(parent.clone())
                .or_default()
                .push(span.span_id.clone());
        }
    }
    tree
}

/// Find root spans (those with no parent_span_id).
pub fn find_roots(spans: &[SpanRecord]) -> Vec<&SpanRecord> {
    spans
        .iter()
        .filter(|s| s.parent_span_id.is_none())
        .collect()
}
