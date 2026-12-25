// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! TimescaleDB storage backend for OTel data.
//!
//! Stores metrics, traces, and logs in TimescaleDB hypertables with
//! automatic downsampling via continuous aggregates, compression, and
//! retention policies.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, FromQueryResult, Statement, StreamTrait,
    TransactionTrait,
};
use std::sync::{Arc, LazyLock};
use temps_core::escape::escape_like;
use temps_database::{JsonRowsInsert, JsonRowsInsertError};
use tracing::{debug, error, warn};

use super::histogram_window::{
    estimate_sum_within, histogram_bucket, lookback_start, merge_summary, snapshot_in_range,
    truncate_to_keys, CumulativeSnapshot, CumulativeWindows,
};
use super::label_aliases::label_alias;
use super::{
    clamp_ingest_error_limit, truncate_sample_message, BaselinePoint, DeployEvent, MinuteAggregate,
    OtelStorage, StorageResult, INGEST_ERROR_WINDOW_DAYS,
};
use crate::error::{OtelError, StorageErrorKind};
use crate::ingest::decode::{INGEST_ENVIRONMENT_ATTRIBUTE, SENTRY_ENVIRONMENT_ATTRIBUTE};
use crate::types::*;

/// The SQL predicate selecting rows of one environment, for a span or trace
/// summary table qualified by `alias` (`"otel_spans."`, `"s."`, `"ts."`), with
/// the environment id bound at `$param_idx` (used three times). The alias must
/// not be empty: the subquery reads `environments`, which has its own
/// `project_id`, so an unqualified column would compare the environment's
/// project with itself.
///
/// A row Temps deployed carries its `deployment_id`, and the deployment
/// names the environment. A row with no deployment (an External project's
/// OTLP export or Sentry SDK, which Temps never deploys) only says which
/// environment it belongs to through `deployment_environment`, the name the
/// console already shows in its Environment column. It belongs to the
/// environment when that matches the environment's name or slug in the same
/// project, ignoring case.
///
/// A `deployment_id` of `0` is no deployment too: the path-based ingest
/// routes stored the `0` of `/{project}/{environment}/0/...` as it came
/// before they read it as "none", and those rows are read as they are
/// rather than rewritten.
fn environment_filter_sql(alias: &str, param_idx: u32) -> String {
    format!(
        "({alias}deployment_id IN (SELECT id FROM deployments WHERE environment_id = ${param_idx}) \
         OR (({alias}deployment_id IS NULL OR {alias}deployment_id = 0) \
         AND lower({alias}deployment_environment) IN (\
         SELECT lower(name) FROM environments \
         WHERE id = ${param_idx} AND project_id = {alias}project_id \
         UNION ALL SELECT lower(slug) FROM environments \
         WHERE id = ${param_idx} AND project_id = {alias}project_id)))"
    )
}

/// One environment's spans, resolved from Postgres for a backend that
/// cannot join it ([`TimescaleDbStorage::environment_span_scope`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EnvironmentSpanScope {
    /// The environment's deployments in the project.
    pub deployment_ids: Vec<i32>,
    /// Its name and slug, lowercased: what a span with no deployment
    /// carries as `deployment_environment`, compared ignoring case.
    pub labels: Vec<String>,
}

/// The SQL predicate selecting one environment's logs, with the environment
/// id bound at `$param_idx`.
///
/// - A log Temps deployed matches through its deployment, and only a
///   deployment of the log's own project.
/// - A log sent with credentials bound to an environment carries that
///   environment's id, written by ingest (never taken from the sender):
///   an OTLP token scoped to an environment, or the environment in the
///   ingest path ([`INGEST_ENVIRONMENT_ATTRIBUTE`]), else a Sentry DSN
///   created for one ([`SENTRY_ENVIRONMENT_ATTRIBUTE`]). The credentials
///   decide, in that order: such a log belongs to that environment whatever
///   the sender put in `deployment_environment`. The environment must be in
///   the log's project, so the attribute can name no more than the label
///   could.
/// - Any other log with no deployment (an External project's OTLP export)
///   matches when its `deployment_environment` equals the environment's
///   name or slug, ignoring case, as [`environment_filter_sql`] does for
///   spans. A `deployment_id` of `0`, what path-based ingest stored before
///   it read the path's `0` as "none", counts as no deployment.
/// - A platform record (recorded connections) of the environment has no
///   deployment and the environment's id as its `deployment` workload id.
///
/// No subquery refers to the log row, so Postgres runs each once per query
/// (an init plan, or a hashed set for `IN`) rather than once per scanned
/// row; the project checks compare the row with what the subqueries return.
fn log_environment_filter_sql(param_idx: u32) -> String {
    let environment = format!("FROM environments WHERE id = ${param_idx}");
    format!(
        "((otel_log_events.project_id, otel_log_events.deployment_id) IN \
         (SELECT project_id, id FROM deployments WHERE environment_id = ${param_idx}) \
         OR ((otel_log_events.deployment_id IS NULL OR otel_log_events.deployment_id = 0) \
         AND otel_log_events.project_id = (SELECT project_id {environment}) \
         AND COALESCE(COALESCE(\
         otel_log_events.attributes ->> '{INGEST_ENVIRONMENT_ATTRIBUTE}', \
         otel_log_events.attributes ->> '{SENTRY_ENVIRONMENT_ATTRIBUTE}') \
         = (SELECT id::text {environment}), \
         lower(otel_log_events.deployment_environment) IN \
         (SELECT lower(name) {environment} UNION ALL SELECT lower(slug) {environment}))) \
         OR (otel_log_events.deployment_id IS NULL \
         AND otel_log_events.workload_kind = 'deployment' \
         AND otel_log_events.workload_id = ${param_idx}))"
    )
}

// ── Interval / aggregation helpers ─────────────────────────────────────────
//
// These are ported verbatim from the ClickHouse backend so both paths share
// the same SQL-injection-safe interval-to-canonical-string logic.

/// Translate a human interval string into a canonical Postgres/TimescaleDB
/// interval token that is safe to interpolate into SQL (it is never user
/// bytes — only our own controlled keyword strings survive).
///
/// Returns `"1 hour"` for any unrecognised input.
fn translate_bucket_interval_pg(interval: &str) -> String {
    const DEFAULT: &str = "1 hour";
    let trimmed = interval.trim();

    let mut parts = trimmed.split_whitespace();
    let (count_str, unit_raw): (String, String) = match (parts.next(), parts.next()) {
        (Some(count), Some(unit)) => {
            if parts.next().is_some() {
                return DEFAULT.to_string();
            }
            (count.to_string(), unit.to_string())
        }
        (Some(single), None) => {
            let split = single
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(single.len());
            if split == 0 || split == single.len() {
                return DEFAULT.to_string();
            }
            (single[..split].to_string(), single[split..].to_string())
        }
        _ => return DEFAULT.to_string(),
    };

    let Ok(count) = count_str.parse::<u32>() else {
        return DEFAULT.to_string();
    };
    if count == 0 || count > 100_000 {
        return DEFAULT.to_string();
    }

    let unit = match unit_raw.to_ascii_lowercase().as_str() {
        "second" | "seconds" | "sec" | "secs" | "s" => "second",
        "minute" | "minutes" | "min" | "mins" | "m" => "minute",
        "hour" | "hours" | "hr" | "hrs" | "h" => "hour",
        "day" | "days" | "d" => "day",
        "week" | "weeks" | "w" => "week",
        _ => return DEFAULT.to_string(),
    };
    format!("{count} {unit}")
}

/// Derive the bucket width in whole seconds from a canonical interval string
/// produced by [`translate_bucket_interval_pg`].
fn interval_seconds_pg(interval: &str) -> i64 {
    const HOUR: i64 = 3600;
    let mut parts = interval.split_whitespace();
    let Some(count) = parts.next().and_then(|c| c.parse::<i64>().ok()) else {
        return HOUR;
    };
    let unit_secs = match parts.next() {
        Some("second") => 1,
        Some("minute") => 60,
        Some("hour") => HOUR,
        Some("day") => 86_400,
        Some("week") => 604_800,
        _ => return HOUR,
    };
    (count * unit_secs).max(1)
}

/// Validate that a metric label key contains only safe characters.
/// Mirrors the allowlist in `temps-metrics::validate_metric_name`. A bad key is
/// a client error (`Validation` → HTTP 400), not a server error.
fn validate_label_key(key: &str) -> Result<(), OtelError> {
    if key.is_empty() {
        return Err(OtelError::Validation {
            message: "label key is empty (only [a-zA-Z0-9_.:-] allowed)".to_string(),
        });
    }
    for ch in key.chars() {
        if !matches!(ch, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '.' | '-' | ':') {
            return Err(OtelError::Validation {
                message: format!(
                    "label key '{key}' is outside the allowed character set [a-zA-Z0-9_.:-]"
                ),
            });
        }
    }
    Ok(())
}

/// TimescaleDB-backed OTel storage.
pub struct TimescaleDbStorage {
    db: Arc<DatabaseConnection>,
    s3_client: Option<Arc<S3LogArchiver>>,
    /// Per-project storage quota. `None` disables quota enforcement: ingest
    /// never runs the per-project usage estimate (see `get_storage_quota`).
    quota_bytes_per_project: Option<u64>,
    /// Shared attribute-key -> slot mapping, populated by `FacetService`.
    /// `None` when facets aren't wired up (e.g. some test harnesses); ingest
    /// and query both fall back to unfaceted behavior in that case, same as
    /// the ClickHouse backend.
    facet_cache: Option<crate::services::FacetCache>,
}

/// S3 log archiver configuration.
pub struct S3LogArchiver {
    client: aws_sdk_s3::Client,
    bucket: String,
    prefix: String,
}

impl S3LogArchiver {
    pub async fn new(
        region: &str,
        endpoint: Option<&str>,
        access_key: &str,
        secret_key: &str,
        bucket: String,
        prefix: String,
    ) -> Result<Self, OtelError> {
        let credentials =
            aws_sdk_s3::config::Credentials::new(access_key, secret_key, None, None, "temps-otel");
        let creds_provider = aws_sdk_s3::config::SharedCredentialsProvider::new(credentials);
        let region_provider = aws_config::meta::region::RegionProviderChain::first_try(
            aws_sdk_s3::config::Region::new(region.to_string()),
        );

        let mut config_builder = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(region_provider)
            .credentials_provider(creds_provider);
        if let Some(ep) = endpoint {
            config_builder = config_builder.endpoint_url(ep);
        }
        let config = config_builder.load().await;
        let mut s3_config_builder = aws_sdk_s3::config::Builder::from(&config);
        if endpoint.is_some() {
            s3_config_builder = s3_config_builder.force_path_style(true);
        }
        let client = aws_sdk_s3::Client::from_conf(s3_config_builder.build());

        Ok(Self {
            client,
            bucket,
            prefix,
        })
    }

    async fn upload_ndjson(&self, project_id: i32, records: &[LogRecord]) -> Result<(), OtelError> {
        if records.is_empty() {
            return Ok(());
        }

        let now = Utc::now();
        let key = format!(
            "{}/project_{}/{}/{}.ndjson.gz",
            self.prefix,
            project_id,
            now.format("%Y/%m/%d/%H"),
            uuid::Uuid::new_v4()
        );

        let mut ndjson = String::new();
        for record in records {
            let line = serde_json::to_string(record).map_err(|e| OtelError::S3 {
                project_id,
                reason: format!("Failed to serialize log record: {}", e),
            })?;
            ndjson.push_str(&line);
            ndjson.push('\n');
        }

        // Gzip compress the NDJSON
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(ndjson.as_bytes())
            .map_err(|e| OtelError::S3 {
                project_id,
                reason: format!("Failed to compress log data: {}", e),
            })?;
        let compressed = encoder.finish().map_err(|e| OtelError::S3 {
            project_id,
            reason: format!("Failed to finish compression: {}", e),
        })?;

        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(&key)
            .body(compressed.into())
            .content_type("application/x-ndjson")
            .content_encoding("gzip")
            .send()
            .await
            .map_err(|e| OtelError::S3 {
                project_id,
                reason: format!("S3 upload failed for key {}: {}", key, e),
            })?;

        debug!(
            project_id,
            key,
            records = records.len(),
            "Archived log records to S3"
        );
        Ok(())
    }
}

impl TimescaleDbStorage {
    async fn trace_summary_rebuild_pending(&self) -> StorageResult<bool> {
        let state_exists = self
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT to_regclass('otel_trace_summary_rebuild_state') IS NOT NULL AS present"
                    .to_string(),
            ))
            .await?
            .and_then(|row| row.try_get::<bool>("", "present").ok())
            .unwrap_or(false);
        if !state_exists {
            return Ok(false);
        }
        Ok(self
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT EXISTS (SELECT 1 FROM otel_trace_summary_rebuild_state \
                 WHERE NOT completed) AS pending"
                    .to_string(),
            ))
            .await?
            .and_then(|row| row.try_get::<bool>("", "pending").ok())
            .unwrap_or(false))
    }

    pub fn new(db: Arc<DatabaseConnection>, s3_client: Option<Arc<S3LogArchiver>>) -> Self {
        Self {
            db,
            s3_client,
            quota_bytes_per_project: None,
            facet_cache: None,
        }
    }

    /// Create a new storage backend with custom quota and facet settings.
    /// Retention is enforced by the TimescaleDB retention policies.
    pub fn with_config(
        db: Arc<DatabaseConnection>,
        s3_client: Option<Arc<S3LogArchiver>>,
        quota_bytes_per_project: Option<u64>,
        facet_cache: Option<crate::services::FacetCache>,
    ) -> Self {
        Self {
            db,
            s3_client,
            quota_bytes_per_project,
            facet_cache,
        }
    }

    /// Execute a batch insert using raw SQL with parameter binding.
    ///
    /// Writes all 31 columns (17 legacy + 14 full-fidelity added by
    /// m20260629_000001_otel_metrics_full_fidelity).  The 14 new columns are
    /// all nullable so the INSERT is safe on instances that have not yet run
    /// the migration — Postgres will error with "column does not exist" but
    /// the migration is always applied before ingest in production.
    /// The caller claims optional adapter identities in the native transaction.
    /// Unidentified OTLP records retain their existing at-least-once semantics.
    async fn batch_insert_metrics<C: ConnectionTrait>(
        &self,
        db: &C,
        points: &[MetricPoint],
    ) -> StorageResult<u64> {
        // One OTLP export carries every point a service collected, which can
        // exceed one statement's bind parameters: insert it in chunks (the
        // caller wraps several in a transaction).
        let mut stored = 0;
        for chunk in points.chunks(METRIC_ROWS_PER_STATEMENT) {
            stored += self.insert_metric_rows(db, chunk).await?;
        }
        Ok(stored)
    }

    /// One `INSERT` of at most [`METRIC_ROWS_PER_STATEMENT`] metric rows.
    async fn insert_metric_rows<C: ConnectionTrait>(
        &self,
        db: &C,
        points: &[MetricPoint],
    ) -> StorageResult<u64> {
        if points.is_empty() {
            return Ok(0);
        }

        let mut rows: Vec<Vec<sea_orm::Value>> = Vec::with_capacity(points.len());

        for p in points {
            // ── Serialise JSONB fields (never .unwrap() — fall back to null) ──

            let attrs_json = json_object(&p.attributes);

            let bounds_json = p
                .histogram_bounds
                .as_ref()
                .and_then(|b| serde_json::to_value(b).ok());
            let bucket_counts_json = p
                .histogram_bucket_counts
                .as_ref()
                .and_then(|c| serde_json::to_value(c).ok());

            // Exponential histogram bucket-count arrays (Vec<u64> → JSON).
            let exp_positive_counts_json = p
                .exp_positive_counts
                .as_ref()
                .and_then(|v| serde_json::to_value(v).ok());
            let exp_negative_counts_json = p
                .exp_negative_counts
                .as_ref()
                .and_then(|v| serde_json::to_value(v).ok());

            // Summary quantiles: Vec<(f64, f64)> → [[q, v], …].
            let summary_quantiles_json = p.summary_quantiles.as_ref().and_then(|pairs| {
                let arr: Vec<serde_json::Value> = pairs
                    .iter()
                    .map(|(q, v)| serde_json::json!([q, v]))
                    .collect();
                serde_json::to_value(arr).ok()
            });

            // Exemplars: serialise as array of objects.
            let exemplars_json = if p.exemplars.is_empty() {
                None
            } else {
                serde_json::to_value(&p.exemplars).ok()
            };

            // flags: stored as i32 (Postgres INTEGER).
            let flags_i32 = p.flags as i32;
            // exp_zero_count: u64 → i64 (Postgres BIGINT).
            let exp_zero_count_i64 = p.exp_zero_count.map(|v| v as i64);

            rows.push(vec![
                // Legacy 17 columns
                p.project_id.into(),
                p.deployment_id.into(),
                p.resource.service_name.clone().into(),
                p.resource.service_version.clone().into(),
                p.resource.deployment_environment.clone().into(),
                p.metric_name.clone().into(),
                p.metric_type.to_string().into(),
                p.unit.clone().into(),
                p.timestamp.into(),
                p.value.into(),
                p.histogram_count.map(|c| c as i64).into(),
                p.histogram_sum.into(),
                p.histogram_min.into(),
                p.histogram_max.into(),
                bounds_json.into(),
                bucket_counts_json.into(),
                attrs_json.into(),
                // New 14 full-fidelity columns
                p.start_time.into(),
                p.temporality.map(|t| t.to_string()).into(),
                p.is_monotonic.into(),
                flags_i32.into(),
                p.description.clone().into(),
                p.exp_scale.into(),
                exp_zero_count_i64.into(),
                p.exp_zero_threshold.into(),
                p.exp_positive_offset.into(),
                exp_positive_counts_json.into(),
                p.exp_negative_offset.into(),
                exp_negative_counts_json.into(),
                summary_quantiles_json.into(),
                exemplars_json.into(),
            ]);
        }

        let statement = json_rows_statement(&METRIC_INSERT, &rows)?;
        let result = db.execute(statement).await?;

        Ok(result.rows_affected())
    }

    /// # Unidentified writes are not idempotent — no unknown-outcome retries
    ///
    /// This is a plain multi-row `INSERT` with no `ON CONFLICT` clause, so
    /// re-sending the same batch inserts every row a second time. There is no
    /// unique key to conflict on, and adding one is not currently possible:
    /// `otel_spans` is a hypertable with a **space partition on `id`**
    /// (`create_hypertable('otel_spans', 'start_time', partitioning_column =>
    /// 'id', number_partitions => 4)`), and TimescaleDB refuses any unique
    /// index that omits a partitioning column:
    ///
    /// ```text
    /// ERROR: cannot create a unique index without the column "id" (used in partitioning)
    /// ```
    ///
    /// Including `id` would defeat the purpose — it is `BIGSERIAL`, so each
    /// attempt draws a fresh value and `ON CONFLICT` would never fire. The
    /// natural key we would want, `(project_id, trace_id, span_id,
    /// start_time)`, is therefore unavailable until the `id` space dimension
    /// is removed, which means rebuilding the hypertable (TimescaleDB has no
    /// "drop dimension") and copying up to 90 days of spans. That is its own
    /// migration, not a line in this function.
    ///
    /// Until then, safety lives in the *retry classification* instead: see
    /// [`crate::error::StorageErrorKind::is_transient`], which only lets the
    /// Postgres path retry a failure that proves nothing was ever sent.
    /// `timescaledb_storage_test.rs::duplicate_batch_insert_duplicates_rows`
    /// pins the current non-idempotent behaviour so this comment cannot go
    /// stale silently.
    async fn batch_insert_spans<C>(&self, db: &C, spans: &[SpanRecord]) -> StorageResult<u64>
    where
        C: ConnectionTrait,
    {
        if spans.is_empty() {
            return Ok(0);
        }

        // Load the facet cache once for this batch (lock-free ArcSwap read),
        // same pattern as ClickHouseOtelStorage's ingest path.
        let facet_snapshot = self
            .facet_cache
            .as_ref()
            .map(|c| c.load_full())
            .unwrap_or_else(|| std::sync::Arc::new(std::collections::HashMap::new()));
        // Invert key->slot into slot->key once per batch, not once per span
        // per slot — see `invert_facet_slots` doc for why.
        let facet_slots = crate::services::facet_service::invert_facet_slots(&facet_snapshot);

        let mut rows: Vec<Vec<sea_orm::Value>> = Vec::with_capacity(spans.len());

        for s in spans {
            let attrs_json = json_object(&s.attributes);
            let events_json = json_array(&s.events);

            let mut values: Vec<sea_orm::Value> = Vec::with_capacity(SPAN_INSERT_COLUMNS.len());
            values.extend_from_slice(&[
                s.project_id.into(),
                s.deployment_id.into(),
                s.resource.service_name.clone().into(),
                s.resource.service_version.clone().into(),
                s.resource.deployment_environment.clone().into(),
                s.trace_id.clone().into(),
                s.span_id.clone().into(),
                s.parent_span_id.clone().into(),
                s.name.clone().into(),
                s.kind.to_string().into(),
                s.start_time.into(),
                s.end_time.into(),
                s.duration_ms.into(),
                s.status_code.to_string().into(),
                s.status_message.clone().into(),
                attrs_json.into(),
                events_json.into(),
            ]);
            for key in &facet_slots {
                let value: Option<String> = key.and_then(|k| s.attributes.get(k).cloned());
                values.push(value.into());
            }
            rows.push(values);
        }

        let statement = json_rows_statement(&SPAN_INSERT, &rows)?;
        let result = db.execute(statement).await?;

        Ok(result.rows_affected())
    }

    /// Maintain the `otel_trace_summaries` pre-aggregated table from a batch of
    /// spans.
    ///
    /// The traces *list* view reads from this table instead of running
    /// `GROUP BY trace_id` over the spans hypertable on every request (which
    /// sorts on a computed aggregate and can't use an index — the scaling wall
    /// at millions of traces). Here we fold the batch into one delta per
    /// distinct `(project_id, trace_id)` in Rust, then issue a single
    /// multi-row `INSERT … ON CONFLICT DO UPDATE` that accumulates the
    /// running aggregates.
    ///
    /// **Correct under late-arriving spans.** Spans dribble in across time with
    /// no "trace complete" signal, so the upsert is purely accumulative:
    /// `span_count`/`error_count` add, `start_time` takes the LEAST, and
    /// `duration_ms` takes the GREATEST. The root span (parent_span_id IS NULL)
    /// owns `root_span_name`/`service_name`/`kind`/`deployment_environment`/
    /// `deployment_id`; before a root arrives, the longest child span provides
    /// a useful fallback identity. Once a root has been recorded (`has_root =
    /// true`) a later non-root span never overwrites those fields.
    ///
    /// This runs on the ingest hot path but adds only one statement per batch
    /// (rows = distinct traces in the batch, not spans), against a small, hot,
    /// index-cached table. This statement runs in the same transaction as the
    /// raw-span insert, so either both durable representations commit or
    /// neither does.
    async fn upsert_trace_summaries<C>(&self, db: &C, spans: &[SpanRecord]) -> StorageResult<u64>
    where
        C: ConnectionTrait,
    {
        if spans.is_empty() {
            return Ok(0);
        }

        // Fold the batch into one delta per distinct trace (pure, unit-tested).
        let deltas = fold_trace_deltas(spans);

        // One fixed-shape INSERT … ON CONFLICT DO UPDATE (see
        // [`TRACE_SUMMARY_UPSERT`]). `last_seen` takes its `now()` default.
        let mut rows: Vec<Vec<sea_orm::Value>> = Vec::with_capacity(deltas.len());
        for d in &deltas {
            rows.push(vec![
                d.project_id.into(),
                d.trace_id.clone().into(),
                d.identity_span_id.clone().into(),
                // Root fields contain the longest-child fallback when the
                // batch has no root. The conflict clause never lets a fallback
                // overwrite an identity already supplied by a root.
                d.root_span_name.clone().unwrap_or_default().into(),
                d.root_service_name.clone().unwrap_or_default().into(),
                d.root_kind
                    .clone()
                    .unwrap_or_else(|| "INTERNAL".to_string())
                    .into(),
                d.root_env.clone().into(),
                d.root_deployment_id.into(),
                d.start_time.into(),
                d.last_span_start_time.into(),
                d.max_duration_ms.into(),
                d.span_count.into(),
                d.error_count.into(),
                d.has_root.into(),
            ]);
        }

        let statement = json_rows_statement(&TRACE_SUMMARY_UPSERT, &rows)?;
        let result = db.execute(statement).await?;

        Ok(result.rows_affected())
    }

    /// The caller claims optional adapter identities in the native transaction.
    /// Unidentified OTLP records retain their existing at-least-once semantics.
    ///
    /// One statement per [`LOG_ROWS_PER_STATEMENT`] records, bounding one
    /// statement's payload. A caller with more than that passes a
    /// transaction, so the batch is stored whole or not
    /// at all.
    async fn batch_insert_logs<C: ConnectionTrait>(
        &self,
        db: &C,
        records: &[LogRecord],
    ) -> StorageResult<u64> {
        let mut stored = 0;
        for chunk in records.chunks(LOG_ROWS_PER_STATEMENT) {
            stored += self.insert_log_rows(db, chunk).await?;
        }
        Ok(stored)
    }

    async fn insert_log_rows<C: ConnectionTrait>(
        &self,
        db: &C,
        records: &[LogRecord],
    ) -> StorageResult<u64> {
        if records.is_empty() {
            return Ok(0);
        }

        let mut rows: Vec<Vec<sea_orm::Value>> = Vec::with_capacity(records.len());

        for r in records {
            let attrs_json = json_object(&r.attributes);

            rows.push(vec![
                r.project_id.into(),
                r.deployment_id.into(),
                r.resource.service_name.clone().into(),
                r.resource.service_version.clone().into(),
                r.resource.deployment_environment.clone().into(),
                r.timestamp.into(),
                r.observed_timestamp.into(),
                r.severity.to_string().into(),
                r.severity_text.clone().into(),
                r.body.clone().into(),
                r.trace_id.clone().into(),
                r.span_id.clone().into(),
                attrs_json.into(),
                json_object(&r.attribute_types).into(),
                r.workload
                    .map(|workload| workload.kind.as_str().to_string())
                    .into(),
                r.workload.map(|workload| workload.id).into(),
            ]);
        }

        let statement = json_rows_statement(&LOG_INSERT, &rows)?;
        let result = db.execute(statement).await?;

        Ok(result.rows_affected())
    }
}

// ── Query result structs ────────────────────────────────────────────

/// Row returned by the scalar metric aggregation query.
#[derive(Debug, FromQueryResult)]
struct MetricBucketRow {
    bucket: DateTime<Utc>,
    avg_value: f64,
    min_value: f64,
    max_value: f64,
    count: i64,
    agg_value: f64,
    // Serialised group-by label values as a JSON array (["v1","v2",…]).
    series_values_json: Option<serde_json::Value>,
}

/// Row returned by the histogram aggregation sub-query.
#[derive(Debug)]
struct HistogramBucketRow {
    bucket: DateTime<Utc>,
    series_values_json: Option<serde_json::Value>,
    hcount: i64,
    hsum: f64,
    hmin: Option<f64>,
    hmax: Option<f64>,
    hbuckets: Option<serde_json::Value>,
}

/// SQL predicate: the row is an explicit-bucket histogram point, i.e. it has
/// bucket counts. A histogram with no explicit bounds is valid OTLP (one
/// bucket holding every observation), so the bounds are not required. Those
/// rows are read through the histogram windows of `query_metrics`, never
/// through the scalar `value` column (the mean since the series started).
///
/// The exception is a point with no bounds holding exactly one observation:
/// Sentry distributions store each sample that way, and its `value` is the
/// sample itself, so it stays a scalar row and keeps exact quantiles over the
/// samples. A one-bucket point carries no distribution to window anyway.
const HISTOGRAM_ROW_SQL: &str = "(CASE WHEN jsonb_typeof(histogram_bucket_counts) = 'array' \
     THEN jsonb_array_length(histogram_bucket_counts) > 0 \
     AND (histogram_count IS DISTINCT FROM 1 \
     OR (CASE WHEN jsonb_typeof(histogram_bounds) = 'array' \
     THEN jsonb_array_length(histogram_bounds) > 0 ELSE false END)) \
     ELSE false END)";

/// The row's bucket bounds as JSON text, `[]` when it has none.
const BOUNDS_TEXT_SQL: &str = "COALESCE(histogram_bounds, '[]'::jsonb)::text";

/// Histogram windows keyed like the scalar rows: `(bucket_ms, series_json_key)`
/// to `(bucket, series_values_json, summary)`.
type HistogramWindows = std::collections::HashMap<
    (i64, String),
    (DateTime<Utc>, Option<serde_json::Value>, HistogramSummary),
>;

#[derive(Debug, FromQueryResult)]
struct MetricNameRow {
    metric_name: String,
}

#[derive(Debug, FromQueryResult)]
struct LabelKeyRow {
    label_key: String,
}

#[derive(Debug, FromQueryResult)]
struct LabelValueRow {
    label_value: String,
}

#[derive(Debug, FromQueryResult)]
struct BaselineRow {
    hour_of_day: i32,
    day_of_week: i32,
    avg_value: f64,
    stddev_value: f64,
    sample_count: i64,
}

#[derive(Debug, FromQueryResult)]
struct MinuteAggregateRow {
    bucket: DateTime<Utc>,
    avg_value: f64,
    count: i64,
}

#[derive(Debug, FromQueryResult)]
struct DeployRow {
    id: i32,
    project_id: i32,
    environment_id: Option<i32>,
    created_at: DateTime<Utc>,
}

#[derive(Debug, FromQueryResult)]
struct P95Row {
    p95: f64,
}

// ── OtelStorage implementation ──────────────────────────────────────

impl TimescaleDbStorage {
    /// Per-window explicit-bucket histograms for `query_metrics`, per (time
    /// bucket, group).
    ///
    /// - DELTA (and unspecified) points already hold one export interval's
    ///   observations: the points of a bucket that share a bucket layout are
    ///   added element-wise, and layouts are then merged
    ///   ([`merge_summary`]).
    /// - CUMULATIVE points hold running totals. The latest snapshot of each
    ///   series per bucket is read, starting one bucket (plus a margin) before
    ///   the query so the first bucket has a baseline, and each window is the
    ///   increase over the series' previous snapshot ([`CumulativeWindows`]).
    ///   A series is (metric, deployment, service, attribute set, start
    ///   time), so replicas and restarts are separate series.
    async fn histogram_windows(
        &self,
        query: &MetricQuery,
        interval: &str,
        interval_secs: i64,
        limit: i64,
    ) -> StorageResult<HistogramWindows> {
        let group_cols: Vec<String> = (0..query.group_by.len())
            .map(|i| format!("gb_{i}"))
            .collect();
        // `, gb_0, gb_1` suffix reused in every GROUP BY / SELECT.
        let gb_csv = if group_cols.is_empty() {
            String::new()
        } else {
            format!(", {}", group_cols.join(", "))
        };
        // `attributes->>$N AS gb_i, ` projections, with the group-key params
        // starting at `first_param`.
        let gb_select = |first_param: u32| -> String {
            query
                .group_by
                .iter()
                .enumerate()
                .map(|(i, key)| {
                    format!("{} AS gb_{i}, ", pg_label_expr(first_param + i as u32, key))
                })
                .collect()
        };
        let series_json = |qualifier: &str| -> String {
            if group_cols.is_empty() {
                "NULL::jsonb".to_string()
            } else {
                let cols: Vec<String> = group_cols
                    .iter()
                    .map(|c| format!("{qualifier}{c}"))
                    .collect();
                format!("jsonb_build_array({})", cols.join(", "))
            }
        };
        // NULL-safe join between `scalars` and `counts_arr`: a group label
        // absent on some series is NULL on both sides.
        let hist_join = {
            let mut conds = vec![
                "s.bucket = c.bucket".to_string(),
                "s.bounds_key = c.bounds_key".to_string(),
                "s.has_sum = c.has_sum".to_string(),
            ];
            for col in &group_cols {
                conds.push(format!("s.{col} IS NOT DISTINCT FROM c.{col}"));
            }
            format!("ON {}", conds.join(" AND "))
        };
        let bind_tail = |mut values: Vec<sea_orm::Value>, row_limit: Option<i64>| {
            values.push(interval.to_string().into());
            for k in &query.group_by {
                values.push(k.clone().into());
            }
            if let Some(row_limit) = row_limit {
                values.push(row_limit.into());
            }
            values
        };

        let mut windows: HistogramWindows = std::collections::HashMap::new();

        // ── DELTA / unspecified: element-wise sum per bucket layout ──
        // Points are only added position by position when they share their
        // bounds; each layout is its own row, merged afterwards. The row
        // limit counts (bucket, group) keys, not rows, so every layout of a
        // returned key is read.
        let (where_sql, where_values, next) = build_metrics_where(query);
        let (interval_param, first_group_param) = (next, next + 1);
        let limit_param = first_group_param + query.group_by.len() as u32;
        let delta_sql = format!(
            "WITH picked AS ( \
                 SELECT time_bucket(${interval_param}::interval, timestamp) AS bucket, \
                     {gb_select}\
                     {BOUNDS_TEXT_SQL} AS bounds_key, \
                     (histogram_sum IS NOT NULL) AS has_sum, \
                     histogram_bucket_counts, histogram_count, histogram_sum, \
                     histogram_min, histogram_max \
                 FROM otel_metrics \
                 WHERE {where_sql} AND {HISTOGRAM_ROW_SQL} \
                   AND COALESCE(temporality, '') <> 'cumulative' \
             ), \
             counts AS ( \
                 SELECT bucket{gb_csv}, bounds_key, has_sum, idx, \
                     sum(v::numeric)::bigint AS cnt \
                 FROM picked, LATERAL jsonb_array_elements_text(histogram_bucket_counts) \
                     WITH ORDINALITY AS e(v, idx) \
                 GROUP BY bucket{gb_csv}, bounds_key, has_sum, idx \
             ), \
             counts_arr AS ( \
                 SELECT bucket{gb_csv}, bounds_key, has_sum, \
                     jsonb_agg(cnt ORDER BY idx) AS hbuckets \
                 FROM counts GROUP BY bucket{gb_csv}, bounds_key, has_sum \
             ), \
             scalars AS ( \
                 SELECT bucket{gb_csv}, bounds_key, has_sum, \
                     sum(histogram_count)::bigint AS hcount, sum(histogram_sum) AS hsum, \
                     min(histogram_min) AS hmin, max(histogram_max) AS hmax, \
                     count(*) FILTER (WHERE histogram_min IS NULL \
                         AND COALESCE(histogram_count, 0) > 0) AS no_min, \
                     count(*) FILTER (WHERE histogram_max IS NULL \
                         AND COALESCE(histogram_count, 0) > 0) AS no_max \
                 FROM picked GROUP BY bucket{gb_csv}, bounds_key, has_sum \
             ) \
             SELECT * FROM ( \
                 SELECT s.bucket AS bucket, {series} AS series_values_json, \
                        s.hcount AS hcount, s.hsum AS hsum, \
                        CASE WHEN s.no_min = 0 THEN s.hmin END AS hmin, \
                        CASE WHEN s.no_max = 0 THEN s.hmax END AS hmax, \
                        s.bounds_key AS bounds_key, s.has_sum AS has_sum, \
                        c.hbuckets AS hbuckets, \
                        dense_rank() OVER (ORDER BY s.bucket, \
                            ({series})::text COLLATE \"C\") AS key_rank \
                 FROM scalars s JOIN counts_arr c {hist_join} \
             ) ranked \
             WHERE key_rank <= ${limit_param} \
             ORDER BY bucket ASC",
            gb_select = gb_select(first_group_param),
            series = series_json("s."),
        );
        let delta_rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &delta_sql,
                bind_tail(where_values, Some(limit)),
            ))
            .await?;
        for row in &delta_rows {
            let Some((bucket, series_values, summary)) = delta_window_row(row) else {
                continue;
            };
            let key = (bucket.timestamp_millis(), series_json_key(&series_values));
            match windows.get_mut(&key) {
                Some((_, _, existing)) => merge_summary(existing, summary),
                None => {
                    windows.insert(key, (bucket, series_values, summary));
                }
            }
        }

        // ── CUMULATIVE: latest snapshot per (bucket, series, pre-start) ──
        let scan_from = query
            .start_time
            .map(|start| lookback_start(start, interval_secs));
        let scan_query = MetricQuery {
            start_time: scan_from,
            ..query.clone()
        };
        let (where_sql, where_values, next) = build_metrics_where(&scan_query);
        let (interval_param, first_group_param) = (next, next + 1);
        // Rows are streamed in (series, bucket) order into the window fold, so
        // memory holds one row and the output windows, however many snapshots
        // the range covers. The bucket arrays are read as text and parsed
        // straight into vectors (no intermediate JSON values).
        // A snapshot taken before the query start is kept apart from the
        // latest one of the same bucket (`pre`), so it can be that bucket's
        // baseline. The start is inlined as an RFC 3339 literal built here.
        let pre_sql = match query.start_time {
            Some(start) => format!(
                "(timestamp < '{}'::timestamptz)",
                start.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
            ),
            None => "false".to_string(),
        };
        let cumulative_sql = format!(
            "SELECT bucket, series, timestamp, start_time, histogram_count, histogram_sum, \
                    bounds_text, histogram_bucket_counts::text AS counts_text, \
                    {series} AS series_values_json \
             FROM ( \
                 SELECT DISTINCT ON (bucket, series, pre) * FROM ( \
                     SELECT time_bucket(${interval_param}::interval, timestamp) AS bucket, \
                         {gb_select}\
                         md5(concat_ws('|', metric_name, COALESCE(deployment_id::text, ''), \
                             service_name, attributes::text, \
                             COALESCE(start_time::text, ''))) AS series, \
                         {pre_sql} AS pre, \
                         start_time, timestamp, histogram_count, histogram_sum, \
                         {BOUNDS_TEXT_SQL} AS bounds_text, histogram_bucket_counts \
                     FROM otel_metrics \
                     WHERE {where_sql} AND {HISTOGRAM_ROW_SQL} \
                       AND temporality = 'cumulative' \
                 ) points \
                 ORDER BY bucket, series, pre, timestamp DESC \
             ) latest \
             ORDER BY series ASC, bucket ASC, timestamp ASC",
            gb_select = gb_select(first_group_param),
            series = series_json(""),
        );
        let start = query.start_time;
        // A snapshot taken before the query start is only a baseline, even
        // when its bucket overlaps the start.
        let mut fold = CumulativeWindows::new(
            start,
            |s: &CumulativeSnapshot<String>| snapshot_in_range(s.timestamp, start),
            usize::try_from(limit).unwrap_or(usize::MAX),
        );
        let mut rows = self
            .db
            .stream(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &cumulative_sql,
                bind_tail(where_values, None),
            ))
            .await?;
        while let Some(row) = rows.try_next().await? {
            let series_values: Option<serde_json::Value> =
                row.try_get("", "series_values_json").ok().flatten();
            let group = series_json_key(&series_values);
            let snapshot = (|| {
                let bounds: String = row.try_get("", "bounds_text").ok()?;
                let counts: String = row.try_get("", "counts_text").ok()?;
                Some(CumulativeSnapshot {
                    series: row.try_get("", "series").ok()?,
                    group,
                    bucket: row.try_get("", "bucket").ok()?,
                    timestamp: row.try_get("", "timestamp").ok()?,
                    start_time: row.try_get("", "start_time").ok().flatten(),
                    count: row
                        .try_get::<Option<i64>>("", "histogram_count")
                        .ok()
                        .flatten()
                        .and_then(|c| u64::try_from(c).ok())
                        .unwrap_or(0),
                    sum: row
                        .try_get::<Option<f64>>("", "histogram_sum")
                        .ok()
                        .flatten(),
                    bounds: serde_json::from_str(&bounds).ok()?,
                    bucket_counts: serde_json::from_str(&counts).ok()?,
                })
            })();
            if let Some(snapshot) = snapshot {
                fold.push(snapshot);
            }
        }
        drop(rows);
        let (cumulative, truncated) = fold.finish();
        if truncated {
            warn!(
                project_id = query.project_id,
                metric_name = ?query.metric_name,
                limit,
                "query_metrics: cumulative histogram windows exceed the row limit; \
                 the latest buckets are omitted (narrow the time range or widen the bucket)"
            );
        }
        for ((bucket, group), summary) in cumulative {
            let key = (bucket.timestamp_millis(), group);
            match windows.get_mut(&key) {
                Some((_, _, existing)) => merge_summary(existing, summary),
                None => {
                    // The group key is the group's JSON array, so its label
                    // values are read back from it rather than kept per group.
                    let series_values = (!key.1.is_empty())
                        .then(|| serde_json::from_str(&key.1).ok())
                        .flatten();
                    windows.insert(key, (bucket, series_values, summary));
                }
            }
        }
        Ok(windows)
    }
}

#[async_trait]
impl OtelStorage for TimescaleDbStorage {
    async fn global_lifetime_summaries_ready(&self) -> StorageResult<bool> {
        Ok(!super::global_traces::trace_summary_rebuild_pending(&self.db).await?)
    }

    async fn global_trace_stream(
        &self,
        query: crate::storage::global_traces::GlobalTraceQuery,
    ) -> StorageResult<crate::storage::global_traces::GlobalTraceStream> {
        super::global_traces::postgres(self.db.clone(), &query).await
    }
    async fn store_metrics(&self, points: Vec<MetricPoint>) -> StorageResult<u64> {
        if !points.iter().any(|r| r.ingest_identity.is_some()) {
            if points.len() <= METRIC_ROWS_PER_STATEMENT {
                return self.batch_insert_metrics(self.db.as_ref(), &points).await;
            }
            // Several statements: one transaction, so the batch is whole.
            let tx = self.db.begin().await?;
            let stored = self.batch_insert_metrics(&tx, &points).await?;
            tx.commit().await?;
            return Ok(stored);
        }
        let tx = self.db.begin().await?;
        let indices = super::receipts::claim(
            &tx,
            "metrics",
            &points
                .iter()
                .map(|r| (r.project_id, r.ingest_identity.as_ref()))
                .collect::<Vec<_>>(),
        )
        .await?;
        let accepted: Vec<_> = indices.into_iter().map(|i| points[i].clone()).collect();
        let stored = self.batch_insert_metrics(&tx, &accepted).await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn store_spans(&self, spans: Vec<SpanRecord>) -> StorageResult<u64> {
        if spans.is_empty() {
            return Ok(0);
        }

        let transaction = self.db.begin().await?;
        let spans = if spans.iter().any(|r| r.ingest_identity.is_some()) {
            let indices = super::receipts::claim(
                &transaction,
                "spans",
                &spans
                    .iter()
                    .map(|r| (r.project_id, r.ingest_identity.as_ref()))
                    .collect::<Vec<_>>(),
            )
            .await?;
            indices.into_iter().map(|i| spans[i].clone()).collect()
        } else {
            spans
        };
        let result = async {
            let stored = self.batch_insert_spans(&transaction, &spans).await?;
            self.upsert_trace_summaries(&transaction, &spans).await?;
            Ok::<_, OtelError>(stored)
        }
        .await;
        match result {
            Ok(stored) => {
                transaction.commit().await?;
                Ok(stored)
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    error!(
                        error = %rollback_error,
                        span_count = spans.len(),
                        "failed to roll back span and summary transaction"
                    );
                }
                Err(error)
            }
        }
    }

    async fn store_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64> {
        if !records.iter().any(|r| r.ingest_identity.is_some()) {
            if records.len() <= LOG_ROWS_PER_STATEMENT {
                return self.batch_insert_logs(self.db.as_ref(), &records).await;
            }
            // Several statements: one transaction, so the batch is whole.
            let tx = self.db.begin().await?;
            let stored = self.batch_insert_logs(&tx, &records).await?;
            tx.commit().await?;
            return Ok(stored);
        }
        let tx = self.db.begin().await?;
        let indices = super::receipts::claim(
            &tx,
            "logs",
            // A retry identity is claimed per project. A record without a
            // project is one the platform observed about a projectless
            // workload; it carries no identity and is always stored.
            &records
                .iter()
                .map(|r| match r.project_id {
                    Some(project_id) => (project_id, r.ingest_identity.as_ref()),
                    None => (0, None),
                })
                .collect::<Vec<_>>(),
        )
        .await?;
        let accepted: Vec<_> = indices.into_iter().map(|i| records[i].clone()).collect();
        let stored = self.batch_insert_logs(&tx, &accepted).await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn archive_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64> {
        let count = records.len() as u64;
        match &self.s3_client {
            Some(archiver) => {
                // Group by project for separate S3 paths
                let (by_project, unowned) = archivable_logs(records);
                let count = count - unowned;
                if unowned > 0 {
                    debug!(
                        records = unowned,
                        "log records of workloads without a project are not archived to S3"
                    );
                }
                for (project_id, project_records) in by_project {
                    if let Err(e) = archiver.upload_ndjson(project_id, &project_records).await {
                        error!(
                            project_id,
                            error = %e,
                            records = project_records.len(),
                            "Failed to archive logs to S3, data will be lost"
                        );
                    }
                }
                Ok(count)
            }
            None => {
                warn!(
                    "S3 archiver not configured, skipping log archival for {} records",
                    count
                );
                Ok(0)
            }
        }
    }

    /// Upsert the `(signal_type, error_class)` group, bumping its count and
    /// refreshing `last_seen` and the sample message.
    ///
    /// A real upsert (rather than an append + read-time aggregate) is the
    /// reason this lives in Postgres: the unique constraint keeps the table
    /// bounded at (signals x classes) rows forever, so it needs no partition,
    /// no TTL and no prune job. Contrast ClickHouse, whose merge-based
    /// deduplication is not read-your-writes consistent and would force an
    /// append-only table plus a `GROUP BY` on every read.
    ///
    /// `sample_message` is deliberately overwritten by the newest occurrence:
    /// when a failure mode is ongoing, the most recent message is the most
    /// useful one to show, and keeping the first would pin the report to a
    /// stale detail.
    async fn record_ingest_error(
        &self,
        signal_type: &str,
        error_class: &str,
        message: &str,
    ) -> StorageResult<()> {
        // Bound the stored sample so one pathological backend error cannot
        // write an unbounded blob into a control table.
        let sample = truncate_sample_message(message);

        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO otel_ingest_errors \
                     (signal_type, error_class, sample_message, count, first_seen, last_seen) \
                 VALUES ($1, $2, $3, 1, NOW(), NOW()) \
                 ON CONFLICT (signal_type, error_class) DO UPDATE SET \
                     count = otel_ingest_errors.count + 1, \
                     last_seen = NOW(), \
                     sample_message = EXCLUDED.sample_message",
                [signal_type.into(), error_class.into(), sample.into()],
            ))
            .await?;

        Ok(())
    }

    async fn recent_ingest_errors(&self, limit: u32) -> StorageResult<Vec<IngestErrorSummary>> {
        let limit = clamp_ingest_error_limit(limit);

        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                // Read-time window instead of a prune job: the table is
                // already bounded by its unique constraint, so the only thing
                // a background sweep would buy is hiding stale groups — which
                // this WHERE clause does directly, without a timer.
                format!(
                    "SELECT signal_type, error_class, sample_message, count, first_seen, last_seen \
                     FROM otel_ingest_errors \
                     WHERE last_seen > NOW() - INTERVAL '{INGEST_ERROR_WINDOW_DAYS} days' \
                     ORDER BY last_seen DESC \
                     LIMIT $1"
                ),
                [i64::from(limit).into()],
            ))
            .await?;

        Ok(rows
            .iter()
            .filter_map(|row| {
                // `count` is BIGINT; read it as i64 and clamp, never as u64 —
                // sea-orm cannot `try_get` an unsigned integer from a Postgres
                // bigint column.
                let count: i64 = row.try_get("", "count").ok()?;
                Some(IngestErrorSummary {
                    signal_type: row.try_get("", "signal_type").ok()?,
                    error_class: row.try_get("", "error_class").ok()?,
                    sample_message: row.try_get("", "sample_message").ok()?,
                    count: count.max(0) as u64,
                    first_seen: row.try_get("", "first_seen").ok()?,
                    last_seen: row.try_get("", "last_seen").ok()?,
                })
            })
            .collect())
    }

    /// Query bucketed metric aggregates — full-fidelity port of the ClickHouse
    /// implementation.
    ///
    /// Two separate SQL queries are issued:
    ///
    /// 1. **Scalar query** — aggregates the `value` column into avg/min/max/count
    ///    plus the requested [`MetricAggregation`], grouped by time bucket and
    ///    optional label keys.  `value IS NOT NULL` filters out histogram rows.
    ///
    /// 2. **Histogram query** — issued only when the metric carries histogram
    ///    data.  Uses TimescaleDB's `last(col, timestamp)` for cumulative series
    ///    (snapshot semantics) and `sum` for delta/unspecified.  Element-wise
    ///    summation of `histogram_bucket_counts` across series is done via a CTE
    ///    that unnests the JSONB array, sums by ordinal position, and re-aggregates
    ///    into a JSONB array.
    ///
    /// Results are matched by `(bucket, series_values_json)` and merged into the
    /// returned [`MetricBucket`] slice.
    async fn query_metrics(&self, query: MetricQuery) -> StorageResult<Vec<MetricBucket>> {
        // ── Validate label keys (group_by + label_filters) ──────────
        for key in query
            .group_by
            .iter()
            .chain(query.label_filters.iter().map(|(k, _)| k))
        {
            validate_label_key(key)?;
        }

        let interval =
            translate_bucket_interval_pg(query.bucket_interval.as_deref().unwrap_or("1 hour"));
        let secs = interval_seconds_pg(&interval);
        let limit = query.limit.unwrap_or(1000).min(10_000);

        // ── Build shared WHERE clause ────────────────────────────────
        //
        // We build two WHERE clauses from the same filters (scalar + histogram
        // queries share project/name/svc/env/time filters, but differ in the
        // scalar query adding `value IS NOT NULL` and the histogram query adding
        // `histogram_bucket_counts IS NOT NULL`).

        let (base_where_sql, base_values, base_param_next) = build_metrics_where(&query);

        // ── Scalar aggregation expression ────────────────────────────
        let agg_expr = match query.aggregation {
            MetricAggregation::Avg => "avg(value)".to_string(),
            MetricAggregation::Sum => "sum(value)".to_string(),
            MetricAggregation::Min => "min(value)".to_string(),
            MetricAggregation::Max => "max(value)".to_string(),
            MetricAggregation::Count => "count(*)::float8".to_string(),
            MetricAggregation::RatePerSec => {
                // Temporality-aware: delta → sum/window, cumulative → (max-min)/window.
                format!(
                    "CASE WHEN bool_or(temporality = 'delta') \
                         THEN sum(value) \
                         ELSE max(value) - min(value) \
                     END / {secs}.0"
                )
            }
            MetricAggregation::Quantile(q) => {
                let qc = q.clamp(0.0, 1.0);
                format!("percentile_cont({qc}) WITHIN GROUP (ORDER BY value)")
            }
        };

        // ── Param layout (positional $N must match the values vector) ──
        //
        // base_values occupy $1..=$(base_param_next-1) (from build_metrics_where,
        // used inside the inner WHERE). Then: interval, then one $N per group_by
        // key (for the `attributes->>$N` projection), then LIMIT.
        let interval_param = base_param_next;
        let first_group_key_param = base_param_next + 1;
        let limit_param = first_group_key_param + query.group_by.len() as u32;

        let group_by_cols: Vec<String> = (0..query.group_by.len())
            .map(|i| format!("gb_{i}"))
            .collect();
        let group_by_extra = if group_by_cols.is_empty() {
            String::new()
        } else {
            format!(", {}", group_by_cols.join(", "))
        };
        // Series key as a JSON array of the grouped label values (outer level,
        // where gb_N are GROUP BY columns).
        let series_json_expr = if group_by_cols.is_empty() {
            "NULL::jsonb AS series_values_json".to_string()
        } else {
            format!(
                "jsonb_build_array({}) AS series_values_json",
                group_by_cols.join(", ")
            )
        };

        // ── Scalar query ─────────────────────────────────────────────
        //
        // Compute `time_bucket()` + project the raw columns in an INNER subquery
        // (no aggregation), then aggregate in the OUTER query — per the codebase
        // rule "never cast time_bucket() in the same level as GROUP BY". The
        // inner projects `value`/`temporality` (consumed by the aggregate exprs)
        // plus one `gb_N` column per group_by key.
        //
        // NOTE: we deliberately do NOT route this read to the `otel_metrics_1min`/
        // `1hr` continuous aggregates. Those rollups are refreshed on a lag and
        // (in this setup) do not return un-materialized recent data, so reading
        // them would silently DROP the most recent buckets from charts. The raw
        // hypertable + the `(project_id, metric_name, service_name, timestamp)`
        // index + chunk pruning keep this correct AND fast.
        let mut inner_parts = vec![
            format!("time_bucket(${interval_param}::interval, timestamp) AS bucket"),
            "value".to_string(),
            "temporality".to_string(),
        ];
        for (i, key) in query.group_by.iter().enumerate() {
            inner_parts.push(format!(
                "{} AS gb_{i}",
                pg_label_expr(first_group_key_param + i as u32, key)
            ));
        }

        let scalar_where =
            format!("{base_where_sql} AND value IS NOT NULL AND NOT {HISTOGRAM_ROW_SQL}");
        let inner_select = format!(
            "SELECT {} FROM otel_metrics WHERE {scalar_where}",
            inner_parts.join(", ")
        );

        // Groups are ordered by the bytes of their JSON text, like the
        // histogram readers and the final truncation, so every step keeps
        // the same (bucket, group) keys under the row limit.
        let group_order = if query.group_by.is_empty() {
            String::new()
        } else {
            let cols: Vec<String> = (0..query.group_by.len())
                .map(|i| format!("gb_{i}"))
                .collect();
            format!(
                ", (jsonb_build_array({}))::text COLLATE \"C\" ASC",
                cols.join(", ")
            )
        };
        let scalar_sql = format!(
            "SELECT bucket, avg(value) AS avg_value, min(value) AS min_value, \
                    max(value) AS max_value, count(*) AS count, {agg_expr} AS agg_value, \
                    {series_json_expr} \
             FROM ({inner_select}) _inner \
             GROUP BY bucket{group_by_extra} \
             ORDER BY bucket ASC{group_order} \
             LIMIT ${limit_param}"
        );

        // Bind in $ order: base_values, interval, group keys, LIMIT.
        let mut scalar_values: Vec<sea_orm::Value> = base_values.clone();
        scalar_values.push(interval.clone().into());
        for k in &query.group_by {
            scalar_values.push(k.clone().into());
        }
        scalar_values.push((limit as i64).into());

        let scalar_results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &scalar_sql,
                scalar_values,
            ))
            .await?;

        // Parse scalar rows.
        let scalar_rows: Vec<MetricBucketRow> = scalar_results
            .iter()
            .filter_map(|row| {
                Some(MetricBucketRow {
                    bucket: row.try_get("", "bucket").ok()?,
                    avg_value: row.try_get("", "avg_value").ok()?,
                    min_value: row.try_get("", "min_value").ok()?,
                    max_value: row.try_get("", "max_value").ok()?,
                    count: row.try_get("", "count").ok()?,
                    agg_value: row.try_get("", "agg_value").ok()?,
                    series_values_json: row.try_get("", "series_values_json").ok().flatten(),
                })
            })
            .collect();

        // ── Histogram windows ────────────────────────────────────────
        //
        // Histogram points are excluded from the scalar query above (their
        // `value` is the mean since the series started, which no aggregation
        // should read). Every histogram (bucket, group) is built from the
        // observations made in that bucket instead. When that read fails, the
        // scalar rows already read are still returned (and the failure
        // logged), so a gauge query never fails on the histogram path; with
        // nothing to return, the error is reported.
        let hist_map = match self
            .histogram_windows(
                &query,
                &interval,
                secs,
                i64::try_from(limit).unwrap_or(i64::MAX),
            )
            .await
        {
            Ok(windows) => windows,
            Err(error) if !scalar_rows.is_empty() => {
                warn!(
                    project_id = query.project_id,
                    metric_name = ?query.metric_name,
                    error = %error,
                    "query_metrics: histogram windows could not be read; \
                     returning the scalar series only"
                );
                HistogramWindows::new()
            }
            Err(error) => return Err(error),
        };

        // ── Assemble MetricBucket results ────────────────────────────
        let group_keys = query.group_by.clone();
        let agg = query.aggregation;

        // Reconstruct the (key, value) series pairs from the stored JSON array.
        let derive_series_key =
            |series_json: &Option<serde_json::Value>| -> Option<Vec<(String, String)>> {
                if group_keys.is_empty() {
                    return None;
                }
                let values = series_json
                    .as_ref()
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .map(|v| {
                                v.as_str()
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| v.to_string())
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Some(group_keys.iter().cloned().zip(values).collect())
            };

        // Each result carries its group key, so the row limit keeps the same
        // (bucket, group) keys the histogram readers selected: both order
        // groups by this key's bytes. Scalar rows never include histogram
        // points, so a scalar row and a histogram window with the same key
        // (a query over several metrics) are different data and both are
        // returned, scalar first.
        let mut buckets: Vec<(String, MetricBucket)> = Vec::new();
        for r in scalar_rows {
            let key = (
                r.bucket.timestamp_millis(),
                series_json_key(&r.series_values_json),
            );
            let agg_value = r.agg_value;
            let quantiles = match agg.quantile() {
                Some(qq) => vec![(qq, agg_value)],
                None => Vec::new(),
            };
            buckets.push((
                key.1,
                MetricBucket {
                    bucket: r.bucket,
                    avg_value: r.avg_value,
                    min_value: r.min_value,
                    max_value: r.max_value,
                    count: r.count,
                    value: agg_value,
                    quantiles,
                    histogram_summary: None,
                    series_key: derive_series_key(&r.series_values_json),
                },
            ));
        }
        for ((_, group), (bucket, series_json, summary)) in hist_map {
            buckets.push((
                group,
                histogram_bucket(bucket, derive_series_key(&series_json), summary, agg),
            ));
        }

        buckets.sort_by(|(ga, a), (gb, b)| a.bucket.cmp(&b.bucket).then_with(|| ga.cmp(gb)));
        truncate_to_keys(&mut buckets, usize::try_from(limit).unwrap_or(usize::MAX));

        Ok(buckets.into_iter().map(|(_, b)| b).collect())
    }

    async fn list_metric_names(&self, project_id: i32) -> StorageResult<Vec<String>> {
        let sql = "SELECT DISTINCT metric_name FROM otel_metrics WHERE project_id = $1 ORDER BY metric_name";
        let rows = MetricNameRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            vec![project_id.into()],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(rows.into_iter().map(|r| r.metric_name).collect())
    }

    async fn list_metric_label_keys(
        &self,
        project_id: i32,
        metric_name: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> StorageResult<Vec<String>> {
        // Sample the most-recent matching rows (subquery LIMIT) so the
        // distinct-keys scan is bounded no matter how much history the metric
        // has — TimescaleDB chunk exclusion + a per-chunk index make
        // `ORDER BY timestamp DESC LIMIT N` over (project_id, metric_name) cheap.
        // LATERAL jsonb_object_keys unnests each sampled row's attribute keys.
        let sql = "SELECT DISTINCT key AS label_key FROM ( \
                     SELECT attributes FROM otel_metrics \
                     WHERE project_id = $1 AND metric_name = $2 \
                       AND timestamp >= $3 AND timestamp <= $4 \
                       AND attributes IS NOT NULL AND attributes <> '{}'::jsonb \
                     ORDER BY timestamp DESC LIMIT 2000 \
                   ) sub, LATERAL jsonb_object_keys(sub.attributes) AS key \
                   ORDER BY label_key";
        let rows = LabelKeyRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            vec![
                project_id.into(),
                metric_name.into(),
                start_time.into(),
                end_time.into(),
            ],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(rows.into_iter().map(|r| r.label_key).collect())
    }

    async fn list_metric_label_values(
        &self,
        project_id: i32,
        metric_name: &str,
        label_key: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> StorageResult<Vec<String>> {
        // `attributes ->> $3` extracts the value for the chosen key (NULL when
        // absent). Same bounded recent-sample strategy, then dedup and cap the
        // value list so a high-cardinality label can't return unbounded rows.
        let sql = "SELECT DISTINCT label_value FROM ( \
                     SELECT attributes ->> $3 AS label_value, timestamp \
                     FROM otel_metrics \
                     WHERE project_id = $1 AND metric_name = $2 \
                       AND timestamp >= $4 AND timestamp <= $5 \
                       AND attributes ->> $3 IS NOT NULL \
                     ORDER BY timestamp DESC LIMIT 5000 \
                   ) sub \
                   ORDER BY label_value LIMIT 500";
        let rows = LabelValueRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            vec![
                project_id.into(),
                metric_name.into(),
                label_key.into(),
                start_time.into(),
                end_time.into(),
            ],
        ))
        .all(self.db.as_ref())
        .await?;
        Ok(rows.into_iter().map(|r| r.label_value).collect())
    }

    async fn query_spans(&self, query: TraceQuery) -> StorageResult<Vec<SpanRecord>> {
        let limit = query.limit.unwrap_or(100).min(1000);
        let offset = query.offset.unwrap_or(0);

        let mut where_clauses = vec!["project_id = $1".to_string()];
        let mut values: Vec<sea_orm::Value> = vec![query.project_id.into()];
        let mut param_idx = 2u32;

        if let Some(ref tid) = query.trace_id {
            where_clauses.push(format!("trace_id = ${}", param_idx));
            values.push(tid.clone().into());
            param_idx += 1;
        }
        if let Some(ref svc) = query.service_name {
            where_clauses.push(format!("service_name = ${}", param_idx));
            values.push(svc.clone().into());
            param_idx += 1;
        }
        if let Some(status) = query.status {
            where_clauses.push(format!("status_code = ${}", param_idx));
            values.push(status.to_string().into());
            param_idx += 1;
        }
        if let Some(min_dur) = query.min_duration_ms {
            where_clauses.push(format!("duration_ms >= ${}", param_idx));
            values.push(min_dur.into());
            param_idx += 1;
        }
        if let Some(start) = query.start_time {
            where_clauses.push(format!("start_time >= ${}", param_idx));
            values.push(start.into());
            param_idx += 1;
        }
        if let Some(end) = query.end_time {
            where_clauses.push(format!("start_time <= ${}", param_idx));
            values.push(end.into());
            param_idx += 1;
        }
        if let Some(deployment_id) = query.deployment_id {
            where_clauses.push(format!("deployment_id = ${}", param_idx));
            values.push(deployment_id.into());
            param_idx += 1;
        }
        if let Some(environment_id) = query.environment_id {
            // Qualified: unqualified, project_id resolves to environments.project_id.
            where_clauses.push(environment_filter_sql("otel_spans.", param_idx));
            values.push(environment_id.into());
            param_idx += 1;
        }
        if let Some(ref attrs) = query.attributes {
            // Load the facet cache once for this query (lock-free ArcSwap
            // read), same pattern as ClickHouseOtelStorage::query_spans.
            let facet_snapshot = self
                .facet_cache
                .as_ref()
                .map(|c| c.load_full())
                .unwrap_or_else(|| std::sync::Arc::new(std::collections::HashMap::new()));

            for (key, value) in attrs {
                if let Some(&slot) = facet_snapshot.get(key.as_str()) {
                    // Faceted key: use the pre-populated slot column + its
                    // B-tree index (full index speed on uncompressed chunks;
                    // see storage::timescaledb module docs for the
                    // compressed-chunk caveat).
                    let column = crate::services::facet_service::facet_column_name(slot);
                    where_clauses.push(format!("{column} = ${param_idx}"));
                    values.push(value.clone().into());
                    param_idx += 1;
                } else {
                    // Unfaceted key: fall back to JSON extraction.
                    where_clauses.push(format!(
                        "attributes->>${}::text = ${}",
                        param_idx,
                        param_idx + 1
                    ));
                    values.push(key.clone().into());
                    values.push(value.clone().into());
                    param_idx += 2;
                }
            }
        }
        if let Some(ref wanted) = query.attribute_path {
            let facet_slot = self
                .facet_cache
                .as_ref()
                .and_then(|c| c.load().get(wanted.key.as_str()).copied());
            let column = match facet_slot {
                Some(slot) => crate::services::facet_service::facet_column_name(slot),
                None => {
                    values.push(wanted.key.clone().into());
                    param_idx += 1;
                    format!("(attributes->>${}::text)", param_idx - 1)
                }
            };
            let [query_prefix, fragment_prefix] = wanted.suffixed();
            where_clauses.push(format!(
                "({column} = ${} OR starts_with({column}, ${}) OR starts_with({column}, ${}))",
                param_idx,
                param_idx + 1,
                param_idx + 2
            ));
            values.push(wanted.path.clone().into());
            values.push(query_prefix.into());
            values.push(fragment_prefix.into());
            param_idx += 3;
        }
        if let Some(ref pattern) = query.name_pattern {
            where_clauses.push(format!("name ILIKE ${}", param_idx));
            values.push(format!("%{}%", escape_like(pattern)).into());
            param_idx += 1;
        }
        if query.root_only {
            // Root spans are stored with a NULL parent (see otel decode);
            // backed by the partial index idx_otel_spans_root_project_start.
            where_clauses.push("parent_span_id IS NULL".to_string());
        }

        let where_sql = where_clauses.join(" AND ");

        let sql = format!(
            r#"
            SELECT project_id, deployment_id, service_name, service_version,
                   deployment_environment, trace_id, span_id, parent_span_id,
                   name, kind, start_time, end_time, duration_ms,
                   status_code, status_message, attributes, events
            FROM otel_spans
            WHERE {where_sql}
            ORDER BY start_time DESC
            LIMIT ${param_idx} OFFSET ${next_param}
            "#,
            next_param = param_idx + 1
        );
        values.push((limit as i64).into());
        values.push((offset as i64).into());

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        let spans = results
            .iter()
            .filter_map(|row| parse_span_row(row).ok())
            .collect();

        Ok(spans)
    }

    /// List traces for the UI. Reads the pre-aggregated `otel_trace_summaries`
    /// table (one indexed row per trace) so duration/start sorts are index
    /// scans instead of a sort-after-aggregate over the spans hypertable —
    /// the scaling wall at millions of traces.
    ///
    /// Falls back to the span-aggregation path only for queries carrying a
    /// span-level filter the summary table can't satisfy (`attributes` or
    /// `name_pattern`); see `query_trace_summaries_from_spans`.
    async fn query_trace_summaries(&self, query: TraceQuery) -> StorageResult<Vec<TraceSummary>> {
        if needs_span_level_filter(&query) || self.trace_summary_rebuild_pending().await? {
            return self.query_trace_summaries_from_spans(query).await;
        }
        self.query_trace_summaries_from_table(query).await
    }

    /// Count traces matching the query, for pagination. Mirrors the dispatch in
    /// `query_trace_summaries` so the count matches the listed rows exactly.
    async fn count_traces(&self, query: TraceQuery) -> StorageResult<u64> {
        if needs_span_level_filter(&query) || self.trace_summary_rebuild_pending().await? {
            return self.count_traces_from_spans(query).await;
        }
        self.count_traces_from_table(query).await
    }

    /// Whether `project_id` has ever received at least one span. See the
    /// ClickHouse implementation's doc comment for why this stays a plain
    /// existence probe rather than `count_traces(..) > 0`: the caller (the
    /// project-setup checklist) only needs yes/no, and `otel_trace_summaries`
    /// is indexed on `project_id`, so `EXISTS (... LIMIT 1)` is an index
    /// lookup regardless of how many traces the project has accumulated.
    async fn has_traces(&self, project_id: i32) -> StorageResult<bool> {
        let table = if self.trace_summary_rebuild_pending().await? {
            "otel_spans"
        } else {
            "otel_trace_summaries"
        };
        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE project_id = $1 LIMIT 1) AS has_traces"),
                vec![project_id.into()],
            ))
            .await?;

        if let Some(row) = result {
            Ok(row.try_get("", "has_traces").unwrap_or(false))
        } else {
            Ok(false)
        }
    }

    async fn get_trace(&self, project_id: i32, trace_id: &str) -> StorageResult<Vec<SpanRecord>> {
        self.read_trace(project_id, trace_id, None).await
    }

    async fn get_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
        max_spans: usize,
    ) -> StorageResult<Vec<SpanRecord>> {
        self.read_trace(project_id, trace_id, Some(max_spans)).await
    }

    async fn query_span_stats(&self, query: SpanStatsQuery) -> StorageResult<Vec<SpanStats>> {
        let (where_sql, mut values, param_idx) = build_span_stats_filters(&query);
        let limit = query.effective_limit();
        let offset = query.effective_offset();

        // sort_by/sort_order come from fixed enums, never user strings, so
        // interpolating them into SQL is injection-safe. The tie-breaker keeps
        // pagination deterministic when two operations score identically.
        let order_dir = query.sort_order.as_sql();
        let order_expr = span_stats_order_expr(query.sort_by);

        // `min_count` is bound rather than interpolated even though it is a
        // u64, so a future change to its type can't become an injection.
        let min_count_param = param_idx;
        let limit_param = param_idx + 1;
        let offset_param = param_idx + 2;
        let apdex_param = param_idx + 3;
        values.push((query.min_count as i64).into());
        values.push((limit as i64).into());
        values.push((offset as i64).into());
        values.push(query.apdex_threshold_ms.unwrap_or(0.0).into());

        // The percentiles use `percentile_cont`, which is exact rather than
        // approximate: the window is bounded and the result is grouped, so the
        // set being sorted per group stays small enough that exactness is
        // cheaper than explaining an approximation's error bars to an operator
        // staring at a latency number.
        let sql = format!(
            r#"
            SELECT
                s.project_id,
                s.service_name,
                s.name AS span_name,
                (array_agg(s.kind ORDER BY s.start_time DESC))[1] AS kind,
                COUNT(*)::bigint AS span_count,
                COUNT(*) FILTER (WHERE s.status_code = 'ERROR')::bigint AS error_count,
                SUM(s.duration_ms)::double precision AS total_duration_ms,
                MIN(s.duration_ms)::double precision AS min_duration_ms,
                MAX(s.duration_ms)::double precision AS max_duration_ms,
                AVG(s.duration_ms)::double precision AS avg_duration_ms,
                COALESCE(STDDEV_SAMP(s.duration_ms), 0)::double precision AS stddev_duration_ms,
                percentile_cont(0.50) WITHIN GROUP (ORDER BY s.duration_ms)::double precision AS p50_duration_ms,
                percentile_cont(0.95) WITHIN GROUP (ORDER BY s.duration_ms)::double precision AS p95_duration_ms,
                percentile_cont(0.99) WITHIN GROUP (ORDER BY s.duration_ms)::double precision AS p99_duration_ms,
                MAX(s.start_time) AS last_seen,
                -- Apdex counts, in the same pass (ADR 111, D2).
                COUNT(*) FILTER (WHERE s.duration_ms <= ${apdex_param})::bigint AS satisfied_count,
                COUNT(*) FILTER (WHERE s.duration_ms > ${apdex_param}
                    AND s.duration_ms <= ${apdex_param} * 4)::bigint AS tolerating_count
            FROM otel_spans s
            WHERE {where_sql}
            GROUP BY s.project_id, s.service_name, s.name
            HAVING COUNT(*) >= ${min_count_param}
            ORDER BY {order_expr} {order_dir} NULLS LAST, s.project_id, s.service_name, s.name
            LIMIT ${limit_param} OFFSET ${offset_param}
            "#
        );

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        Ok(results
            .iter()
            .filter_map(|row| parse_span_stats_row(row, query.apdex_threshold_ms))
            .collect())
    }

    async fn count_span_stats(&self, query: SpanStatsQuery) -> StorageResult<u64> {
        let (where_sql, mut values, param_idx) = build_span_stats_filters(&query);
        values.push((query.min_count as i64).into());

        // Counting groups needs the grouping to actually happen, so the inner
        // query mirrors the list query's GROUP BY/HAVING exactly. It selects a
        // constant rather than the aggregates: the row count is identical and
        // the percentile sorts are skipped entirely.
        let sql = format!(
            r#"
            SELECT COUNT(*)::bigint AS cnt FROM (
                SELECT 1
                FROM otel_spans s
                WHERE {where_sql}
                GROUP BY s.project_id, s.service_name, s.name
                HAVING COUNT(*) >= ${param_idx}
            ) grouped
            "#
        );

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        Ok(result
            .and_then(|row| row.try_get::<i64>("", "cnt").ok())
            .unwrap_or(0)
            .max(0) as u64)
    }

    async fn query_genai_trace_summaries(
        &self,
        query: TraceQuery,
    ) -> StorageResult<Vec<GenAiTraceSummary>> {
        let limit = query.limit.unwrap_or(50).min(100);
        let offset = query.offset.unwrap_or(0);

        // Base filter: must have gen_ai.system or gen_ai.provider.name (deprecated → current)
        let mut where_clauses = vec![
            "s.project_id = $1".to_string(),
            "(s.attributes ? 'gen_ai.system' OR s.attributes ? 'gen_ai.provider.name')".to_string(),
        ];
        let mut values: Vec<sea_orm::Value> = vec![query.project_id.into()];
        let mut param_idx = 2u32;

        if let Some(ref svc) = query.service_name {
            where_clauses.push(format!("s.service_name = ${}", param_idx));
            values.push(svc.clone().into());
            param_idx += 1;
        }
        if let Some(start) = query.start_time {
            where_clauses.push(format!("s.start_time >= ${}", param_idx));
            values.push(start.into());
            param_idx += 1;
        }
        if let Some(end) = query.end_time {
            where_clauses.push(format!("s.start_time <= ${}", param_idx));
            values.push(end.into());
            param_idx += 1;
        }
        if let Some(ref attrs) = query.attributes {
            for (key, value) in attrs {
                // Handle deprecated attribute names with COALESCE
                match key.as_str() {
                    "gen_ai.system" => {
                        where_clauses.push(format!(
                            "COALESCE(s.attributes->>'gen_ai.provider.name', s.attributes->>'gen_ai.system') = ${}",
                            param_idx
                        ));
                        values.push(value.clone().into());
                        param_idx += 1;
                    }
                    "gen_ai.usage.input_tokens" => {
                        where_clauses.push(format!(
                            "COALESCE(s.attributes->>'gen_ai.usage.input_tokens', s.attributes->>'gen_ai.usage.prompt_tokens') = ${}",
                            param_idx
                        ));
                        values.push(value.clone().into());
                        param_idx += 1;
                    }
                    _ => {
                        where_clauses.push(format!(
                            "s.attributes->>${}::text = ${}",
                            param_idx,
                            param_idx + 1
                        ));
                        values.push(key.clone().into());
                        values.push(value.clone().into());
                        param_idx += 2;
                    }
                }
            }
        }

        let where_sql = where_clauses.join(" AND ");

        let sql = format!(
            r#"
            SELECT
                s.trace_id,
                (array_agg(s.name ORDER BY
                    CASE WHEN s.parent_span_id IS NULL THEN 0 ELSE 1 END,
                    s.duration_ms DESC
                ))[1] AS root_span_name,
                (array_agg(s.service_name ORDER BY
                    CASE WHEN s.parent_span_id IS NULL THEN 0 ELSE 1 END,
                    s.duration_ms DESC
                ))[1] AS service_name,
                (array_agg(
                    COALESCE(s.attributes->>'gen_ai.provider.name', s.attributes->>'gen_ai.system')
                    ORDER BY s.start_time ASC)
                    FILTER (WHERE COALESCE(s.attributes->>'gen_ai.provider.name', s.attributes->>'gen_ai.system') IS NOT NULL)
                )[1] AS gen_ai_system,
                (array_agg(s.attributes->>'gen_ai.request.model' ORDER BY s.start_time ASC)
                    FILTER (WHERE s.attributes->>'gen_ai.request.model' IS NOT NULL)
                )[1] AS gen_ai_model,
                (array_agg(s.attributes->>'gen_ai.operation.name' ORDER BY s.start_time ASC)
                    FILTER (WHERE s.attributes->>'gen_ai.operation.name' IS NOT NULL)
                )[1] AS gen_ai_operation,
                MIN(s.start_time) AS start_time,
                MAX(s.duration_ms) AS duration_ms,
                COUNT(*)::bigint AS span_count,
                COUNT(*) FILTER (WHERE s.status_code = 'ERROR')::bigint AS error_count,
                (SUM(COALESCE(
                    (s.attributes->>'gen_ai.usage.input_tokens')::bigint,
                    (s.attributes->>'gen_ai.usage.prompt_tokens')::bigint
                )) FILTER (WHERE COALESCE(
                    s.attributes->>'gen_ai.usage.input_tokens',
                    s.attributes->>'gen_ai.usage.prompt_tokens'
                ) IS NOT NULL))::bigint AS total_input_tokens,
                (SUM(COALESCE(
                    (s.attributes->>'gen_ai.usage.output_tokens')::bigint,
                    (s.attributes->>'gen_ai.usage.completion_tokens')::bigint
                )) FILTER (WHERE COALESCE(
                    s.attributes->>'gen_ai.usage.output_tokens',
                    s.attributes->>'gen_ai.usage.completion_tokens'
                ) IS NOT NULL))::bigint AS total_output_tokens,
                (SUM((s.attributes->>'gen_ai.usage.cache_creation.input_tokens')::bigint)
                    FILTER (WHERE s.attributes->>'gen_ai.usage.cache_creation.input_tokens' IS NOT NULL))::bigint
                    AS total_cache_creation_input_tokens,
                (SUM((s.attributes->>'gen_ai.usage.cache_read.input_tokens')::bigint)
                    FILTER (WHERE s.attributes->>'gen_ai.usage.cache_read.input_tokens' IS NOT NULL))::bigint
                    AS total_cache_read_input_tokens
            FROM otel_spans s
            WHERE {where_sql}
            GROUP BY s.trace_id
            ORDER BY MIN(s.start_time) DESC
            LIMIT ${param_idx} OFFSET ${next_param}
            "#,
            next_param = param_idx + 1
        );
        values.push((limit as i64).into());
        values.push((offset as i64).into());

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        let summaries = results
            .iter()
            .filter_map(|row| {
                Some(GenAiTraceSummary {
                    trace_id: row.try_get("", "trace_id").ok()?,
                    root_span_name: row.try_get("", "root_span_name").ok()?,
                    service_name: row.try_get("", "service_name").ok()?,
                    gen_ai_system: row.try_get("", "gen_ai_system").ok().flatten(),
                    gen_ai_model: row.try_get("", "gen_ai_model").ok().flatten(),
                    gen_ai_operation: row.try_get("", "gen_ai_operation").ok().flatten(),
                    start_time: row.try_get("", "start_time").ok()?,
                    duration_ms: row.try_get("", "duration_ms").ok()?,
                    span_count: row.try_get("", "span_count").ok()?,
                    error_count: row.try_get("", "error_count").ok()?,
                    total_input_tokens: row.try_get("", "total_input_tokens").ok().flatten(),
                    total_output_tokens: row.try_get("", "total_output_tokens").ok().flatten(),
                    total_cache_creation_input_tokens: row
                        .try_get("", "total_cache_creation_input_tokens")
                        .ok()
                        .flatten(),
                    total_cache_read_input_tokens: row
                        .try_get("", "total_cache_read_input_tokens")
                        .ok()
                        .flatten(),
                })
            })
            .collect();

        Ok(summaries)
    }

    async fn get_genai_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiSpanDetail>> {
        // Fetch ALL spans in the trace — not just those with gen_ai.system/provider.name.
        // This ensures child spans (HTTP, DB, tool execution) that are part of the
        // GenAI trace tree are included, giving a complete trace view.
        // The trace is already known to be a GenAI trace (discovered by query_genai_trace_summaries).
        let sql = r#"
            SELECT span_id, parent_span_id, name, kind, start_time, duration_ms,
                   status_code, attributes
            FROM otel_spans
            WHERE project_id = $1 AND trace_id = $2
            ORDER BY start_time ASC
        "#;

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![project_id.into(), trace_id.to_string().into()],
            ))
            .await?;

        let spans = results
            .iter()
            .filter_map(|row| {
                let attributes: serde_json::Value = row.try_get("", "attributes").ok()?;
                let attrs: std::collections::BTreeMap<String, String> = attributes
                    .as_object()
                    .map(|obj| {
                        obj.iter()
                            .map(|(k, v)| {
                                (k.clone(), v.as_str().unwrap_or(&v.to_string()).to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let kind_str: String = row.try_get("", "kind").ok()?;
                let kind = parse_span_kind(&kind_str);

                let status_str: String = row.try_get("", "status_code").ok()?;
                let status_code = match status_str.as_str() {
                    "OK" => SpanStatusCode::Ok,
                    "ERROR" => SpanStatusCode::Error,
                    _ => SpanStatusCode::Unset,
                };

                Some(GenAiSpanDetail::from_span_attrs(
                    row.try_get("", "span_id").ok()?,
                    row.try_get("", "parent_span_id").ok().flatten(),
                    row.try_get("", "name").ok()?,
                    kind,
                    row.try_get("", "start_time").ok()?,
                    row.try_get("", "duration_ms").ok()?,
                    status_code,
                    attrs,
                ))
            })
            .collect();

        Ok(spans)
    }

    async fn get_genai_trace_events(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiEvent>> {
        // Query span events from spans in this trace that have gen_ai-related events.
        // Events are stored as JSONB arrays in the otel_spans table.
        let sql = r#"
            SELECT span_id, events
            FROM otel_spans
            WHERE project_id = $1 AND trace_id = $2
              AND jsonb_array_length(COALESCE(events, '[]'::jsonb)) > 0
            ORDER BY start_time ASC
        "#;

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![project_id.into(), trace_id.to_string().into()],
            ))
            .await?;

        let mut events = Vec::new();
        for row in &results {
            let span_id: String = match row.try_get("", "span_id") {
                Ok(v) => v,
                Err(_) => continue,
            };
            let events_json: serde_json::Value = match row.try_get("", "events") {
                Ok(v) => v,
                Err(_) => continue,
            };

            if let Some(event_array) = events_json.as_array() {
                for event in event_array {
                    let event_name = event
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();

                    // Only include gen_ai-related events
                    if !event_name.starts_with("gen_ai.") {
                        continue;
                    }

                    let raw_ts = event.get("timestamp").and_then(|v| v.as_str());
                    let timestamp_ns = raw_ts
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&chrono::Utc))
                        .unwrap_or_else(|| {
                            if raw_ts.is_some() {
                                warn!(
                                    span_id = %span_id,
                                    raw_timestamp = raw_ts,
                                    "get_genai_trace_events: unparsable span event timestamp; \
                                     substituting Unix epoch"
                                );
                            }
                            chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0)
                                .unwrap_or_default()
                        });

                    let attrs: std::collections::BTreeMap<String, String> = event
                        .get("attributes")
                        .and_then(|v| v.as_object())
                        .map(|obj| {
                            obj.iter()
                                .map(|(k, v)| {
                                    (k.clone(), v.as_str().unwrap_or(&v.to_string()).to_string())
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    events.push(GenAiEvent {
                        span_id: span_id.clone(),
                        trace_id: trace_id.to_string(),
                        event_name: event_name.to_string(),
                        timestamp: timestamp_ns,
                        attributes: attrs,
                    });
                }
            }
        }

        Ok(events)
    }

    async fn count_genai_traces(&self, query: TraceQuery) -> StorageResult<u64> {
        let mut where_clauses = vec![
            "project_id = $1".to_string(),
            "(attributes ? 'gen_ai.system' OR attributes ? 'gen_ai.provider.name')".to_string(),
        ];
        let mut values: Vec<sea_orm::Value> = vec![query.project_id.into()];
        let mut param_idx = 2u32;

        if let Some(ref svc) = query.service_name {
            where_clauses.push(format!("service_name = ${}", param_idx));
            values.push(svc.clone().into());
            param_idx += 1;
        }
        if let Some(start) = query.start_time {
            where_clauses.push(format!("start_time >= ${}", param_idx));
            values.push(start.into());
            param_idx += 1;
        }
        if let Some(end) = query.end_time {
            where_clauses.push(format!("start_time <= ${}", param_idx));
            values.push(end.into());
            param_idx += 1;
        }
        if let Some(ref attrs) = query.attributes {
            for (key, value) in attrs {
                match key.as_str() {
                    "gen_ai.system" => {
                        where_clauses.push(format!(
                            "COALESCE(attributes->>'gen_ai.provider.name', attributes->>'gen_ai.system') = ${}",
                            param_idx
                        ));
                        values.push(value.clone().into());
                        param_idx += 1;
                    }
                    _ => {
                        where_clauses.push(format!(
                            "attributes->>${}::text = ${}",
                            param_idx,
                            param_idx + 1
                        ));
                        values.push(key.clone().into());
                        values.push(value.clone().into());
                        param_idx += 2;
                    }
                }
            }
        }
        let _ = param_idx;

        let where_sql = where_clauses.join(" AND ");
        let sql = format!(
            "SELECT COUNT(DISTINCT trace_id)::bigint AS cnt FROM otel_spans WHERE {where_sql}"
        );

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        if let Some(row) = result {
            let cnt: i64 = row.try_get("", "cnt").unwrap_or(0);
            Ok(cnt as u64)
        } else {
            Ok(0)
        }
    }

    async fn query_logs(&self, query: LogQuery) -> StorageResult<Vec<LogRecord>> {
        let limit = query.limit.unwrap_or(100).min(1000);
        let offset = query.offset.unwrap_or(0);

        let (where_sql, mut values, param_idx) = log_filter(&query)?;

        let sql = format!(
            r#"
            SELECT project_id, deployment_id, service_name, service_version,
                   deployment_environment, timestamp, observed_timestamp,
                   severity, severity_text, body, trace_id, span_id, attributes, attribute_types,
                   workload_kind, workload_id
            FROM otel_log_events
            WHERE {where_sql}
            ORDER BY timestamp DESC,
                temps_log_numeric(attributes->>'temps.sentry.timestamp') DESC NULLS LAST,
                temps_log_numeric(attributes->>'sentry.timestamp.sequence') DESC NULLS LAST,
                id DESC
            LIMIT ${param_idx} OFFSET ${next_param}
            "#,
            next_param = param_idx + 1
        );
        values.push((limit as i64).into());
        values.push((offset as i64).into());

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        let records = results
            .iter()
            .filter_map(|row| parse_log_row(row).ok())
            .collect();

        Ok(records)
    }

    async fn count_logs(&self, query: LogQuery) -> StorageResult<u64> {
        let (where_sql, values, _) = log_filter(&query)?;
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("SELECT count(*) AS n FROM otel_log_events WHERE {where_sql}"),
                values,
            ))
            .await?;
        let count: i64 = match row {
            Some(row) => row.try_get("", "n")?,
            None => 0,
        };
        Ok(u64::try_from(count).unwrap_or(0))
    }

    async fn log_destinations(
        &self,
        query: LogDestinationQuery,
    ) -> StorageResult<Vec<LogDestination>> {
        // A busy workload has many records behind few destinations: the
        // read is bounded in time here and in rows by the limit.
        let tx = self.db.begin().await?;
        tx.execute_unprepared(&format!(
            "SET LOCAL statement_timeout = '{LOG_DESTINATIONS_TIMEOUT_SECS}s'"
        ))
        .await?;
        let rows = tx
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                // One record can stand for several connections in a row. An
                // address written as IPv4 inside IPv6 is the IPv4 one, and an
                // address asked for by itself is no host: spellings of one
                // destination are one row, before the most used are picked.
                "SELECT host, port, address, sum(connections)::bigint AS connections, \
                        min(timestamp) AS first_seen, max(timestamp) AS last_seen \
                 FROM (SELECT CASE WHEN attributes->>'server.address' \
                                        !~ '^([0-9]+([.][0-9]+){3}|.*:.*)$' \
                                   THEN attributes->>'server.address' END AS host, \
                              attributes->>'server.port' AS port, \
                              regexp_replace(attributes->>'network.peer.address', \
                                  '^::ffff:([0-9]+([.][0-9]+){3})$', '\\1') AS address, \
                              CASE WHEN attributes->>'temps.egress.count' ~ '^[1-9][0-9]{0,9}$' \
                                   THEN (attributes->>'temps.egress.count')::bigint \
                                   ELSE 1 END AS connections, \
                              timestamp \
                       FROM otel_log_events \
                       WHERE workload_kind = $1 AND workload_id = $2 AND timestamp >= $3 \
                         AND attributes->>'temps.egress.outcome' = 'allowed' \
                         AND attributes->>'temps.egress.kind' IS DISTINCT FROM 'relay') c \
                 GROUP BY host, port, address \
                 ORDER BY 4 DESC, host, port, address \
                 LIMIT $4",
                [
                    query.workload.kind.as_str().into(),
                    query.workload.id.into(),
                    query.start_time.into(),
                    i64::from(query.limit).into(),
                ],
            ))
            .await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| {
                Ok(LogDestination {
                    host: row.try_get("", "host")?,
                    port: row.try_get("", "port")?,
                    address: row.try_get("", "address")?,
                    connections: u64::try_from(row.try_get::<i64>("", "connections")?).unwrap_or(0),
                    first_seen: row.try_get("", "first_seen")?,
                    last_seen: row.try_get("", "last_seen")?,
                })
            })
            .collect()
    }

    // ── Cross-project trace refs (ADR-027 Phase 0) ──────────────────────────

    /// Single multi-row `INSERT … ON CONFLICT DO NOTHING` into the
    /// `cross_project_trace_refs` control table. The `(trace_id, project_id)`
    /// primary key discards re-recordings cheaply, so `first_seen` (DEFAULT
    /// NOW()) keeps the earliest observation.
    async fn record_trace_refs(&self, trace_ids: &[String], project_id: i32) -> StorageResult<u64> {
        if trace_ids.is_empty() {
            return Ok(0);
        }

        // Parameterized multi-row VALUES: ($1, $2), ($3, $4), … where odd
        // params are trace_id and even are project_id.
        let mut sql =
            String::from("INSERT INTO cross_project_trace_refs (trace_id, project_id) VALUES ");
        let mut param_idx = 1u32;
        for i in 0..trace_ids.len() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!("(${param_idx}, ${})", param_idx + 1));
            param_idx += 2;
        }
        sql.push_str(" ON CONFLICT DO NOTHING");

        let mut values: Vec<sea_orm::Value> = Vec::with_capacity(trace_ids.len() * 2);
        for tid in trace_ids {
            values.push(tid.clone().into());
            values.push(project_id.into());
        }

        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        Ok(trace_ids.len() as u64)
    }

    async fn get_trace_ref_projects(
        &self,
        trace_id: &str,
    ) -> StorageResult<Vec<super::TraceRefProject>> {
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT project_id, first_seen FROM cross_project_trace_refs \
                 WHERE trace_id = $1",
                [trace_id.into()],
            ))
            .await?;

        Ok(rows
            .iter()
            .filter_map(|row| {
                Some(super::TraceRefProject {
                    project_id: row.try_get("", "project_id").ok()?,
                    first_seen: row.try_get("", "first_seen").ok()?,
                })
            })
            .collect())
    }

    async fn upsert_insight(&self, insight: &Insight) -> StorageResult<i64> {
        let anomaly_ids_json = serde_json::to_value(&insight.anomaly_ids).unwrap_or_default();

        let sql = r#"
            INSERT INTO otel_insights (
                project_id, environment, service_name, severity, status,
                title, description, metric_name, correlated_deploy_id,
                anomaly_ids, started_at, resolved_at, created_at, updated_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            ON CONFLICT (project_id, service_name, metric_name, status)
            WHERE status = 'active'
            DO UPDATE SET
                severity = EXCLUDED.severity,
                description = EXCLUDED.description,
                anomaly_ids = EXCLUDED.anomaly_ids,
                correlated_deploy_id = EXCLUDED.correlated_deploy_id,
                updated_at = EXCLUDED.updated_at
            RETURNING id
        "#;

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![
                    insight.project_id.into(),
                    insight.environment.clone().into(),
                    insight.service_name.clone().into(),
                    insight.severity.to_string().into(),
                    (match insight.status {
                        InsightStatus::Active => "active",
                        InsightStatus::Resolved => "resolved",
                    })
                    .into(),
                    insight.title.clone().into(),
                    insight.description.clone().into(),
                    insight.metric_name.clone().into(),
                    insight.correlated_deploy_id.into(),
                    anomaly_ids_json.into(),
                    insight.started_at.into(),
                    insight.resolved_at.into(),
                    insight.created_at.into(),
                    insight.updated_at.into(),
                ],
            ))
            .await?;

        match result {
            Some(row) => {
                let id: i64 = row.try_get("", "id").map_err(|e| OtelError::Storage {
                    message: format!("Failed to get insight id: {}", e),
                    // Column/type mismatch on a returned row — deterministic.
                    kind: StorageErrorKind::PostgresQuery,
                })?;
                Ok(id)
            }
            None => Err(OtelError::Storage {
                message: "Insight upsert returned no rows".into(),
                // The statement ran; it just matched nothing.
                kind: StorageErrorKind::PostgresQuery,
            }),
        }
    }

    async fn list_insights(
        &self,
        project_id: i32,
        status: Option<InsightStatus>,
        limit: u64,
        offset: u64,
    ) -> StorageResult<Vec<Insight>> {
        let mut where_clauses = vec!["project_id = $1".to_string()];
        let mut values: Vec<sea_orm::Value> = vec![project_id.into()];
        let mut param_idx = 2u32;

        if let Some(s) = status {
            where_clauses.push(format!("status = ${}", param_idx));
            values.push(
                match s {
                    InsightStatus::Active => "active",
                    InsightStatus::Resolved => "resolved",
                }
                .into(),
            );
            param_idx += 1;
        }

        let where_sql = where_clauses.join(" AND ");

        let sql = format!(
            r#"
            SELECT id, project_id, environment, service_name, severity, status,
                   title, description, metric_name, correlated_deploy_id,
                   anomaly_ids, started_at, resolved_at, created_at, updated_at
            FROM otel_insights
            WHERE {where_sql}
            ORDER BY
                CASE severity
                    WHEN 'critical' THEN 0
                    WHEN 'high' THEN 1
                    WHEN 'medium' THEN 2
                    WHEN 'low' THEN 3
                    ELSE 4
                END,
                created_at DESC
            LIMIT ${param_idx} OFFSET ${next}
            "#,
            next = param_idx + 1
        );
        values.push((limit as i64).into());
        values.push((offset as i64).into());

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        let insights = results
            .iter()
            .filter_map(|row| parse_insight_row(row).ok())
            .collect();

        Ok(insights)
    }

    async fn resolve_insight(&self, insight_id: i64) -> StorageResult<()> {
        let sql = r#"
            UPDATE otel_insights
            SET status = 'resolved', resolved_at = NOW(), updated_at = NOW()
            WHERE id = $1 AND status = 'active'
        "#;

        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![insight_id.into()],
            ))
            .await?;

        Ok(())
    }

    async fn store_health_summary(&self, summary: &HealthSummary) -> StorageResult<()> {
        let sql = r#"
            INSERT INTO otel_health_summaries (
                project_id, environment_id, service_name, status,
                uptime_pct, error_rate, p95_latency_ms,
                cpu_usage_pct, memory_usage_pct,
                last_deploy_id, last_deploy_at, computed_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT (project_id, environment_id, service_name)
            DO UPDATE SET
                status = EXCLUDED.status,
                uptime_pct = EXCLUDED.uptime_pct,
                error_rate = EXCLUDED.error_rate,
                p95_latency_ms = EXCLUDED.p95_latency_ms,
                cpu_usage_pct = EXCLUDED.cpu_usage_pct,
                memory_usage_pct = EXCLUDED.memory_usage_pct,
                last_deploy_id = EXCLUDED.last_deploy_id,
                last_deploy_at = EXCLUDED.last_deploy_at,
                computed_at = EXCLUDED.computed_at
        "#;

        self.db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![
                    summary.project_id.into(),
                    summary.environment_id.into(),
                    summary.service_name.clone().into(),
                    summary.status.to_string().into(),
                    summary.uptime_pct.into(),
                    summary.error_rate.into(),
                    summary.p95_latency_ms.into(),
                    summary.cpu_usage_pct.into(),
                    summary.memory_usage_pct.into(),
                    summary.last_deploy_id.into(),
                    summary.last_deploy_at.into(),
                    summary.computed_at.into(),
                ],
            ))
            .await?;

        Ok(())
    }

    async fn get_health_summaries(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> StorageResult<Vec<HealthSummary>> {
        let (sql, values): (&str, Vec<sea_orm::Value>) = if let Some(env_id) = environment_id {
            (
                r#"
                SELECT project_id, environment_id, service_name, status,
                       uptime_pct, error_rate, p95_latency_ms,
                       cpu_usage_pct, memory_usage_pct,
                       last_deploy_id, last_deploy_at, computed_at
                FROM otel_health_summaries
                WHERE project_id = $1 AND environment_id = $2
                ORDER BY service_name
                "#,
                vec![project_id.into(), env_id.into()],
            )
        } else {
            (
                r#"
                SELECT project_id, environment_id, service_name, status,
                       uptime_pct, error_rate, p95_latency_ms,
                       cpu_usage_pct, memory_usage_pct,
                       last_deploy_id, last_deploy_at, computed_at
                FROM otel_health_summaries
                WHERE project_id = $1
                ORDER BY service_name
                "#,
                vec![project_id.into()],
            )
        };

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                values,
            ))
            .await?;

        let summaries = results
            .iter()
            .filter_map(|row| parse_health_summary_row(row).ok())
            .collect();

        Ok(summaries)
    }

    async fn get_storage_quota(&self, project_id: i32) -> StorageResult<StorageQuota> {
        // Quota is opt-in. With no limit configured, skip the usage estimate
        // entirely and report zeros: this method sits on the ingest hot path
        // (`OtelService::check_quota` calls it on every quota-cache miss), and
        // its three per-project COUNT(*) hypertable scans are far too
        // expensive to pay for a limit that is never enforced.
        let Some(limit_bytes) = self.quota_bytes_per_project else {
            return Ok(StorageQuota {
                project_id,
                metrics_bytes: 0,
                traces_bytes: 0,
                logs_bytes: 0,
                total_bytes: 0,
                limit_bytes: 0,
                usage_pct: 0.0,
            });
        };

        // Per-project storage is estimated as
        //   table_size * (rows for project / total rows in table).
        // The per-project numerator must be exact, but the whole-table
        // denominator only needs to be approximate -- the whole formula is
        // already a proportional estimate. On these hypertables an unfiltered
        // `COUNT(*)` scans every chunk, and this runs three times per call on
        // the ingest hot path (`check_quota`), so the denominator uses
        // TimescaleDB's `approximate_row_count` (planner stats, microseconds).
        // `GREATEST(.., 1)` guards against a zero/negative estimate on a
        // freshly-created, never-analyzed table; `LEAST(1.0, ..)` around the
        // ratio guards the other direction -- a project's share of a table
        // can never exceed 100% of that table, but `approximate_row_count`
        // can UNDER-count right after a write burst (autovacuum/ANALYZE
        // hasn't caught up yet -- the exact scenario this quota exists to
        // catch), which without the clamp would inflate the computed
        // `total_bytes` past what `table_size` itself reports. With the
        // clamp, a lagging denominator can only make the estimate MORE
        // conservative (trip earlier), never silently let a flood through.
        //
        // CORRECTNESS: `table_size` MUST be the whole hypertable's storage,
        // not just its root. A hypertable's "root" relation (the name you
        // create it under, e.g. `otel_spans`) holds no rows and almost no
        // bytes itself -- TimescaleDB partitions all actual data into child
        // "chunk" tables under `_timescaledb_internal`. `pg_total_relation_size`
        // on the root name (the previous query here) therefore measures only
        // the root's own tiny catalog/index footprint and NEVER grows with
        // real ingest volume, so `total_bytes` stayed near-zero regardless of
        // how much data a project actually stored and `usage_pct` could
        // never reach 100 -- quota enforcement was silently inert for every
        // project, the exact 160GB/day-flood failure mode this quota exists
        // to prevent. `hypertable_size()` is TimescaleDB's chunk-aware
        // equivalent: it sums every chunk's `pg_total_relation_size` (plus
        // the negligible root), which is still cheap (proportional to chunk
        // count, not row count) and gives the real total.
        let sql = r#"
            SELECT
                COALESCE((SELECT hypertable_size('otel_metrics'::regclass) *
                    LEAST(1.0, (SELECT COUNT(*) FROM otel_metrics WHERE project_id = $1)::float /
                    GREATEST(approximate_row_count('otel_metrics'::regclass), 1)::float)
                ), 0)::bigint +
                COALESCE((SELECT hypertable_size('otel_spans'::regclass) *
                    LEAST(1.0, (SELECT COUNT(*) FROM otel_spans WHERE project_id = $1)::float /
                    GREATEST(approximate_row_count('otel_spans'::regclass), 1)::float)
                ), 0)::bigint +
                COALESCE((SELECT hypertable_size('otel_log_events'::regclass) *
                    LEAST(1.0, (SELECT COUNT(*) FROM otel_log_events WHERE project_id = $1)::float /
                    GREATEST(approximate_row_count('otel_log_events'::regclass), 1)::float)
                ), 0)::bigint as total_bytes
        "#;

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![project_id.into()],
            ))
            .await?;

        let total_bytes = match result {
            Some(row) => row.try_get::<i64>("", "total_bytes").unwrap_or(0) as u64,
            None => 0,
        };

        let usage_pct = if limit_bytes > 0 {
            (total_bytes as f64 / limit_bytes as f64) * 100.0
        } else {
            0.0
        };

        Ok(StorageQuota {
            project_id,
            metrics_bytes: 0, // Approximate breakdown not available cheaply
            traces_bytes: 0,
            logs_bytes: 0,
            total_bytes,
            limit_bytes,
            usage_pct,
        })
    }

    async fn check_quota(&self, project_id: i32) -> StorageResult<bool> {
        // With no quota configured, get_storage_quota short-circuits to zeros
        // without touching the database, so this is always "not exceeded".
        let quota = self.get_storage_quota(project_id).await?;
        Ok(quota.usage_pct >= 100.0)
    }

    async fn get_metric_baseline(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        lookback_days: i32,
    ) -> StorageResult<Vec<BaselinePoint>> {
        let mut where_clauses = vec![
            "project_id = $1".to_string(),
            "service_name = $2".to_string(),
            "metric_name = $3".to_string(),
            format!("timestamp >= NOW() - INTERVAL '{} days'", lookback_days),
        ];
        let mut values: Vec<sea_orm::Value> = vec![
            project_id.into(),
            service_name.to_string().into(),
            metric_name.to_string().into(),
        ];
        let mut param_idx = 4u32;

        if let Some(env) = environment {
            where_clauses.push(format!("deployment_environment = ${}", param_idx));
            values.push(env.to_string().into());
            param_idx += 1;
        }
        let _ = param_idx;

        let where_sql = where_clauses.join(" AND ");

        let sql = format!(
            r#"
            SELECT
                EXTRACT(HOUR FROM timestamp)::int as hour_of_day,
                EXTRACT(DOW FROM timestamp)::int as day_of_week,
                AVG(value) as avg_value,
                COALESCE(STDDEV(value), 0) as stddev_value,
                COUNT(*) as sample_count
            FROM otel_metrics
            WHERE {where_sql}
            GROUP BY hour_of_day, day_of_week
            ORDER BY day_of_week, hour_of_day
            "#
        );

        let rows = BaselineRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            values,
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| BaselinePoint {
                hour_of_day: r.hour_of_day,
                day_of_week: r.day_of_week,
                avg_value: r.avg_value,
                stddev_value: r.stddev_value,
                sample_count: r.sample_count,
            })
            .collect())
    }

    async fn get_recent_minute_aggregates(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        minutes: i32,
    ) -> StorageResult<Vec<MinuteAggregate>> {
        let mut where_clauses = vec![
            "project_id = $1".to_string(),
            "service_name = $2".to_string(),
            "metric_name = $3".to_string(),
            format!("timestamp >= NOW() - INTERVAL '{} minutes'", minutes),
        ];
        let mut values: Vec<sea_orm::Value> = vec![
            project_id.into(),
            service_name.to_string().into(),
            metric_name.to_string().into(),
        ];
        let mut param_idx = 4u32;

        if let Some(env) = environment {
            where_clauses.push(format!("deployment_environment = ${}", param_idx));
            values.push(env.to_string().into());
            param_idx += 1;
        }
        let _ = param_idx;

        let where_sql = where_clauses.join(" AND ");

        let sql = format!(
            r#"
            SELECT
                time_bucket('1 minute', timestamp) as bucket,
                AVG(value) as avg_value,
                COUNT(*) as count
            FROM otel_metrics
            WHERE {where_sql}
            GROUP BY bucket
            ORDER BY bucket ASC
            "#
        );

        let rows = MinuteAggregateRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            values,
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| MinuteAggregate {
                bucket: r.bucket,
                avg_value: r.avg_value,
                count: r.count,
            })
            .collect())
    }

    async fn get_recent_deploys(
        &self,
        project_id: i32,
        minutes: i32,
    ) -> StorageResult<Vec<DeployEvent>> {
        let sql = format!(
            r#"
            SELECT id, project_id, environment_id, created_at
            FROM deployments
            WHERE project_id = $1
              AND status = 'succeeded'
              AND created_at >= NOW() - INTERVAL '{} minutes'
            ORDER BY created_at DESC
            "#,
            minutes
        );

        let rows = DeployRow::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            vec![project_id.into()],
        ))
        .all(self.db.as_ref())
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| DeployEvent {
                deployment_id: r.id,
                project_id: r.project_id,
                environment_id: r.environment_id,
                deployed_at: r.created_at,
                service_name: None,
            })
            .collect())
    }

    async fn apply_retention(&self, _project_id: i32) -> StorageResult<u64> {
        // The OTel hypertables (`otel_metrics`, `otel_spans`,
        // `otel_log_events`) all have a native TimescaleDB
        // `add_retention_policy(..., INTERVAL '90 days')` registered in
        // `m20260225_000001_create_otel_tables`. Timescale runs that policy
        // in the background using `drop_chunks`, which is atomic and
        // chunk-aware.
        //
        // The original implementation issued
        // `DELETE FROM otel_metrics WHERE timestamp < ...` from this
        // method on every retention tick. That DELETE races with the
        // native policy: the planner snapshots a chunk list, the policy
        // worker drops one of those chunks, the executor reaches it, and
        // PostgreSQL throws `chunk not found` (observed in prod logs as
        // `_hyper_15_3617_chunk` already gone). The error then surfaces
        // as `Failed to run migrations: chunk not found` because the
        // retention task and migration loader run on overlapping startup
        // connections.
        //
        // We keep the trait method so callers/tests don't break; for the
        // hypertables it does nothing — Timescale's policy is the single
        // source of truth for their retention.
        //
        // `otel_trace_summaries` is a plain table no policy covers: it is swept on the window of the `otel_spans` policy, never ahead of the chunks that policy has actually dropped.
        let pass = super::trace_summary_retention::sweep_trace_summaries(
            &self.db,
            super::trace_summary_retention::TraceSummaryRetentionLimits::default(),
        )
        .await?;
        if !pass.complete {
            warn!(
                deleted = pass.deleted,
                "otel_trace_summaries retention pass stopped at its batch limit; the next pass continues"
            );
        }
        Ok(pass.deleted)
    }

    async fn get_p95_latency(
        &self,
        project_id: i32,
        service_name: &str,
        window_minutes: i32,
    ) -> StorageResult<f64> {
        let sql = format!(
            r#"
            SELECT COALESCE(
                percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms),
                0.0
            ) as p95
            FROM otel_spans
            WHERE project_id = $1
              AND service_name = $2
              AND start_time >= NOW() - INTERVAL '{} minutes'
            "#,
            window_minutes
        );

        let row = P95Row::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &sql,
            vec![project_id.into(), service_name.to_string().into()],
        ))
        .one(self.db.as_ref())
        .await?;

        Ok(row.map(|r| r.p95).unwrap_or(0.0))
    }
}

// Inherent helpers backing the trait dispatch above. Kept out of the trait
// impl so they can be private and unit-tested without going through the
// OtelStorage trait.

impl TimescaleDbStorage {
    /// A trace's spans by start time; with `limit`, only the first `limit`.
    async fn read_trace(
        &self,
        project_id: i32,
        trace_id: &str,
        limit: Option<usize>,
    ) -> StorageResult<Vec<SpanRecord>> {
        // An integer, so formatting it into the statement cannot inject.
        let limit_sql = limit.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
        let rebuild_pending = self.trace_summary_rebuild_pending().await?;

        // While the durable rebuild marker is pending, the summary table is
        // explicitly not authoritative. A legacy trace may therefore be
        // present in the raw hypertable without any summary row, including
        // outside the normal seven-day direct-link fallback. Prefer
        // correctness during this bounded maintenance window and scan the
        // retained raw data for the requested trace. Once reconciliation
        // completes, the indexed summary-derived window below is restored.
        if rebuild_pending {
            let results = self
                .db
                .query_all(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    format!(
                        r#"
                        SELECT project_id, deployment_id, service_name, service_version,
                               deployment_environment, trace_id, span_id, parent_span_id,
                               name, kind, start_time, end_time, duration_ms,
                               status_code, status_message, attributes, events
                        FROM otel_spans
                        WHERE project_id = $1 AND trace_id = $2
                        ORDER BY start_time ASC{limit_sql}
                    "#
                    ),
                    vec![project_id.into(), trace_id.to_string().into()],
                ))
                .await?;

            return Ok(results
                .iter()
                .filter_map(|row| parse_span_row(row).ok())
                .collect());
        }

        // Two-phase lookup. Phase 1: fetch the trace's time window from
        // otel_trace_summaries (PK lookup, O(1)). Phase 2: scan otel_spans
        // bounded to that window so hypertable chunk exclusion prunes the
        // scan to 1-2 chunks. Without the bound, this query touches every
        // chunk in the retention window — and on compressed chunks (which
        // have no B-tree indexes, and no trace_id segmentby since
        // m20260714_000001) that means decompressing the project's entire
        // history for one trace.
        //
        // The window is padded generously: spans of a trace can start before
        // the summary's recorded start (late/out-of-order batches update it,
        // but a reader can race the update) and child spans can outlive the
        // root. A day of slack is negligible for chunk exclusion (chunks are
        // 1 day) and safe for any realistic trace duration.
        let window = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT start_time, duration_ms FROM otel_trace_summaries
                 WHERE project_id = $1 AND trace_id = $2",
                vec![project_id.into(), trace_id.to_string().into()],
            ))
            .await?
            .and_then(|row| {
                let start: chrono::DateTime<chrono::Utc> = row.try_get("", "start_time").ok()?;
                let duration_ms: f64 = row.try_get("", "duration_ms").unwrap_or(0.0);
                let end = start + chrono::Duration::milliseconds(duration_ms.ceil() as i64);
                Some((
                    start - chrono::Duration::days(1),
                    end + chrono::Duration::days(1),
                ))
            });

        // No summary row means the trace is invisible in every list view (the
        // list reads from otel_trace_summaries), so it can only be requested
        // via a direct link. That happens for (a) an ingest race — the summary
        // upsert in store_spans runs just after the span insert, (b) a
        // transient, fail-soft summary upsert failure, or (c) legacy spans
        // predating the summaries table. (a) and (b) are recent by nature, so
        // fall back to a scan bounded to the last 7 days — the window in which
        // chunks are still uncompressed and carry the trace_id B-tree index.
        // Never scan unbounded: on compressed chunks a trace_id lookup has no
        // index and no segmentby to seek on, so an unbounded fallback would
        // decompress the project's entire history for any unknown trace_id
        // (stale links, cross-project probes, or abuse).
        let (from, to) = window.unwrap_or_else(|| {
            let now = chrono::Utc::now();
            (now - chrono::Duration::days(7), now)
        });

        let sql = format!(
            r#"
            SELECT project_id, deployment_id, service_name, service_version,
                   deployment_environment, trace_id, span_id, parent_span_id,
                   name, kind, start_time, end_time, duration_ms,
                   status_code, status_message, attributes, events
            FROM otel_spans
            WHERE project_id = $1 AND trace_id = $2
              AND start_time >= $3 AND start_time <= $4
            ORDER BY start_time ASC{limit_sql}
        "#
        );
        let values: Vec<sea_orm::Value> = vec![
            project_id.into(),
            trace_id.to_string().into(),
            from.into(),
            to.into(),
        ];

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                values,
            ))
            .await?;

        let spans = results
            .iter()
            .filter_map(|row| parse_span_row(row).ok())
            .collect();

        Ok(spans)
    }
}

impl TimescaleDbStorage {
    /// Fallback list query that aggregates spans at read time
    /// (`GROUP BY trace_id`). Used only when the query carries a span-level
    /// filter the summary table can't satisfy — `attributes` (per-span JSONB,
    /// e.g. GenAI `gen_ai.system`) or `name_pattern` matched against *any*
    /// span name. These are narrow drill-downs, so the unindexed
    /// sort-after-aggregate cost is acceptable. The common list view (no such
    /// filter) goes through the fast summary-table path instead.
    async fn query_trace_summaries_from_spans(
        &self,
        query: TraceQuery,
    ) -> StorageResult<Vec<TraceSummary>> {
        let limit = query.limit.unwrap_or(50).min(100);
        let offset = query.offset.unwrap_or(0);

        let mut where_clauses = vec!["s.project_id = $1".to_string()];
        let mut values: Vec<sea_orm::Value> = vec![query.project_id.into()];
        let mut param_idx = 2u32;

        if let Some(ref tid) = query.trace_id {
            where_clauses.push(format!("s.trace_id = ${}", param_idx));
            values.push(tid.clone().into());
            param_idx += 1;
        }
        if let Some(ref svc) = query.service_name {
            where_clauses.push(format!("s.service_name = ${}", param_idx));
            values.push(svc.clone().into());
            param_idx += 1;
        }
        if let Some(min_dur) = query.min_duration_ms {
            where_clauses.push(format!("s.duration_ms >= ${}", param_idx));
            values.push(min_dur.into());
            param_idx += 1;
        }
        if let Some(start) = query.start_time {
            where_clauses.push(format!("s.start_time >= ${}", param_idx));
            values.push(start.into());
            param_idx += 1;
        }
        if let Some(end) = query.end_time {
            where_clauses.push(format!("s.start_time <= ${}", param_idx));
            values.push(end.into());
            param_idx += 1;
        }
        if let Some(deployment_id) = query.deployment_id {
            where_clauses.push(format!("s.deployment_id = ${}", param_idx));
            values.push(deployment_id.into());
            param_idx += 1;
        }
        if let Some(environment_id) = query.environment_id {
            where_clauses.push(environment_filter_sql("s.", param_idx));
            values.push(environment_id.into());
            param_idx += 1;
        }
        if let Some(ref attrs) = query.attributes {
            // Same facet-routing as `query_spans`: a faceted key gets the
            // index-backed slot column, everything else falls back to JSON
            // extraction. See storage::timescaledb module docs for the
            // compressed-chunk caveat.
            let facet_snapshot = self
                .facet_cache
                .as_ref()
                .map(|c| c.load_full())
                .unwrap_or_else(|| std::sync::Arc::new(std::collections::HashMap::new()));

            for (key, value) in attrs {
                if let Some(&slot) = facet_snapshot.get(key.as_str()) {
                    let column = crate::services::facet_service::facet_column_name(slot);
                    where_clauses.push(format!("s.{column} = ${param_idx}"));
                    values.push(value.clone().into());
                    param_idx += 1;
                } else {
                    where_clauses.push(format!(
                        "s.attributes->>${}::text = ${}",
                        param_idx,
                        param_idx + 1
                    ));
                    values.push(key.clone().into());
                    values.push(value.clone().into());
                    param_idx += 2;
                }
            }
        }
        if let Some(ref pattern) = query.name_pattern {
            where_clauses.push(format!("s.name ILIKE ${}", param_idx));
            values.push(format!("%{}%", escape_like(pattern)).into());
            param_idx += 1;
        }

        // status filter: if ERROR, find traces that have at least one error span
        // if OK, find traces with no error spans
        let status_having = match query.status {
            Some(crate::types::SpanStatusCode::Error) => {
                "HAVING COUNT(*) FILTER (WHERE s.status_code = 'ERROR') > 0"
            }
            Some(crate::types::SpanStatusCode::Ok) => {
                "HAVING COUNT(*) FILTER (WHERE s.status_code = 'ERROR') = 0"
            }
            _ => "",
        };

        let where_sql = where_clauses.join(" AND ");

        // Build the ORDER BY from the requested sort. Both options sort on an
        // aggregate (this is a GROUP BY trace_id query), so neither can use an
        // index — but the time-window WHERE keeps the grouped set small. We add
        // a stable tie-breaker so pagination is deterministic across pages.
        //
        // NOTE: sort_by/sort_order come from a fixed enum, not user strings, so
        // interpolating them into SQL is injection-safe.
        let order_dir = query.sort_order.as_sql();
        let order_sql = match query.sort_by {
            crate::types::TraceSortField::Duration => {
                format!(
                    "ORDER BY MAX(s.duration_ms) {order_dir}, MIN(s.start_time) DESC, s.trace_id"
                )
            }
            crate::types::TraceSortField::StartTime => {
                format!("ORDER BY MIN(s.start_time) {order_dir}, s.trace_id")
            }
        };

        // Aggregate per trace_id: pick root span (NULL parent) or longest span,
        // count total spans and error spans, compute trace duration.
        // LEFT JOIN deployments + environments to resolve the environment name
        // from the deployment record, falling back to the OTel resource attribute.
        let sql = format!(
            r#"
            SELECT
                s.trace_id,
                (array_agg(s.name ORDER BY
                    CASE WHEN s.parent_span_id IS NULL THEN 0 ELSE 1 END,
                    s.duration_ms DESC
                ))[1] AS root_span_name,
                (array_agg(s.service_name ORDER BY
                    CASE WHEN s.parent_span_id IS NULL THEN 0 ELSE 1 END,
                    s.duration_ms DESC
                ))[1] AS service_name,
                (array_agg(s.kind ORDER BY
                    CASE WHEN s.parent_span_id IS NULL THEN 0 ELSE 1 END,
                    s.duration_ms DESC
                ))[1] AS kind,
                (array_agg(COALESCE(e.name, s.deployment_environment) ORDER BY
                    CASE WHEN s.parent_span_id IS NULL THEN 0 ELSE 1 END,
                    s.duration_ms DESC
                ))[1] AS deployment_environment,
                MIN(s.start_time) AS start_time,
                MAX(s.duration_ms) AS duration_ms,
                COUNT(*)::bigint AS span_count,
                COUNT(*) FILTER (WHERE s.status_code = 'ERROR')::bigint AS error_count
            FROM otel_spans s
            LEFT JOIN deployments d ON d.id = s.deployment_id
            LEFT JOIN environments e ON e.id = d.environment_id
            WHERE {where_sql}
            GROUP BY s.trace_id
            {status_having}
            {order_sql}
            LIMIT ${param_idx} OFFSET ${next_param}
            "#,
            next_param = param_idx + 1
        );
        values.push((limit as i64).into());
        values.push((offset as i64).into());

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        let summaries = results
            .iter()
            .filter_map(|row| {
                let trace_id: String = row.try_get("", "trace_id").ok()?;
                let root_span_name: String = row.try_get("", "root_span_name").ok()?;
                let service_name: String = row.try_get("", "service_name").ok()?;
                let kind_str: String = row.try_get("", "kind").ok()?;
                let deployment_environment: Option<String> =
                    row.try_get("", "deployment_environment").ok().flatten();
                let start_time: DateTime<Utc> = row.try_get("", "start_time").ok()?;
                let duration_ms: f64 = row.try_get("", "duration_ms").ok()?;
                let span_count: i64 = row.try_get("", "span_count").ok()?;
                let error_count: i64 = row.try_get("", "error_count").ok()?;

                let kind = parse_span_kind(&kind_str);

                let status_code = if error_count > 0 {
                    crate::types::SpanStatusCode::Error
                } else {
                    crate::types::SpanStatusCode::Ok
                };

                Some(TraceSummary {
                    trace_id,
                    root_span_name,
                    service_name,
                    deployment_environment,
                    kind,
                    status_code,
                    start_time,
                    duration_ms,
                    span_count,
                    error_count,
                })
            })
            .collect();

        Ok(summaries)
    }

    /// Fallback count that matches `query_trace_summaries_from_spans` exactly.
    /// Used only on the span-aggregation fallback path (attribute/name filters).
    async fn count_traces_from_spans(&self, query: TraceQuery) -> StorageResult<u64> {
        // Mirrors query_trace_summaries_from_spans filters exactly — including
        // `status` (via HAVING) and `min_duration_ms` — so the pagination count
        // matches the actual result set returned by that method.
        let mut where_clauses = vec!["s.project_id = $1".to_string()];
        let mut values: Vec<sea_orm::Value> = vec![query.project_id.into()];
        let mut param_idx = 2u32;

        if let Some(ref tid) = query.trace_id {
            where_clauses.push(format!("s.trace_id = ${}", param_idx));
            values.push(tid.clone().into());
            param_idx += 1;
        }
        if let Some(ref svc) = query.service_name {
            where_clauses.push(format!("s.service_name = ${}", param_idx));
            values.push(svc.clone().into());
            param_idx += 1;
        }
        if let Some(min_dur) = query.min_duration_ms {
            where_clauses.push(format!("s.duration_ms >= ${}", param_idx));
            values.push(min_dur.into());
            param_idx += 1;
        }
        if let Some(start) = query.start_time {
            where_clauses.push(format!("s.start_time >= ${}", param_idx));
            values.push(start.into());
            param_idx += 1;
        }
        if let Some(end) = query.end_time {
            where_clauses.push(format!("s.start_time <= ${}", param_idx));
            values.push(end.into());
            param_idx += 1;
        }
        if let Some(deployment_id) = query.deployment_id {
            where_clauses.push(format!("s.deployment_id = ${}", param_idx));
            values.push(deployment_id.into());
            param_idx += 1;
        }
        if let Some(environment_id) = query.environment_id {
            where_clauses.push(environment_filter_sql("s.", param_idx));
            values.push(environment_id.into());
            param_idx += 1;
        }
        if let Some(ref attrs) = query.attributes {
            let facet_snapshot = self
                .facet_cache
                .as_ref()
                .map(|c| c.load_full())
                .unwrap_or_else(|| std::sync::Arc::new(std::collections::HashMap::new()));

            for (key, value) in attrs {
                if let Some(&slot) = facet_snapshot.get(key.as_str()) {
                    let column = crate::services::facet_service::facet_column_name(slot);
                    where_clauses.push(format!("s.{column} = ${param_idx}"));
                    values.push(value.clone().into());
                    param_idx += 1;
                } else {
                    where_clauses.push(format!(
                        "s.attributes->>${}::text = ${}",
                        param_idx,
                        param_idx + 1
                    ));
                    values.push(key.clone().into());
                    values.push(value.clone().into());
                    param_idx += 2;
                }
            }
        }
        if let Some(ref pattern) = query.name_pattern {
            where_clauses.push(format!("s.name ILIKE ${}", param_idx));
            values.push(format!("%{}%", escape_like(pattern)).into());
            param_idx += 1;
        }

        // status filter: mirrors query_trace_summaries HAVING clause.
        // ERROR = traces with at least one ERROR span; OK = traces with none.
        let status_having = match query.status {
            Some(crate::types::SpanStatusCode::Error) => {
                "HAVING COUNT(*) FILTER (WHERE s.status_code = 'ERROR') > 0"
            }
            Some(crate::types::SpanStatusCode::Ok) => {
                "HAVING COUNT(*) FILTER (WHERE s.status_code = 'ERROR') = 0"
            }
            _ => "",
        };

        let where_sql = where_clauses.join(" AND ");

        // Wrap in a subquery so we can count the traces that survive the HAVING.
        let sql = format!(
            "SELECT COUNT(*) AS cnt FROM (\
                SELECT s.trace_id \
                FROM otel_spans s \
                WHERE {where_sql} \
                GROUP BY s.trace_id \
                {status_having}\
            ) sub",
        );
        let _ = param_idx;

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        if let Some(row) = result {
            let cnt: i64 = row.try_get("", "cnt").unwrap_or(0);
            Ok(cnt as u64)
        } else {
            Ok(0)
        }
    }

    /// Fast list query reading the pre-aggregated `otel_trace_summaries` table.
    /// Every filter maps to an indexed column on the summary row and both sorts
    /// are index scans, so this is O(log n) in the number of traces instead of
    /// the GROUP-BY-then-sort the spans path pays.
    ///
    /// The `deployment_environment` display value still resolves the canonical
    /// environment name via a LEFT JOIN to `deployments`/`environments`
    /// (falling back to the stored resource attribute), identical to the old
    /// query, so the UI shows the same label.
    async fn query_trace_summaries_from_table(
        &self,
        query: TraceQuery,
    ) -> StorageResult<Vec<TraceSummary>> {
        let limit = query.limit.unwrap_or(50).min(100);
        let offset = query.offset.unwrap_or(0);

        let (where_sql, mut values, param_idx) = Self::build_summary_filters(&query);

        // sort_by/sort_order come from fixed enums, never user strings, so
        // interpolating them is injection-safe. Both columns are indexed
        // (idx_..._project_duration, idx_..._project_start), and the tie-breaker
        // keeps pagination deterministic across pages.
        let order_dir = query.sort_order.as_sql();
        let order_sql = match query.sort_by {
            crate::types::TraceSortField::Duration => {
                format!("ORDER BY ts.duration_ms {order_dir}, ts.start_time DESC, ts.trace_id")
            }
            crate::types::TraceSortField::StartTime => {
                format!("ORDER BY ts.start_time {order_dir}, ts.trace_id")
            }
        };

        let sql = format!(
            r#"
            SELECT
                ts.trace_id,
                ts.root_span_name,
                ts.service_name,
                ts.kind,
                COALESCE(e.name, ts.deployment_environment) AS deployment_environment,
                ts.start_time,
                ts.duration_ms,
                ts.span_count,
                ts.error_count
            FROM otel_trace_summaries ts
            LEFT JOIN deployments d ON d.id = ts.deployment_id
            LEFT JOIN environments e ON e.id = d.environment_id
            WHERE {where_sql}
            {order_sql}
            LIMIT ${limit_param} OFFSET ${offset_param}
            "#,
            limit_param = param_idx,
            offset_param = param_idx + 1,
        );
        values.push((limit as i64).into());
        values.push((offset as i64).into());

        let results = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        let summaries = results
            .iter()
            .filter_map(|row| {
                let trace_id: String = row.try_get("", "trace_id").ok()?;
                let root_span_name: String = row.try_get("", "root_span_name").ok()?;
                let service_name: String = row.try_get("", "service_name").ok()?;
                let kind_str: String = row.try_get("", "kind").ok()?;
                let deployment_environment: Option<String> =
                    row.try_get("", "deployment_environment").ok().flatten();
                let start_time: DateTime<Utc> = row.try_get("", "start_time").ok()?;
                let duration_ms: f64 = row.try_get("", "duration_ms").ok()?;
                let span_count: i64 = row.try_get("", "span_count").ok()?;
                let error_count: i64 = row.try_get("", "error_count").ok()?;

                let kind = parse_span_kind(&kind_str);
                let status_code = if error_count > 0 {
                    crate::types::SpanStatusCode::Error
                } else {
                    crate::types::SpanStatusCode::Ok
                };

                Some(TraceSummary {
                    trace_id,
                    root_span_name,
                    service_name,
                    deployment_environment,
                    kind,
                    status_code,
                    start_time,
                    duration_ms,
                    span_count,
                    error_count,
                })
            })
            .collect();

        Ok(summaries)
    }

    /// Fast count over `otel_trace_summaries`, matching
    /// `query_trace_summaries_from_table` filters exactly.
    async fn count_traces_from_table(&self, query: TraceQuery) -> StorageResult<u64> {
        let (where_sql, values, _param_idx) = Self::build_summary_filters(&query);

        // No JOIN needed for the count: every filter is on ts columns, and the
        // env JOIN only affects the displayed name, not row membership. (The
        // environment_id filter is expressed as subqueries in
        // build_summary_filters, so it doesn't need the JOIN either.)
        let sql = format!("SELECT COUNT(*) AS cnt FROM otel_trace_summaries ts WHERE {where_sql}");

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ))
            .await?;

        if let Some(row) = result {
            let cnt: i64 = row.try_get("", "cnt").unwrap_or(0);
            Ok(cnt as u64)
        } else {
            Ok(0)
        }
    }

    /// Build the shared WHERE clause + bound params for the summary-table
    /// list/count queries. Returns `(where_sql, values, next_param_idx)`.
    ///
    /// All filters map to indexed `ts` columns:
    /// - time window → an indexed existence check for a span in the window
    /// - `status` → `ts.error_count > 0` / `= 0` (partial index for errors)
    /// - `min_duration_ms` → `ts.duration_ms` (the trace's longest span)
    /// - `environment_id` → `environment_filter_sql("ts.", …)`: the
    ///   deployment's environment, or the environment name for a trace with
    ///   no deployment
    /// - `name_pattern` → `ts.root_span_name ILIKE ?` (root-name match; the
    ///   any-span variant takes the span-aggregation fallback instead)
    fn build_summary_filters(query: &TraceQuery) -> (String, Vec<sea_orm::Value>, u32) {
        let mut where_clauses = vec!["ts.project_id = $1".to_string()];
        let mut values: Vec<sea_orm::Value> = vec![query.project_id.into()];
        let mut param_idx = 2u32;

        if let Some(ref tid) = query.trace_id {
            where_clauses.push(format!("ts.trace_id = ${param_idx}"));
            values.push(tid.clone().into());
            param_idx += 1;
        }
        if let Some(ref svc) = query.service_name {
            where_clauses.push(format!("ts.service_name = ${param_idx}"));
            values.push(svc.clone().into());
            param_idx += 1;
        }
        if let Some(min_dur) = query.min_duration_ms {
            where_clauses.push(format!("ts.duration_ms >= ${param_idx}"));
            values.push(min_dur.into());
            param_idx += 1;
        }
        let mut time_clauses = Vec::new();
        let has_start = query.start_time.is_some();
        let has_end = query.end_time.is_some();
        if let Some(start) = query.start_time {
            where_clauses.push(format!("ts.last_span_start_time >= ${param_idx}"));
            time_clauses.push(format!("window_span.start_time >= ${param_idx}"));
            values.push(start.into());
            param_idx += 1;
        }
        if let Some(end) = query.end_time {
            where_clauses.push(format!("ts.start_time <= ${param_idx}"));
            time_clauses.push(format!("window_span.start_time <= ${param_idx}"));
            values.push(end.into());
            param_idx += 1;
        }
        // A single bound is represented exactly by the summary MIN/MAX. With
        // both bounds, reject traces whose spans only straddle the window by
        // building one time-pruned candidate trace set from raw spans.
        if has_start && has_end {
            where_clauses.push(format!(
                "ts.trace_id IN (SELECT window_span.trace_id FROM otel_spans window_span WHERE window_span.project_id = $1 AND {} GROUP BY window_span.trace_id)",
                time_clauses.join(" AND ")
            ));
        }
        if let Some(deployment_id) = query.deployment_id {
            where_clauses.push(format!("ts.deployment_id = ${param_idx}"));
            values.push(deployment_id.into());
            param_idx += 1;
        }
        if let Some(environment_id) = query.environment_id {
            where_clauses.push(environment_filter_sql("ts.", param_idx));
            values.push(environment_id.into());
            param_idx += 1;
        }
        match query.status {
            Some(crate::types::SpanStatusCode::Error) => {
                where_clauses.push("ts.error_count > 0".to_string());
            }
            Some(crate::types::SpanStatusCode::Ok) => {
                where_clauses.push("ts.error_count = 0".to_string());
            }
            _ => {}
        }
        if let Some(ref pattern) = query.name_pattern {
            where_clauses.push(format!("ts.root_span_name ILIKE ${param_idx}"));
            values.push(format!("%{}%", escape_like(pattern)).into());
            param_idx += 1;
        }

        (where_clauses.join(" AND "), values, param_idx)
    }

    // ── Cross-backend quota helpers ──────────────────────────────────────
    //
    // Used by `ClickHouseOtelStorage::get_storage_quota`
    // (`storage/clickhouse/mod.rs`) to combine ClickHouse-native span/metric
    // byte accounting with the Postgres-native log volume it still
    // delegates here. Kept separate from `get_storage_quota` above (which
    // stays a single three-table round trip, unchanged) so the all-Postgres
    // path taken by every non-ClickHouse install pays no extra query.

    /// Compute the proportional byte estimate for a single OTel hypertable
    /// attributed to `project_id`, using the same chunk-aware
    /// `hypertable_size()` formula as `get_storage_quota` — see that
    /// method's CORRECTNESS comment for why `pg_total_relation_size` on the
    /// hypertable root would be wrong here.
    ///
    /// `table` must be a fixed, code-controlled literal — one of
    /// `"otel_metrics"`, `"otel_spans"`, `"otel_log_events"` — never
    /// request/user input. Postgres cannot bind identifiers as query
    /// parameters (only values), so it is interpolated via `format!`; every
    /// call site in this crate passes a hardcoded string, so this is safe.
    pub(crate) async fn hypertable_bytes_for_project(
        &self,
        table: &str,
        project_id: i32,
    ) -> StorageResult<u64> {
        let sql = format!(
            r#"
            SELECT COALESCE((SELECT hypertable_size('{table}'::regclass) *
                LEAST(1.0, (SELECT COUNT(*) FROM {table} WHERE project_id = $1)::float /
                GREATEST(approximate_row_count('{table}'::regclass), 1)::float)
            ), 0)::bigint as total_bytes
            "#
        );

        let result = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                vec![project_id.into()],
            ))
            .await?;

        Ok(match result {
            Some(row) => row.try_get::<i64>("", "total_bytes").unwrap_or(0) as u64,
            None => 0,
        })
    }

    /// The project environment `environment_id` belongs to, or `None` when
    /// there is no such environment.
    pub(crate) async fn environment_project(
        &self,
        environment_id: i32,
    ) -> StorageResult<Option<i32>> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT project_id FROM environments WHERE id = $1",
                [environment_id.into()],
            ))
            .await?;
        Ok(row
            .map(|row| row.try_get::<i32>("", "project_id"))
            .transpose()?)
    }

    /// What selects environment `environment_id`'s spans in project
    /// `project_id`, for a backend that cannot join the Postgres
    /// `deployments` and `environments` tables (ClickHouse): the ids of the
    /// environment's deployments in the project, and the lowercased name
    /// and slug a span with no deployment carries as its
    /// `deployment_environment`. The same rule as [`environment_filter_sql`].
    /// An environment that is not one of the project's selects nothing: no
    /// deployments and no labels.
    pub(crate) async fn environment_span_scope(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> StorageResult<EnvironmentSpanScope> {
        let deployment_ids = self
            .db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id FROM deployments WHERE environment_id = $1 AND project_id = $2 \
                 ORDER BY id",
                [environment_id.into(), project_id.into()],
            ))
            .await?
            .iter()
            .map(|row| row.try_get::<i32>("", "id"))
            .collect::<Result<Vec<_>, _>>()?;
        let labels = match self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT lower(name) AS name, lower(slug) AS slug FROM environments \
                 WHERE id = $1 AND project_id = $2",
                [environment_id.into(), project_id.into()],
            ))
            .await?
        {
            Some(row) => {
                let mut labels = vec![row.try_get::<String>("", "name")?];
                let slug = row.try_get::<String>("", "slug")?;
                if !labels.contains(&slug) {
                    labels.push(slug);
                }
                labels
            }
            None => Vec::new(),
        };
        Ok(EnvironmentSpanScope {
            deployment_ids,
            labels,
        })
    }

    /// The configured per-project quota limit in bytes, if quota
    /// enforcement is enabled (`TEMPS_OTEL_QUOTA_GB` set). `None` means
    /// quota enforcement is off.
    ///
    /// Exposed so `ClickHouseOtelStorage` — which shares this same
    /// `TimescaleDbStorage` as its inner delegate — reads the one
    /// configured limit instead of parsing `TEMPS_OTEL_QUOTA_GB` a second
    /// time in a second place.
    pub(crate) fn quota_bytes_per_project(&self) -> Option<u64> {
        self.quota_bytes_per_project
    }
}

// ── LIKE pattern helpers ─────────────────────────────────────────────

// ── Metric query helpers ────────────────────────────────────────────────────

/// Build the shared WHERE clause + bound values for the metric queries.
///
/// Returns `(where_sql, values, next_param_idx)` where `next_param_idx` is
/// the first `$N` index NOT yet consumed.  The caller then appends its own
/// parameters (group_by keys, interval, limit) starting at that index.
///
/// Parameter binding order:
///   $1  = project_id
///   $2… = metric_name (optional), service_name (optional), metric_type
///          (optional), deployment_environment (optional), label_filter values
///          (optional), start_time (optional), end_time (optional)
fn build_metrics_where(query: &MetricQuery) -> (String, Vec<sea_orm::Value>, u32) {
    let mut where_clauses = vec!["project_id = $1".to_string()];
    let mut values: Vec<sea_orm::Value> = vec![query.project_id.into()];
    let mut param_idx = 2u32;

    if let Some(ref name) = query.metric_name {
        where_clauses.push(format!("metric_name = ${param_idx}"));
        values.push(name.clone().into());
        param_idx += 1;
    }
    if let Some(ref svc) = query.service_name {
        where_clauses.push(format!("service_name = ${param_idx}"));
        values.push(svc.clone().into());
        param_idx += 1;
    }
    if let Some(mt) = query.metric_type {
        where_clauses.push(format!("metric_type = ${param_idx}"));
        values.push(mt.to_string().into());
        param_idx += 1;
    }
    if let Some(ref env) = query.environment {
        where_clauses.push(format!("deployment_environment = ${param_idx}"));
        values.push(env.clone().into());
        param_idx += 1;
    }
    // label_filters: use JSONB containment @> so the GIN index applies.
    // Build one JSONB object from all (key, value) pairs; a key renamed by the
    // HTTP semantic conventions matches under either name (an OR of two
    // containments, still GIN-indexable).
    if !query.label_filters.is_empty() {
        // Construct the JSONB literal via jsonb_build_object($k1,$v1,$k2,$v2,…).
        let mut kv_params: Vec<String> = Vec::with_capacity(query.label_filters.len() * 2);
        for (k, v) in &query.label_filters {
            let key_param = param_idx;
            values.push(k.clone().into());
            let value_param = param_idx + 1;
            values.push(v.clone().into());
            param_idx += 2;
            match label_alias(k) {
                Some(alias) => where_clauses.push(format!(
                    "(attributes @> jsonb_build_object(${key_param}, ${value_param}) \
                      OR attributes @> jsonb_build_object('{alias}', ${value_param}))"
                )),
                None => {
                    kv_params.push(format!("${key_param}"));
                    kv_params.push(format!("${value_param}"));
                }
            }
        }
        if !kv_params.is_empty() {
            where_clauses.push(format!(
                "attributes @> jsonb_build_object({})",
                kv_params.join(", ")
            ));
        }
    }
    if let Some(start) = query.start_time {
        where_clauses.push(format!("timestamp >= ${param_idx}"));
        values.push(start.into());
        param_idx += 1;
    }
    if let Some(end) = query.end_time {
        where_clauses.push(format!("timestamp <= ${param_idx}"));
        values.push(end.into());
        param_idx += 1;
    }

    (where_clauses.join(" AND "), values, param_idx)
}

/// The value of label `key` (bound as `$param`), falling back to the name the
/// HTTP semantic conventions renamed it from or to ([`label_alias`]). An empty
/// value counts as absent, so it falls back to the alias like in ClickHouse
/// (whose map reads a missing key as `''`), and stays `''` only when neither
/// name has a value. The alias is a compile-time constant inside the
/// label-key allowlist.
fn pg_label_expr(param: u32, key: &str) -> String {
    match label_alias(key) {
        Some(alias) => format!(
            "COALESCE(NULLIF(attributes->>${param}, ''), attributes->>'{alias}', \
             attributes->>${param})"
        ),
        None => format!("attributes->>${param}"),
    }
}

/// One row of the DELTA histogram query: a (bucket, group, layout, has-sum)
/// sum of points, as the bucket, its group's label values and its summary.
fn delta_window_row(
    row: &sea_orm::QueryResult,
) -> Option<(DateTime<Utc>, Option<serde_json::Value>, HistogramSummary)> {
    let h = HistogramBucketRow {
        bucket: row.try_get("", "bucket").ok()?,
        series_values_json: row.try_get("", "series_values_json").ok().flatten(),
        hcount: row
            .try_get::<Option<i64>>("", "hcount")
            .ok()
            .flatten()
            .unwrap_or(0),
        hsum: row
            .try_get::<Option<f64>>("", "hsum")
            .ok()
            .flatten()
            .unwrap_or(0.0),
        hmin: row.try_get("", "hmin").ok().flatten(),
        hmax: row.try_get("", "hmax").ok().flatten(),
        hbuckets: row.try_get("", "hbuckets").ok().flatten(),
    };
    let bounds_text: String = row.try_get("", "bounds_key").ok()?;
    let bounds: Vec<f64> = serde_json::from_str(&bounds_text).ok()?;
    let bucket_counts = parse_jsonb_u64_array(h.hbuckets.as_ref())?;
    // Points that omitted their sum (optional in OTLP) are a row of their
    // own: their sum is estimated from their buckets instead of being read
    // as zero.
    let has_sum = row.try_get::<bool>("", "has_sum").unwrap_or(true);
    let sum = if has_sum {
        h.hsum
    } else {
        estimate_sum_within(&bounds, &bucket_counts, h.hmin, h.hmax)
    };
    let summary = HistogramSummary {
        count: u64::try_from(h.hcount).unwrap_or(0),
        sum,
        min: h.hmin,
        max: h.hmax,
        bounds,
        bucket_counts,
    };
    Some((h.bucket, h.series_values_json, summary))
}

/// Canonical string key for the series-values JSON (used as a HashMap key).
/// `None` / `Null` → empty string (ungrouped series).
fn series_json_key(val: &Option<serde_json::Value>) -> String {
    match val {
        Some(v) if !v.is_null() => v.to_string(),
        _ => String::new(),
    }
}

/// Decode a nullable JSONB column containing `[1, 2, …]` into `Vec<u64>`.
fn parse_jsonb_u64_array(val: Option<&serde_json::Value>) -> Option<Vec<u64>> {
    let arr = val?.as_array()?;
    let result: Option<Vec<u64>> = arr
        .iter()
        .map(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().map(|i| i as u64))
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .collect();
    result
}

// ── Like-pattern helpers ────────────────────────────────────────────────────

/// Whether a trace query needs a span-level filter the pre-aggregated
/// `otel_trace_summaries` table can't satisfy, forcing the slower
/// `GROUP BY trace_id` fallback over the spans hypertable.
///
/// Two filters are span-level:
/// - `attributes`: per-span JSONB (e.g. GenAI `gen_ai.system`). The summary
///   row has no attributes, so this must scan spans.
/// - `name_pattern`: the spans path matches *any* span name in the trace,
///   while the summary only knows the root span name. To preserve the exact
///   any-span semantics, route name-pattern queries through the fallback too.
///
/// Everything else (project, time window, service, deployment, environment,
/// status, min-duration, trace_id) maps to indexed summary columns and takes
/// the fast path.
fn needs_span_level_filter(query: &TraceQuery) -> bool {
    let has_attributes = query.attributes.as_ref().is_some_and(|a| !a.is_empty());
    let has_name_pattern = query.name_pattern.as_ref().is_some_and(|p| !p.is_empty());
    has_attributes || has_name_pattern
}

/// Parse the canonical span-kind text stored in `otel_spans.kind` /
/// `otel_trace_summaries.kind` (uppercase, e.g. `"SERVER"`, written by
/// `SpanKind::to_string`) back into a [`SpanKind`]. Unknown values fall back to
/// `Internal`.
///
/// NOTE: the previous trace-summary read path matched capitalized variants
/// (`"Server"`, `"Client"`, …) which never matched the uppercase stored
/// values, so every trace's kind silently collapsed to `Internal`. This parser
/// matches the actually-stored uppercase form and fixes that.
fn parse_span_kind(kind_str: &str) -> crate::types::SpanKind {
    match kind_str {
        "SERVER" => crate::types::SpanKind::Server,
        "CLIENT" => crate::types::SpanKind::Client,
        "PRODUCER" => crate::types::SpanKind::Producer,
        "CONSUMER" => crate::types::SpanKind::Consumer,
        "UNSPECIFIED" => crate::types::SpanKind::Unspecified,
        _ => crate::types::SpanKind::Internal,
    }
}

// ── Span-stats helpers ──────────────────────────────────────────────────────

/// Build the shared WHERE clause and bound parameters for the span-stats
/// list/count queries. Returns `(where_sql, values, next_param_idx)`.
///
/// The list and count queries MUST use this same builder: a filter applied to
/// one but not the other produces a total that disagrees with the rows, and
/// pagination silently loses or repeats operations.
fn build_span_stats_filters(query: &SpanStatsQuery) -> (String, Vec<sea_orm::Value>, u32) {
    // `= ANY($1)` keeps the (project_id, start_time) index usable for the
    // multi-project case instead of degenerating into a sequential scan.
    let project_ids: Vec<i32> = query.project_ids.clone();
    let mut where_clauses = vec![
        "s.project_id = ANY($1)".to_string(),
        "s.start_time >= $2".to_string(),
        "s.start_time <= $3".to_string(),
    ];
    let mut values: Vec<sea_orm::Value> = vec![
        project_ids.into(),
        query.start_time.into(),
        query.end_time.into(),
    ];
    let mut param_idx = 4u32;

    if let Some(ref svc) = query.service_name {
        where_clauses.push(format!("s.service_name = ${param_idx}"));
        values.push(svc.clone().into());
        param_idx += 1;
    }
    if let Some(ref name) = query.span_name {
        where_clauses.push(format!("s.name = ${param_idx}"));
        values.push(name.clone().into());
        param_idx += 1;
    }
    if let Some(ref pattern) = query.name_pattern {
        where_clauses.push(format!("s.name ILIKE ${param_idx}"));
        values.push(format!("%{}%", escape_like(pattern)).into());
        param_idx += 1;
    }
    if let Some(kind) = query.kind {
        where_clauses.push(format!("s.kind = ${param_idx}"));
        values.push(kind.to_string().into());
        param_idx += 1;
    }
    if let Some(status) = query.status {
        where_clauses.push(format!("s.status_code = ${param_idx}"));
        values.push(status.to_string().into());
        param_idx += 1;
    }
    if let Some(min_dur) = query.min_duration_ms {
        where_clauses.push(format!("s.duration_ms >= ${param_idx}"));
        values.push(min_dur.into());
        param_idx += 1;
    }
    if let Some(deployment_id) = query.deployment_id {
        where_clauses.push(format!("s.deployment_id = ${param_idx}"));
        values.push(deployment_id.into());
        param_idx += 1;
    }
    if let Some(environment_id) = query.environment_id {
        // Subqueries rather than a JOIN: joining `deployments` before the
        // GROUP BY would multiply span rows and corrupt every aggregate.
        where_clauses.push(environment_filter_sql("s.", param_idx));
        values.push(environment_id.into());
        param_idx += 1;
    }
    if let Some(ref attrs) = query.attributes {
        for (key, value) in attrs {
            where_clauses.push(format!(
                "s.attributes->>${}::text = ${}",
                param_idx,
                param_idx + 1
            ));
            values.push(key.clone().into());
            values.push(value.clone().into());
            param_idx += 2;
        }
    }

    (where_clauses.join(" AND "), values, param_idx)
}

/// The SQL expression a span-stats sort field orders by.
///
/// Written as aggregate expressions rather than SELECT aliases so PostgreSQL
/// resolves them against the grouped set regardless of the projection. The
/// ratio fields guard their denominators: an operation whose spans all record
/// 0ms would otherwise divide by zero and abort the whole query.
fn span_stats_order_expr(field: crate::types::SpanStatsSortField) -> &'static str {
    use crate::types::SpanStatsSortField as F;
    match field {
        F::TotalDurationMs => "SUM(s.duration_ms)",
        F::P50DurationMs => "percentile_cont(0.50) WITHIN GROUP (ORDER BY s.duration_ms)",
        F::P95DurationMs => "percentile_cont(0.95) WITHIN GROUP (ORDER BY s.duration_ms)",
        F::P99DurationMs => "percentile_cont(0.99) WITHIN GROUP (ORDER BY s.duration_ms)",
        F::MaxDurationMs => "MAX(s.duration_ms)",
        F::AvgDurationMs => "AVG(s.duration_ms)",
        F::StddevDurationMs => "COALESCE(STDDEV_SAMP(s.duration_ms), 0)",
        F::Count => "COUNT(*)",
        F::ErrorCount => "COUNT(*) FILTER (WHERE s.status_code = 'ERROR')",
        F::ErrorRate => {
            "COUNT(*) FILTER (WHERE s.status_code = 'ERROR')::double precision \
                         / NULLIF(COUNT(*), 0)"
        }
        F::CoefficientOfVariation => {
            "COALESCE(STDDEV_SAMP(s.duration_ms), 0) / NULLIF(AVG(s.duration_ms), 0)"
        }
        F::TailRatio => {
            "percentile_cont(0.99) WITHIN GROUP (ORDER BY s.duration_ms) \
             / NULLIF(percentile_cont(0.50) WITHIN GROUP (ORDER BY s.duration_ms), 0)"
        }
    }
}

/// Convert one span-stats result row into a [`SpanStats`].
///
/// Returns `None` for a row missing a required column, matching the read paths
/// elsewhere in this backend: one malformed row is skipped rather than failing
/// the whole report.
fn parse_span_stats_row(
    row: &sea_orm::QueryResult,
    apdex_threshold_ms: Option<f64>,
) -> Option<SpanStats> {
    let project_id: i32 = row.try_get("", "project_id").ok()?;
    let service_name: String = row.try_get("", "service_name").ok()?;
    let span_name: String = row.try_get("", "span_name").ok()?;
    let kind_str: String = row.try_get("", "kind").ok()?;
    let count: i64 = row.try_get("", "span_count").ok()?;
    let error_count: i64 = row.try_get("", "error_count").ok()?;
    let total_duration_ms: f64 = row.try_get("", "total_duration_ms").unwrap_or(0.0);
    let min_duration_ms: f64 = row.try_get("", "min_duration_ms").unwrap_or(0.0);
    let max_duration_ms: f64 = row.try_get("", "max_duration_ms").unwrap_or(0.0);
    let avg_duration_ms: f64 = row.try_get("", "avg_duration_ms").unwrap_or(0.0);
    let stddev_duration_ms: f64 = row.try_get("", "stddev_duration_ms").unwrap_or(0.0);
    let p50_duration_ms: f64 = row.try_get("", "p50_duration_ms").unwrap_or(0.0);
    let p95_duration_ms: f64 = row.try_get("", "p95_duration_ms").unwrap_or(0.0);
    let p99_duration_ms: f64 = row.try_get("", "p99_duration_ms").unwrap_or(0.0);
    let last_seen: DateTime<Utc> = row.try_get("", "last_seen").ok()?;
    let apdex = apdex_threshold_ms.map(|threshold_ms| crate::types::ApdexCounts {
        threshold_ms,
        satisfied: row.try_get("", "satisfied_count").unwrap_or(0),
        tolerating: row.try_get("", "tolerating_count").unwrap_or(0),
    });

    Some(crate::types::build_span_stats(
        crate::types::SpanStatsGroup {
            project_id,
            service_name,
            span_name,
            kind: parse_span_kind(&kind_str),
            count,
            error_count,
        },
        crate::types::SpanDurationStats {
            total_ms: total_duration_ms,
            min_ms: min_duration_ms,
            max_ms: max_duration_ms,
            avg_ms: avg_duration_ms,
            stddev_ms: stddev_duration_ms,
            p50_ms: p50_duration_ms,
            p95_ms: p95_duration_ms,
            p99_ms: p99_duration_ms,
        },
        last_seen,
        apdex,
    ))
}

/// One trace's worth of aggregates folded from a span batch, ready to upsert
/// into `otel_trace_summaries`. Until a root span arrives, the identity fields
/// describe the longest child span in the batch so rootless traces still have
/// a useful name and service in list views.
#[derive(Debug, Clone, PartialEq)]
struct TraceDelta {
    project_id: i32,
    trace_id: String,
    /// Earliest span start seen in this batch for the trace.
    start_time: DateTime<Utc>,
    /// Latest span start seen in this batch for summary retention.
    last_span_start_time: DateTime<Utc>,
    /// Longest span duration seen in this batch for the trace.
    max_duration_ms: f64,
    span_count: i64,
    error_count: i64,
    root_span_name: Option<String>,
    root_service_name: Option<String>,
    root_kind: Option<String>,
    root_env: Option<String>,
    root_deployment_id: Option<i32>,
    has_root: bool,
    /// Used only while folding to choose a deterministic rootless fallback.
    identity_duration_ms: f64,
    identity_span_id: String,
}

/// Fold a span batch into one [`TraceDelta`] per distinct `(project_id,
/// trace_id)`. Pure (no I/O) so the aggregation semantics can be unit-tested
/// without a database.
///
/// Semantics, matching the `ON CONFLICT DO UPDATE` in `upsert_trace_summaries`:
/// - `span_count` / `error_count` count this batch's spans (accumulated into
///   the stored totals on upsert).
/// - `start_time` is the MIN and `max_duration_ms` the MAX across the batch
///   (combined with the stored row via LEAST/GREATEST on upsert).
/// - The first root span encountered (parent_span_id IS NULL) sets the root
///   identity fields; later spans never overwrite them within the batch. Until
///   then, the longest child supplies the identity, with `span_id` as a stable
///   tie-breaker both within and across ingest batches.
///
/// Output order is deterministic (sorted by `(project_id, trace_id)`) so the
/// generated multi-row INSERT and tests are stable.
fn fold_trace_deltas(spans: &[SpanRecord]) -> Vec<TraceDelta> {
    use std::collections::HashMap;

    let mut by_trace: HashMap<(i32, String), TraceDelta> = HashMap::new();

    for s in spans {
        let is_error = matches!(s.status_code, SpanStatusCode::Error);
        let is_root = s.parent_span_id.is_none();
        let key = (s.project_id, s.trace_id.clone());

        let entry = by_trace.entry(key).or_insert_with(|| TraceDelta {
            project_id: s.project_id,
            trace_id: s.trace_id.clone(),
            start_time: s.start_time,
            last_span_start_time: s.start_time,
            max_duration_ms: 0.0,
            span_count: 0,
            error_count: 0,
            root_span_name: None,
            root_service_name: None,
            root_kind: None,
            root_env: None,
            root_deployment_id: None,
            has_root: false,
            identity_duration_ms: f64::NEG_INFINITY,
            identity_span_id: String::new(),
        });

        entry.span_count += 1;
        if is_error {
            entry.error_count += 1;
        }
        if s.start_time < entry.start_time {
            entry.start_time = s.start_time;
        }
        if s.start_time > entry.last_span_start_time {
            entry.last_span_start_time = s.start_time;
        }
        if s.duration_ms > entry.max_duration_ms {
            entry.max_duration_ms = s.duration_ms;
        }
        let should_use_fallback = !entry.has_root
            && !is_root
            && (entry.root_span_name.is_none()
                || s.duration_ms > entry.identity_duration_ms
                || (s.duration_ms == entry.identity_duration_ms
                    && s.span_id < entry.identity_span_id));
        if is_root && !entry.has_root {
            // First root span in this batch wins the trace's identity.
            entry.has_root = true;
            entry.root_span_name = Some(s.name.clone());
            entry.root_service_name = Some(s.resource.service_name.clone());
            entry.root_kind = Some(s.kind.to_string());
            entry.root_env = s.resource.deployment_environment.clone();
            entry.root_deployment_id = s.deployment_id;
            entry.identity_duration_ms = s.duration_ms;
            entry.identity_span_id = s.span_id.clone();
        } else if should_use_fallback {
            entry.root_span_name = Some(s.name.clone());
            entry.root_service_name = Some(s.resource.service_name.clone());
            entry.root_kind = Some(s.kind.to_string());
            entry.root_env = s.resource.deployment_environment.clone();
            entry.root_deployment_id = s.deployment_id;
            entry.identity_duration_ms = s.duration_ms;
            entry.identity_span_id = s.span_id.clone();
        }
    }

    let mut deltas: Vec<TraceDelta> = by_trace.into_values().collect();
    deltas.sort_by(|a, b| {
        a.project_id
            .cmp(&b.project_id)
            .then_with(|| a.trace_id.cmp(&b.trace_id))
    });
    deltas
}

// ── Row parsers ─────────────────────────────────────────────────────

fn parse_span_row(row: &sea_orm::QueryResult) -> Result<SpanRecord, OtelError> {
    let attrs_json: serde_json::Value = row.try_get("", "attributes").unwrap_or_default();
    let events_json: serde_json::Value = row.try_get("", "events").unwrap_or_default();

    let attributes: std::collections::BTreeMap<String, String> =
        serde_json::from_value(attrs_json).unwrap_or_default();
    let events: Vec<SpanEvent> = serde_json::from_value(events_json).unwrap_or_default();

    let status_str: String = row.try_get("", "status_code").unwrap_or_default();
    let status_code = match status_str.as_str() {
        "OK" => SpanStatusCode::Ok,
        "ERROR" => SpanStatusCode::Error,
        _ => SpanStatusCode::Unset,
    };

    let kind_str: String = row.try_get("", "kind").unwrap_or_default();
    let kind = match kind_str.as_str() {
        "INTERNAL" => SpanKind::Internal,
        "SERVER" => SpanKind::Server,
        "CLIENT" => SpanKind::Client,
        "PRODUCER" => SpanKind::Producer,
        "CONSUMER" => SpanKind::Consumer,
        _ => SpanKind::Unspecified,
    };

    Ok(SpanRecord {
        ingest_identity: None,
        project_id: row.try_get("", "project_id").unwrap_or(0),
        deployment_id: row.try_get("", "deployment_id").ok(),
        resource: ResourceInfo {
            service_name: row.try_get("", "service_name").unwrap_or_default(),
            service_version: row.try_get("", "service_version").ok(),
            deployment_environment: row.try_get("", "deployment_environment").ok(),
            attributes: std::collections::BTreeMap::new(),
        },
        trace_id: row.try_get("", "trace_id").unwrap_or_default(),
        span_id: row.try_get("", "span_id").unwrap_or_default(),
        parent_span_id: row.try_get("", "parent_span_id").ok(),
        name: row.try_get("", "name").unwrap_or_default(),
        kind,
        start_time: row.try_get("", "start_time").unwrap_or_default(),
        end_time: row.try_get("", "end_time").unwrap_or_default(),
        duration_ms: row.try_get("", "duration_ms").unwrap_or(0.0),
        status_code,
        status_message: row.try_get("", "status_message").unwrap_or_default(),
        attributes,
        events,
    })
}

/// How long grouping one workload's destinations may take.
const LOG_DESTINATIONS_TIMEOUT_SECS: u32 = 10;

/// The `WHERE` clause of a log query, its bound values, and the next free
/// parameter index. Shared by the query and its count so both always apply
/// exactly the same filters.
fn log_filter(query: &LogQuery) -> StorageResult<(String, Vec<sea_orm::Value>, u32)> {
    // A workload's records are read by the workload columns, which only the
    // platform fills, and within the project, whatever its id (a request
    // naming project 0 or a negative one finds nothing, never everything).
    // Only a caller that authorized the workload itself reads its records
    // in any project. Everything else is read by project.
    let (mut where_clauses, mut values, mut param_idx) = match query.workload {
        Some(workload) if !query.workload_in_any_project => (
            vec![
                "workload_kind = $1".to_string(),
                "workload_id = $2".to_string(),
                "project_id = $3".to_string(),
            ],
            vec![
                sea_orm::Value::from(workload.kind.as_str().to_string()),
                workload.id.into(),
                sea_orm::Value::from(query.project_id),
            ],
            4u32,
        ),
        Some(workload) => (
            vec![
                "workload_kind = $1".to_string(),
                "workload_id = $2".to_string(),
            ],
            vec![
                sea_orm::Value::from(workload.kind.as_str().to_string()),
                workload.id.into(),
            ],
            3u32,
        ),
        None => (
            vec!["project_id = $1".to_string()],
            vec![sea_orm::Value::from(query.project_id)],
            2u32,
        ),
    };
    if let Some(environment_id) = query.environment_id {
        // Qualified, so the project inside the predicate's subqueries is the
        // log row's, not the environment's.
        where_clauses.push(log_environment_filter_sql(param_idx));
        values.push(environment_id.into());
        param_idx += 1;
    }
    if let Some(sev) = query.severity {
        where_clauses.push(format!("severity = ${}", param_idx));
        values.push(sev.to_string().into());
        param_idx += 1;
    }
    if let Some(ref svc) = query.service_name {
        where_clauses.push(format!("service_name = ${}", param_idx));
        values.push(svc.clone().into());
        param_idx += 1;
    }
    if let Some(ref search) = query.search {
        where_clauses.push(format!("body ILIKE ${}", param_idx));
        values.push(format!("%{}%", search).into());
        param_idx += 1;
    }
    if let Some(ref tid) = query.trace_id {
        where_clauses.push(format!("trace_id = ${}", param_idx));
        values.push(tid.clone().into());
        param_idx += 1;
    }
    if let Some(start) = query.start_time {
        where_clauses.push(format!("timestamp >= ${}", param_idx));
        values.push(start.into());
        param_idx += 1;
    }
    if let Some(end) = query.end_time {
        where_clauses.push(format!("timestamp <= ${}", param_idx));
        values.push(end.into());
        param_idx += 1;
    }

    if let Some(filter) = &query.attribute_filter {
        filter.validate()?;
        let key_param = param_idx;
        values.push(filter.key.clone().into());
        param_idx += 1;
        if let Some(ty) = filter.ty {
            where_clauses.push(format!(
                "attribute_types->>${key_param}::text = ${param_idx}"
            ));
            values.push(ty.as_str().into());
            param_idx += 1;
        }
        let operator = filter.operator.sql();
        if filter.ty.is_some_and(LogAttributeType::is_numeric) {
            where_clauses.push(format!("temps_log_numeric(attributes->>${key_param}::text) {operator} temps_log_numeric(${param_idx}::text)"));
        } else {
            where_clauses.push(format!(
                "attributes->>${key_param}::text {operator} ${param_idx}::text"
            ));
        }
        values.push(filter.value.clone().into());
        param_idx += 1;
    }

    Ok((where_clauses.join(" AND "), values, param_idx))
}

/// The workload a stored record is about, when the platform observed it for
/// one. A kind this build does not know reads as no workload.
fn log_row_workload(row: &sea_orm::QueryResult) -> Option<temps_workload::WorkloadRef> {
    let kind = row
        .try_get::<Option<String>>("", "workload_kind")
        .ok()
        .flatten()?;
    let id = row
        .try_get::<Option<i64>>("", "workload_id")
        .ok()
        .flatten()?;
    Some(temps_workload::WorkloadRef::new(kind.parse().ok()?, id))
}

fn parse_log_row(row: &sea_orm::QueryResult) -> Result<LogRecord, OtelError> {
    let attrs_json: serde_json::Value = row.try_get("", "attributes").unwrap_or_default();
    let attributes: std::collections::BTreeMap<String, String> =
        serde_json::from_value(attrs_json).unwrap_or_default();

    let severity_str: String = row.try_get("", "severity").unwrap_or_default();
    let severity = match severity_str.as_str() {
        "TRACE" => LogSeverity::Trace,
        "DEBUG" => LogSeverity::Debug,
        "INFO" => LogSeverity::Info,
        "WARN" => LogSeverity::Warn,
        "ERROR" => LogSeverity::Error,
        "FATAL" => LogSeverity::Fatal,
        _ => LogSeverity::Info,
    };

    Ok(LogRecord {
        ingest_identity: None,
        workload: log_row_workload(row),
        attribute_types: serde_json::from_value(
            row.try_get("", "attribute_types").unwrap_or_default(),
        )
        .unwrap_or_default(),
        project_id: row.try_get::<Option<i32>>("", "project_id").ok().flatten(),
        deployment_id: row.try_get("", "deployment_id").ok(),
        resource: ResourceInfo {
            service_name: row.try_get("", "service_name").unwrap_or_default(),
            service_version: row.try_get("", "service_version").ok(),
            deployment_environment: row.try_get("", "deployment_environment").ok(),
            attributes: std::collections::BTreeMap::new(),
        },
        timestamp: row.try_get("", "timestamp").unwrap_or_default(),
        observed_timestamp: row.try_get("", "observed_timestamp").unwrap_or_default(),
        severity,
        severity_text: row.try_get("", "severity_text").unwrap_or_default(),
        body: row.try_get("", "body").unwrap_or_default(),
        trace_id: row.try_get("", "trace_id").ok(),
        span_id: row.try_get("", "span_id").ok(),
        attributes,
    })
}

fn parse_insight_row(row: &sea_orm::QueryResult) -> Result<Insight, OtelError> {
    let anomaly_ids_json: serde_json::Value = row.try_get("", "anomaly_ids").unwrap_or_default();
    let anomaly_ids: Vec<i64> = serde_json::from_value(anomaly_ids_json).unwrap_or_default();

    let severity_str: String = row.try_get("", "severity").unwrap_or_default();
    let severity = match severity_str.as_str() {
        "critical" => InsightSeverity::Critical,
        "high" => InsightSeverity::High,
        "medium" => InsightSeverity::Medium,
        _ => InsightSeverity::Low,
    };

    let status_str: String = row.try_get("", "status").unwrap_or_default();
    let status = match status_str.as_str() {
        "resolved" => InsightStatus::Resolved,
        _ => InsightStatus::Active,
    };

    Ok(Insight {
        id: row.try_get("", "id").unwrap_or(0),
        project_id: row.try_get("", "project_id").unwrap_or(0),
        environment: row.try_get("", "environment").ok(),
        service_name: row.try_get("", "service_name").unwrap_or_default(),
        severity,
        status,
        title: row.try_get("", "title").unwrap_or_default(),
        description: row.try_get("", "description").unwrap_or_default(),
        metric_name: row.try_get("", "metric_name").ok(),
        correlated_deploy_id: row.try_get("", "correlated_deploy_id").ok(),
        anomaly_ids,
        started_at: row.try_get("", "started_at").unwrap_or_default(),
        resolved_at: row.try_get("", "resolved_at").ok(),
        created_at: row.try_get("", "created_at").unwrap_or_default(),
        updated_at: row.try_get("", "updated_at").unwrap_or_default(),
    })
}

fn parse_health_summary_row(row: &sea_orm::QueryResult) -> Result<HealthSummary, OtelError> {
    let status_str: String = row.try_get("", "status").unwrap_or_default();
    let status = match status_str.as_str() {
        "healthy" => HealthStatus::Healthy,
        "degraded" => HealthStatus::Degraded,
        "down" => HealthStatus::Down,
        _ => HealthStatus::Unknown,
    };

    Ok(HealthSummary {
        project_id: row.try_get("", "project_id").unwrap_or(0),
        environment_id: row.try_get("", "environment_id").ok(),
        service_name: row.try_get("", "service_name").unwrap_or_default(),
        status,
        uptime_pct: row.try_get("", "uptime_pct").unwrap_or(0.0),
        error_rate: row.try_get("", "error_rate").unwrap_or(0.0),
        p95_latency_ms: row.try_get("", "p95_latency_ms").unwrap_or(0.0),
        cpu_usage_pct: row.try_get("", "cpu_usage_pct").unwrap_or(0.0),
        memory_usage_pct: row.try_get("", "memory_usage_pct").unwrap_or(0.0),
        last_deploy_id: row.try_get("", "last_deploy_id").ok(),
        last_deploy_at: row.try_get("", "last_deploy_at").ok(),
        computed_at: row.try_get("", "computed_at").unwrap_or_default(),
    })
}

// ── Fixed-shape batch inserts ───────────────────────────────────────
//
// Every batch writer below sends its rows as ONE `jsonb` parameter
// ([`JsonRowsInsert`]), so the SQL text is the same whatever the batch size
// and each pooled connection prepares and caches it once. A multi-row
// `VALUES ($1, ..), ($32, ..)` statement is different SQL per row count, and
// every distinct text stays cached per connection with its parameter types
// and buffers, which grew the server's memory by hundreds of megabytes.

/// Columns of one `otel_metrics` row (17 legacy + 14 full-fidelity).
const METRIC_INSERT_COLUMNS: [&str; 31] = [
    "project_id",
    "deployment_id",
    "service_name",
    "service_version",
    "deployment_environment",
    "metric_name",
    "metric_type",
    "unit",
    "timestamp",
    "value",
    "histogram_count",
    "histogram_sum",
    "histogram_min",
    "histogram_max",
    "histogram_bounds",
    "histogram_bucket_counts",
    "attributes",
    "start_time",
    "temporality",
    "is_monotonic",
    "flags",
    "description",
    "exp_scale",
    "exp_zero_count",
    "exp_zero_threshold",
    "exp_positive_offset",
    "exp_positive_counts",
    "exp_negative_offset",
    "exp_negative_counts",
    "summary_quantiles",
    "exemplars",
];

/// Columns of one `otel_spans` row: the span, then the 20 facet slots.
const SPAN_INSERT_COLUMNS: [&str; 37] = [
    "project_id",
    "deployment_id",
    "service_name",
    "service_version",
    "deployment_environment",
    "trace_id",
    "span_id",
    "parent_span_id",
    "name",
    "kind",
    "start_time",
    "end_time",
    "duration_ms",
    "status_code",
    "status_message",
    "attributes",
    "events",
    "facet_attr_1",
    "facet_attr_2",
    "facet_attr_3",
    "facet_attr_4",
    "facet_attr_5",
    "facet_attr_6",
    "facet_attr_7",
    "facet_attr_8",
    "facet_attr_9",
    "facet_attr_10",
    "facet_attr_11",
    "facet_attr_12",
    "facet_attr_13",
    "facet_attr_14",
    "facet_attr_15",
    "facet_attr_16",
    "facet_attr_17",
    "facet_attr_18",
    "facet_attr_19",
    "facet_attr_20",
];

/// Columns of one `otel_trace_summaries` delta. `last_seen` is left to its
/// `DEFAULT now()`.
const TRACE_SUMMARY_COLUMNS: [&str; 14] = [
    "project_id",
    "trace_id",
    "identity_span_id",
    "root_span_name",
    "service_name",
    "kind",
    "deployment_environment",
    "deployment_id",
    "start_time",
    "last_span_start_time",
    "duration_ms",
    "span_count",
    "error_count",
    "has_root",
];

/// Columns of one `otel_log_events` row.
const LOG_INSERT_COLUMNS: [&str; 16] = [
    "project_id",
    "deployment_id",
    "service_name",
    "service_version",
    "deployment_environment",
    "timestamp",
    "observed_timestamp",
    "severity",
    "severity_text",
    "body",
    "trace_id",
    "span_id",
    "attributes",
    "attribute_types",
    "workload_kind",
    "workload_id",
];

type BatchInsert = LazyLock<Result<JsonRowsInsert, JsonRowsInsertError>>;

static METRIC_INSERT: BatchInsert =
    LazyLock::new(|| JsonRowsInsert::new("otel_metrics", &[], &METRIC_INSERT_COLUMNS));
static SPAN_INSERT: BatchInsert =
    LazyLock::new(|| JsonRowsInsert::new("otel_spans", &[], &SPAN_INSERT_COLUMNS));
static LOG_INSERT: BatchInsert =
    LazyLock::new(|| JsonRowsInsert::new("otel_log_events", &[], &LOG_INSERT_COLUMNS));

/// The running-aggregate upsert of trace summaries.
///
/// The root fields are coalesced on conflict so they're only set when this
/// batch carries a root (EXCLUDED.has_root). Once a row has a root, a
/// rootless later batch (has_root = false) keeps the stored values.
static TRACE_SUMMARY_UPSERT: BatchInsert = LazyLock::new(|| {
    JsonRowsInsert::new("otel_trace_summaries", &[], &TRACE_SUMMARY_COLUMNS).map(|insert| {
        insert.with_suffix(
            "ON CONFLICT (project_id, trace_id) DO UPDATE SET
                            span_count  = otel_trace_summaries.span_count + EXCLUDED.span_count,
                            error_count = otel_trace_summaries.error_count + EXCLUDED.error_count,
                            start_time  = LEAST(otel_trace_summaries.start_time, EXCLUDED.start_time),
                            last_span_start_time = GREATEST(otel_trace_summaries.last_span_start_time, EXCLUDED.last_span_start_time),
                            duration_ms = GREATEST(otel_trace_summaries.duration_ms, EXCLUDED.duration_ms),
                            last_seen   = now(),
                            -- Identity: a root always replaces a fallback. Until a root
                            -- arrives, keep the identity of the longest span seen so a
                            -- rootless trace remains useful in list views.
                            has_root       = otel_trace_summaries.has_root OR EXCLUDED.has_root,
                            root_span_name = CASE WHEN NOT otel_trace_summaries.has_root AND
                                                       (EXCLUDED.has_root OR EXCLUDED.duration_ms > otel_trace_summaries.duration_ms OR
                                                        (EXCLUDED.duration_ms = otel_trace_summaries.duration_ms AND EXCLUDED.identity_span_id < otel_trace_summaries.identity_span_id) OR
                                                        otel_trace_summaries.root_span_name = '')
                                                  THEN EXCLUDED.root_span_name ELSE otel_trace_summaries.root_span_name END,
                            service_name   = CASE WHEN NOT otel_trace_summaries.has_root AND
                                                       (EXCLUDED.has_root OR EXCLUDED.duration_ms > otel_trace_summaries.duration_ms OR
                                                        (EXCLUDED.duration_ms = otel_trace_summaries.duration_ms AND EXCLUDED.identity_span_id < otel_trace_summaries.identity_span_id) OR
                                                        otel_trace_summaries.root_span_name = '')
                                                  THEN EXCLUDED.service_name ELSE otel_trace_summaries.service_name END,
                            kind           = CASE WHEN NOT otel_trace_summaries.has_root AND
                                                       (EXCLUDED.has_root OR EXCLUDED.duration_ms > otel_trace_summaries.duration_ms OR
                                                        (EXCLUDED.duration_ms = otel_trace_summaries.duration_ms AND EXCLUDED.identity_span_id < otel_trace_summaries.identity_span_id) OR
                                                        otel_trace_summaries.root_span_name = '')
                                                  THEN EXCLUDED.kind ELSE otel_trace_summaries.kind END,
                            deployment_environment = CASE WHEN NOT otel_trace_summaries.has_root AND
                                                       (EXCLUDED.has_root OR EXCLUDED.duration_ms > otel_trace_summaries.duration_ms OR
                                                        (EXCLUDED.duration_ms = otel_trace_summaries.duration_ms AND EXCLUDED.identity_span_id < otel_trace_summaries.identity_span_id) OR
                                                        otel_trace_summaries.root_span_name = '')
                                                  THEN EXCLUDED.deployment_environment ELSE otel_trace_summaries.deployment_environment END,
                            deployment_id  = CASE WHEN NOT otel_trace_summaries.has_root AND
                                                       (EXCLUDED.has_root OR EXCLUDED.duration_ms > otel_trace_summaries.duration_ms OR
                                                        (EXCLUDED.duration_ms = otel_trace_summaries.duration_ms AND EXCLUDED.identity_span_id < otel_trace_summaries.identity_span_id) OR
                                                        otel_trace_summaries.root_span_name = '')
                                                  THEN EXCLUDED.deployment_id ELSE otel_trace_summaries.deployment_id END,
                            identity_span_id = CASE WHEN NOT otel_trace_summaries.has_root AND
                                                       (EXCLUDED.has_root OR EXCLUDED.duration_ms > otel_trace_summaries.duration_ms OR
                                                        (EXCLUDED.duration_ms = otel_trace_summaries.duration_ms AND EXCLUDED.identity_span_id < otel_trace_summaries.identity_span_id) OR
                                                        otel_trace_summaries.root_span_name = '')
                                                  THEN EXCLUDED.identity_span_id ELSE otel_trace_summaries.identity_span_id END",
        )
    })
});

/// The statement inserting `rows` (one value per column the insert was
/// built with, in order) through `insert`.
fn json_rows_statement(
    insert: &BatchInsert,
    rows: &[Vec<sea_orm::Value>],
) -> Result<Statement, sea_orm::DbErr> {
    let insert = insert.as_ref().map_err(|error| {
        sea_orm::DbErr::Custom(format!("OTEL batch insert could not be built: {error}"))
    })?;
    insert
        .statement_from_values(Vec::new(), rows)
        .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))
}

/// A map column as a JSON object. Serializing a map cannot fail; if it ever
/// did, the row keeps an empty object rather than a JSON `null`, which the
/// batch insert refuses because it would be stored as SQL `NULL`.
fn json_object<T: serde::Serialize>(map: &T) -> serde_json::Value {
    serde_json::to_value(map)
        .ok()
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()))
}

/// A list column as a JSON array, on the same terms as [`json_object`].
fn json_array<T: serde::Serialize>(list: &[T]) -> serde_json::Value {
    serde_json::to_value(list)
        .ok()
        .filter(serde_json::Value::is_array)
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()))
}

/// Rows per metric insert statement. The statement text no longer depends
/// on it; it bounds one statement's payload and how much one failure rolls
/// back.
pub(crate) const METRIC_ROWS_PER_STATEMENT: usize = 2_000;

/// Records per log insert statement, bounding one statement's payload.
pub(crate) const LOG_ROWS_PER_STATEMENT: usize = 4_000;

/// `records` by project, the layout of the archive, and how many have no
/// project: those the platform observed about a workload without one stay
/// in the queryable store only, for its retention period, and are not
/// counted as archived.
fn archivable_logs(
    records: Vec<LogRecord>,
) -> (std::collections::HashMap<i32, Vec<LogRecord>>, u64) {
    let mut by_project: std::collections::HashMap<i32, Vec<LogRecord>> =
        std::collections::HashMap::new();
    let mut unowned = 0u64;
    for record in records {
        match record.project_id {
            Some(project_id) => by_project.entry(project_id).or_default().push(record),
            None => unowned += 1,
        }
    }
    (by_project, unowned)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every batch writer's SQL is built once and is the same for one row
    /// and for thousands, so each pooled connection caches one statement.
    #[test]
    fn batch_inserts_have_one_sql_text_whatever_the_batch_size() {
        let cases: [(&BatchInsert, &[&str]); 4] = [
            (&METRIC_INSERT, &METRIC_INSERT_COLUMNS),
            (&SPAN_INSERT, &SPAN_INSERT_COLUMNS),
            (&TRACE_SUMMARY_UPSERT, &TRACE_SUMMARY_COLUMNS),
            (&LOG_INSERT, &LOG_INSERT_COLUMNS),
        ];
        for (insert, columns) in cases {
            let row = vec![sea_orm::Value::Int(None); columns.len()];
            let one = json_rows_statement(insert, std::slice::from_ref(&row)).unwrap();
            let many = json_rows_statement(insert, &vec![row; 3_000]).unwrap();
            assert_eq!(one.sql, many.sql);
            assert_eq!(many.values.map(|values| values.0.len()), Some(1));
        }
        let upsert = json_rows_statement(
            &TRACE_SUMMARY_UPSERT,
            &[vec![sea_orm::Value::Int(None); TRACE_SUMMARY_COLUMNS.len()]],
        )
        .unwrap();
        assert!(upsert
            .sql
            .contains("ON CONFLICT (project_id, trace_id) DO UPDATE SET"));
    }

    #[test]
    fn a_row_with_the_wrong_number_of_values_is_refused() {
        let error = json_rows_statement(&LOG_INSERT, &[vec![1i32.into()]]).unwrap_err();
        assert!(error.to_string().contains("otel_log_events"), "{error}");
    }
    use crate::storage::histogram_window::histogram_quantile;
    use crate::types::{
        ResourceInfo, SpanKind, SpanRecord, SpanStatusCode, TraceQuery, TraceSortField,
    };
    use chrono::TimeZone;
    use std::collections::BTreeMap;

    /// A workload filter reads that workload's records within the project,
    /// whatever the project id; only a caller that authorized the workload
    /// itself (`workload_in_any_project`) reads them by the workload alone.
    #[test]
    fn a_workload_filter_stays_inside_its_project() {
        let workload = temps_workload::WorkloadRef::new(temps_workload::WorkloadKind::Sandbox, 42);
        let (sql, values, next) = log_filter(&LogQuery {
            project_id: 7,
            workload: Some(workload),
            ..Default::default()
        })
        .unwrap();
        assert!(
            sql.starts_with("workload_kind = $1 AND workload_id = $2 AND project_id = $3"),
            "{sql}"
        );
        assert_eq!(values.len(), 3);
        assert_eq!(next, 4);

        // A project id of 0 or below is a project like any other: nothing
        // is lifted by naming it.
        for project_id in [0, -1] {
            let (sql, values, _) = log_filter(&LogQuery {
                project_id,
                workload: Some(workload),
                ..Default::default()
            })
            .unwrap();
            assert!(sql.contains("project_id = $3"), "{project_id}: {sql}");
            assert_eq!(values.len(), 3);
        }

        // Only an explicit read of the workload in any project lifts it.
        let (sql, values, _) = log_filter(&LogQuery {
            workload: Some(workload),
            workload_in_any_project: true,
            ..Default::default()
        })
        .unwrap();
        assert!(!sql.contains("project_id"), "{sql}");
        assert_eq!(values.len(), 2);
    }

    /// A log environment filter also selects the environment's platform records by its own id as the workload id, binding the id once.
    #[test]
    fn a_log_environment_filter_includes_platform_records_of_the_environment() {
        let (sql, values, next) = log_filter(&LogQuery {
            project_id: 7,
            environment_id: Some(3),
            ..Default::default()
        })
        .unwrap();
        assert!(
            sql.contains("(otel_log_events.project_id, otel_log_events.deployment_id) IN (SELECT project_id, id FROM deployments WHERE environment_id = $2)"),
            "{sql}"
        );
        assert!(
            sql.contains("otel_log_events.workload_kind = 'deployment'"),
            "{sql}"
        );
        assert!(sql.contains("otel_log_events.workload_id = $2"), "{sql}");
        assert!(!sql.contains("workload_id IN"), "{sql}");
        assert!(!sql.contains("$3"), "{sql}");
        assert_eq!(values.len(), 2);
        assert_eq!(next, 3);
    }

    /// Every subquery of the log environment filter is independent of the
    /// log row: a correlated one runs again for each scanned row, which
    /// turns an environment with a long deploy history into seconds per
    /// page.
    #[test]
    fn the_log_environment_filter_has_no_correlated_subquery() {
        let sql = log_environment_filter_sql(2);
        let mut subqueries = 0;
        let mut rest = sql.as_str();
        while let Some(start) = rest.find("(SELECT ") {
            let body = &rest[start + 1..];
            let mut depth = 1;
            let end = body
                .char_indices()
                .find_map(|(i, c)| {
                    match c {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    (depth == 0).then_some(i)
                })
                .expect("balanced subquery");
            let subquery = &body[..end];
            assert!(
                !subquery.contains("otel_log_events"),
                "correlated subquery: {subquery}"
            );
            subqueries += 1;
            rest = &body[end..];
        }
        assert!(subqueries >= 4, "{sql}");
    }

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000 + secs, 0).single().unwrap()
    }

    fn log_of(project_id: Option<i32>) -> LogRecord {
        LogRecord {
            workload: None,
            ingest_identity: None,
            attribute_types: Default::default(),
            project_id,
            deployment_id: None,
            resource: ResourceInfo::default(),
            timestamp: ts(0),
            observed_timestamp: ts(0),
            severity: crate::types::LogSeverity::Info,
            severity_text: "INFO".into(),
            body: "a line".into(),
            trace_id: None,
            span_id: None,
            attributes: BTreeMap::new(),
        }
    }

    /// Records without a project are not archived, so they are not counted
    /// as archived either.
    #[test]
    fn records_without_a_project_are_left_out_of_the_archive_and_its_count() {
        let (by_project, unowned) = archivable_logs(vec![
            log_of(Some(1)),
            log_of(None),
            log_of(Some(2)),
            log_of(Some(1)),
        ]);
        assert_eq!(unowned, 1);
        assert_eq!(by_project[&1].len(), 2);
        assert_eq!(by_project[&2].len(), 1);
    }

    /// Minimal span builder for fold tests.
    fn span(
        project_id: i32,
        trace_id: &str,
        span_id: &str,
        parent: Option<&str>,
        start_secs: i64,
        duration_ms: f64,
        status: SpanStatusCode,
    ) -> SpanRecord {
        SpanRecord {
            ingest_identity: None,
            project_id,
            deployment_id: Some(7),
            resource: ResourceInfo {
                service_name: "api".to_string(),
                service_version: None,
                deployment_environment: Some("production".to_string()),
                attributes: BTreeMap::new(),
            },
            trace_id: trace_id.to_string(),
            span_id: span_id.to_string(),
            parent_span_id: parent.map(|p| p.to_string()),
            name: format!("op-{span_id}"),
            kind: SpanKind::Server,
            start_time: ts(start_secs),
            end_time: ts(start_secs) + chrono::Duration::milliseconds(duration_ms as i64),
            duration_ms,
            status_code: status,
            status_message: String::new(),
            attributes: BTreeMap::new(),
            events: vec![],
        }
    }

    fn base_query(project_id: i32) -> TraceQuery {
        TraceQuery {
            attribute_path: None,
            project_id,
            trace_id: None,
            service_name: None,
            status: None,
            min_duration_ms: None,
            start_time: None,
            end_time: None,
            environment_id: None,
            deployment_id: None,
            attributes: None,
            name_pattern: None,
            root_only: false,
            sort_by: TraceSortField::StartTime,
            sort_order: Default::default(),
            limit: None,
            offset: None,
        }
    }

    // ── fold_trace_deltas ────────────────────────────────────────────────

    #[test]
    fn fold_empty_batch_yields_no_deltas() {
        assert!(fold_trace_deltas(&[]).is_empty());
    }

    #[test]
    fn fold_groups_by_trace_and_counts_spans_and_errors() {
        // Two traces in one batch. Trace A: 3 spans, 1 error. Trace B: 1 span.
        let spans = vec![
            span(1, "A", "a1", None, 10, 100.0, SpanStatusCode::Ok),
            span(1, "A", "a2", Some("a1"), 11, 250.0, SpanStatusCode::Error),
            span(1, "A", "a3", Some("a1"), 12, 50.0, SpanStatusCode::Ok),
            span(1, "B", "b1", None, 20, 30.0, SpanStatusCode::Ok),
        ];
        let deltas = fold_trace_deltas(&spans);
        assert_eq!(deltas.len(), 2);

        // Deterministic order: A before B.
        let a = &deltas[0];
        assert_eq!(a.trace_id, "A");
        assert_eq!(a.span_count, 3);
        assert_eq!(a.error_count, 1);
        // start_time is the MIN (the root at +10s), duration the MAX (250ms).
        assert_eq!(a.start_time, ts(10));
        assert_eq!(a.last_span_start_time, ts(12));
        assert_eq!(a.max_duration_ms, 250.0);

        let b = &deltas[1];
        assert_eq!(b.trace_id, "B");
        assert_eq!(b.span_count, 1);
        assert_eq!(b.error_count, 0);
    }

    #[test]
    fn fold_root_span_wins_identity_even_when_not_first() {
        // The root (no parent) arrives AFTER a child in the batch; it must still
        // claim the trace's root identity, and a longer child must not.
        let mut root = span(1, "T", "root", None, 5, 80.0, SpanStatusCode::Ok);
        root.name = "GET /checkout".to_string();
        root.resource.service_name = "gateway".to_string();
        root.kind = SpanKind::Server;

        let child = span(1, "T", "child", Some("root"), 6, 900.0, SpanStatusCode::Ok);

        // child first, root second
        let deltas = fold_trace_deltas(&[child, root]);
        assert_eq!(deltas.len(), 1);
        let d = &deltas[0];
        assert!(d.has_root);
        assert_eq!(d.root_span_name.as_deref(), Some("GET /checkout"));
        assert_eq!(d.root_service_name.as_deref(), Some("gateway"));
        assert_eq!(d.root_kind.as_deref(), Some("SERVER")); // canonical uppercase
                                                            // duration is still the MAX across the trace (the 900ms child).
        assert_eq!(d.max_duration_ms, 900.0);
    }

    #[test]
    fn fold_batch_without_root_uses_longest_child_as_identity() {
        // A rootless trace must still be identifiable in the summary-backed
        // list. Equal-duration children use span_id for deterministic results.
        let mut c1 = span(1, "T", "c1", Some("root"), 6, 120.0, SpanStatusCode::Ok);
        c1.name = "shorter-id wins tie".to_string();
        c1.resource.service_name = "worker-a".to_string();
        let mut c2 = span(1, "T", "c2", Some("root"), 7, 120.0, SpanStatusCode::Error);
        c2.name = "longer-id loses tie".to_string();
        c2.resource.service_name = "worker-b".to_string();
        let spans = vec![c2, c1];
        let deltas = fold_trace_deltas(&spans);
        assert_eq!(deltas.len(), 1);
        let d = &deltas[0];
        assert!(!d.has_root);
        assert_eq!(d.root_span_name.as_deref(), Some("shorter-id wins tie"));
        assert_eq!(d.root_service_name.as_deref(), Some("worker-a"));
        assert_eq!(d.root_kind.as_deref(), Some("SERVER"));
        // counts still accumulate for late spans
        assert_eq!(d.span_count, 2);
        assert_eq!(d.error_count, 1);
    }

    #[test]
    fn fold_separates_same_trace_id_across_projects() {
        // Same trace_id string under two different projects must NOT merge.
        let spans = vec![
            span(1, "shared", "s1", None, 10, 10.0, SpanStatusCode::Ok),
            span(2, "shared", "s2", None, 10, 10.0, SpanStatusCode::Ok),
        ];
        let deltas = fold_trace_deltas(&spans);
        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[0].project_id, 1);
        assert_eq!(deltas[1].project_id, 2);
    }

    // ── needs_span_level_filter (fast vs. fallback dispatch) ──────────────

    #[test]
    fn plain_list_query_uses_fast_path() {
        let mut q = base_query(1);
        q.service_name = Some("api".to_string());
        q.status = Some(SpanStatusCode::Error);
        q.min_duration_ms = Some(100.0);
        q.start_time = Some(ts(0));
        assert!(
            !needs_span_level_filter(&q),
            "service/status/duration/time filters all live on the summary table"
        );
    }

    #[test]
    fn attribute_filter_forces_span_fallback() {
        let mut q = base_query(1);
        let mut attrs = BTreeMap::new();
        attrs.insert("gen_ai.system".to_string(), "openai".to_string());
        q.attributes = Some(attrs);
        assert!(needs_span_level_filter(&q));
    }

    #[test]
    fn empty_attribute_map_stays_on_fast_path() {
        let mut q = base_query(1);
        q.attributes = Some(BTreeMap::new());
        assert!(
            !needs_span_level_filter(&q),
            "an empty attribute map is not a real filter"
        );
    }

    #[test]
    fn name_pattern_forces_span_fallback() {
        let mut q = base_query(1);
        q.name_pattern = Some("checkout".to_string());
        assert!(needs_span_level_filter(&q));

        // empty pattern is not a real filter
        q.name_pattern = Some(String::new());
        assert!(!needs_span_level_filter(&q));
    }

    // ── parse_span_kind (regression: uppercase stored values) ────────────

    #[test]
    fn parse_span_kind_matches_canonical_uppercase() {
        assert!(matches!(parse_span_kind("SERVER"), SpanKind::Server));
        assert!(matches!(parse_span_kind("CLIENT"), SpanKind::Client));
        assert!(matches!(parse_span_kind("PRODUCER"), SpanKind::Producer));
        assert!(matches!(parse_span_kind("CONSUMER"), SpanKind::Consumer));
        assert!(matches!(parse_span_kind("INTERNAL"), SpanKind::Internal));
        assert!(matches!(
            parse_span_kind("UNSPECIFIED"),
            SpanKind::Unspecified
        ));
    }

    #[test]
    fn parse_span_kind_round_trips_with_display() {
        // The fold stores `SpanKind::to_string()`; parse_span_kind must invert
        // it for every variant, or the list view shows the wrong kind.
        for k in [
            SpanKind::Server,
            SpanKind::Client,
            SpanKind::Producer,
            SpanKind::Consumer,
            SpanKind::Internal,
            SpanKind::Unspecified,
        ] {
            let stored = k.to_string();
            let parsed = parse_span_kind(&stored);
            assert_eq!(
                parsed.to_string(),
                stored,
                "round-trip failed for {k:?} (stored as {stored})"
            );
        }
    }

    #[test]
    fn parse_span_kind_unknown_falls_back_to_internal() {
        assert!(matches!(parse_span_kind("bogus"), SpanKind::Internal));
        // The OLD buggy capitalized form must now resolve to Internal (it's not
        // a stored value), proving we no longer accidentally match it.
        assert!(matches!(parse_span_kind("Server"), SpanKind::Internal));
    }

    // ── translate_bucket_interval_pg ────────────────────────────────────────

    #[test]
    fn translate_interval_known_units() {
        assert_eq!(translate_bucket_interval_pg("1 hour"), "1 hour");
        assert_eq!(translate_bucket_interval_pg("5 minutes"), "5 minute");
        assert_eq!(translate_bucket_interval_pg("30 seconds"), "30 second");
        assert_eq!(translate_bucket_interval_pg("1 day"), "1 day");
        assert_eq!(translate_bucket_interval_pg("2 weeks"), "2 week");
    }

    #[test]
    fn translate_interval_compact_form() {
        assert_eq!(translate_bucket_interval_pg("300s"), "300 second");
        assert_eq!(translate_bucket_interval_pg("5m"), "5 minute");
        assert_eq!(translate_bucket_interval_pg("1h"), "1 hour");
        assert_eq!(translate_bucket_interval_pg("2d"), "2 day");
    }

    #[test]
    fn translate_interval_unknown_falls_back_to_1hour() {
        assert_eq!(translate_bucket_interval_pg(""), "1 hour");
        assert_eq!(translate_bucket_interval_pg("bogus"), "1 hour");
        assert_eq!(translate_bucket_interval_pg("1 year"), "1 hour");
        // Extra tokens — injection attempt guard.
        assert_eq!(translate_bucket_interval_pg("1 hour; DROP TABLE"), "1 hour");
        // Count=0 is rejected.
        assert_eq!(translate_bucket_interval_pg("0 hours"), "1 hour");
    }

    // ── interval_seconds_pg ─────────────────────────────────────────────────

    #[test]
    fn interval_seconds_known_values() {
        assert_eq!(interval_seconds_pg("1 second"), 1);
        assert_eq!(interval_seconds_pg("1 minute"), 60);
        assert_eq!(interval_seconds_pg("1 hour"), 3600);
        assert_eq!(interval_seconds_pg("1 day"), 86_400);
        assert_eq!(interval_seconds_pg("1 week"), 604_800);
        assert_eq!(interval_seconds_pg("5 minute"), 300);
    }

    #[test]
    fn interval_seconds_unknown_falls_back_to_hour() {
        assert_eq!(interval_seconds_pg("bogus"), 3600);
        assert_eq!(interval_seconds_pg(""), 3600);
    }

    // ── validate_label_key ──────────────────────────────────────────────────

    #[test]
    fn validate_label_key_accepts_valid_keys() {
        assert!(validate_label_key("http.status_code").is_ok());
        assert!(validate_label_key("gen_ai.system").is_ok());
        assert!(validate_label_key("env").is_ok());
        assert!(validate_label_key("k8s:node").is_ok());
        assert!(validate_label_key("A-Za-z0-9_.:-").is_ok());
    }

    #[test]
    fn validate_label_key_rejects_bad_keys() {
        assert!(validate_label_key("").is_err());
        // Space is not allowed.
        assert!(validate_label_key("my key").is_err());
        // SQL injection attempt.
        assert!(validate_label_key("'; DROP TABLE otel_metrics; --").is_err());
        // Unicode not in the allowlist.
        assert!(validate_label_key("http.stätus").is_err());
    }

    // ── parse_jsonb arrays ──────────────────────────────────────────────────

    #[test]
    fn parse_jsonb_u64_array_basic() {
        let v = serde_json::json!([0, 3, 7, 100]);
        let result = parse_jsonb_u64_array(Some(&v)).unwrap();
        assert_eq!(result, vec![0u64, 3, 7, 100]);
    }

    #[test]
    fn parse_jsonb_u64_array_none_input() {
        assert!(parse_jsonb_u64_array(None).is_none());
    }

    // ── histogram_quantile ──────────────────────────────────────────────────

    #[test]
    fn histogram_quantile_empty_or_zero_is_none() {
        assert!(histogram_quantile(0.95, &[], &[]).is_none());
        assert!(histogram_quantile(0.95, &[1.0, 2.0], &[]).is_none());
        // All-zero counts → no observations → None (caller falls back to mean).
        assert!(histogram_quantile(0.95, &[1.0, 2.0], &[0, 0, 0]).is_none());
    }

    #[test]
    fn histogram_quantile_interpolates_within_bucket() {
        // bounds (0,1],(1,2],(2,5],(5,+Inf); counts 10/10/10/0 → 30 obs.
        let bounds = [1.0, 2.0, 5.0];
        let counts = [10u64, 10, 10, 0];
        // p50 → rank 15 → falls in bucket (1,2], 5 into its 10 → 1 + 1*0.5 = 1.5
        let p50 = histogram_quantile(0.5, &bounds, &counts).unwrap();
        assert!((p50 - 1.5).abs() < 1e-9, "p50 = {p50}");
        // p90 → rank 27 → bucket (2,5], 7 into its 10 → 2 + 3*0.7 = 4.1
        let p90 = histogram_quantile(0.9, &bounds, &counts).unwrap();
        assert!((p90 - 4.1).abs() < 1e-9, "p90 = {p90}");
    }

    #[test]
    fn histogram_quantile_overflow_bucket_clamps_to_last_bound() {
        // Most mass in the +Inf overflow bucket: p99 can't interpolate past the
        // last finite bound, so it clamps there.
        let bounds = [1.0, 2.0];
        let counts = [1u64, 1, 100]; // (.,1],(1,2],(2,+Inf]
        let p99 = histogram_quantile(0.99, &bounds, &counts).unwrap();
        assert!((p99 - 2.0).abs() < 1e-9, "p99 = {p99}");
    }

    #[test]
    fn histogram_quantile_q1_is_top_bound() {
        let bounds = [1.0, 2.0, 5.0];
        let counts = [10u64, 10, 10]; // no overflow bucket stored
        let p100 = histogram_quantile(1.0, &bounds, &counts).unwrap();
        assert!((p100 - 5.0).abs() < 1e-9, "p100 = {p100}");
    }

    // ── series_json_key ─────────────────────────────────────────────────────

    #[test]
    fn series_json_key_none_yields_empty() {
        assert_eq!(series_json_key(&None), "");
    }

    #[test]
    fn series_json_key_null_yields_empty() {
        assert_eq!(series_json_key(&Some(serde_json::Value::Null)), "");
    }

    #[test]
    fn series_json_key_array_yields_json_string() {
        let v = serde_json::json!(["production", "api"]);
        let key = series_json_key(&Some(v));
        assert_eq!(key, r#"["production","api"]"#);
    }

    // ── build_metrics_where ─────────────────────────────────────────────────

    #[test]
    fn build_metrics_where_base_case() {
        let query = crate::types::MetricQuery {
            project_id: 42,
            ..Default::default()
        };
        let (sql, values, next) = build_metrics_where(&query);
        assert!(sql.contains("project_id = $1"));
        assert_eq!(values.len(), 1);
        assert_eq!(next, 2);
    }

    #[test]
    fn build_metrics_where_label_filters_use_containment() {
        let query = crate::types::MetricQuery {
            project_id: 1,
            label_filters: vec![("env".to_string(), "prod".to_string())],
            ..Default::default()
        };
        let (sql, _values, _next) = build_metrics_where(&query);
        // Must use JSONB containment, not key-value string comparison.
        assert!(sql.contains("attributes @>"), "expected @> in: {sql}");
        assert!(
            sql.contains("jsonb_build_object"),
            "expected jsonb_build_object in: {sql}"
        );
    }

    #[test]
    fn a_renamed_label_filter_matches_either_name() {
        let query = crate::types::MetricQuery {
            project_id: 1,
            label_filters: vec![
                ("http.method".to_string(), "GET".to_string()),
                ("http.route".to_string(), "/items".to_string()),
            ],
            ..Default::default()
        };
        let (sql, values, next) = build_metrics_where(&query);
        assert!(
            sql.contains(
                "(attributes @> jsonb_build_object($2, $3) \
                 OR attributes @> jsonb_build_object('http.request.method', $3))"
            ),
            "{sql}"
        );
        assert!(
            sql.contains("attributes @> jsonb_build_object($4, $5)"),
            "{sql}"
        );
        assert_eq!(values.len(), 5);
        assert_eq!(next, 6);
    }

    #[test]
    fn a_renamed_group_key_reads_either_name() {
        assert_eq!(
            pg_label_expr(4, "http.status_code"),
            "COALESCE(NULLIF(attributes->>$4, ''), attributes->>'http.response.status_code', \
             attributes->>$4)"
        );
        assert_eq!(pg_label_expr(4, "http.route"), "attributes->>$4");
    }

    #[test]
    fn build_metrics_where_label_filters_param_count() {
        // 2 label filters → 4 extra params (k1, v1, k2, v2).
        let query = crate::types::MetricQuery {
            project_id: 1,
            label_filters: vec![
                ("env".to_string(), "prod".to_string()),
                ("svc".to_string(), "api".to_string()),
            ],
            ..Default::default()
        };
        let (_sql, values, next) = build_metrics_where(&query);
        // project_id(1) + k1(1) + v1(1) + k2(1) + v2(1) = 5 values
        assert_eq!(values.len(), 5);
        assert_eq!(next, 6);
    }

    /// When otel_trace_summaries has a row for the trace, the span scan must
    /// be bounded by the trace's time window so hypertable chunk exclusion
    /// applies (compressed chunks have no trace_id B-tree index).
    #[tokio::test]
    async fn get_trace_bounds_span_scan_when_summary_exists() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use std::collections::BTreeMap;

        let start = chrono::Utc.with_ymd_and_hms(2026, 7, 10, 10, 0, 0).unwrap();
        let summary_row: BTreeMap<&str, sea_orm::Value> = BTreeMap::from([
            ("start_time", start.into()),
            ("duration_ms", 1500.0_f64.into()),
        ]);
        let rebuild_state_absent: BTreeMap<&str, sea_orm::Value> =
            BTreeMap::from([("present", false.into())]);

        let conn = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![rebuild_state_absent]])
                .append_query_results([vec![summary_row]])
                .append_query_results([Vec::<BTreeMap<&str, sea_orm::Value>>::new()])
                .into_connection(),
        );
        let storage = TimescaleDbStorage::new(conn.clone(), None);

        let spans = storage.get_trace(7, "abc123").await.unwrap();
        assert!(spans.is_empty());

        drop(storage);
        let log = Arc::try_unwrap(conn)
            .unwrap_or_else(|_| panic!("connection still shared"))
            .into_transaction_log();
        assert_eq!(
            log.len(),
            3,
            "rebuild-state check + summary lookup + bounded span query"
        );
        let span_query = format!("{:?}", log[2]);
        assert!(
            span_query.contains("start_time >= $3"),
            "span query must be time-bounded, got: {span_query}"
        );
        assert!(span_query.contains("start_time <= $4"));
        // Window derived from the summary: start - 1 day .. start + duration + 1 day.
        assert!(
            span_query.contains("2026-07-09"),
            "lower bound must come from the summary window, got: {span_query}"
        );
        assert!(span_query.contains("2026-07-11"));
    }

    /// Without a summary row (ingest race, fail-soft summary upsert failure,
    /// or legacy spans predating summaries), get_trace must still bound the
    /// scan — to the recent hot window — and never scan the full retention
    /// range: on compressed chunks a trace_id lookup has no index to seek on,
    /// so an unbounded fallback would decompress the project's entire history
    /// for any unknown trace_id.
    #[tokio::test]
    async fn get_trace_falls_back_to_recent_window_without_summary() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use std::collections::BTreeMap;

        let rebuild_state_absent: BTreeMap<&str, sea_orm::Value> =
            BTreeMap::from([("present", false.into())]);
        let conn = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![rebuild_state_absent]])
                .append_query_results([Vec::<BTreeMap<&str, sea_orm::Value>>::new()])
                .append_query_results([Vec::<BTreeMap<&str, sea_orm::Value>>::new()])
                .into_connection(),
        );
        let storage = TimescaleDbStorage::new(conn.clone(), None);

        let spans = storage.get_trace(7, "abc123").await.unwrap();
        assert!(spans.is_empty());

        drop(storage);
        let log = Arc::try_unwrap(conn)
            .unwrap_or_else(|_| panic!("connection still shared"))
            .into_transaction_log();
        assert_eq!(
            log.len(),
            3,
            "rebuild-state check + summary lookup + fallback span query"
        );
        let span_query = format!("{:?}", log[2]);
        assert!(
            span_query.contains("start_time >= $3") && span_query.contains("start_time <= $4"),
            "fallback query must be bounded to the recent window, got: {span_query}"
        );
    }

    fn metric_query(project_id: i32) -> MetricQuery {
        MetricQuery {
            project_id,
            metric_name: Some("app.request.duration".into()),
            bucket_interval: Some("5 minutes".into()),
            ..Default::default()
        }
    }

    /// A failed histogram read keeps the scalar series already read.
    #[tokio::test]
    async fn a_failed_histogram_read_still_returns_the_scalar_series() {
        use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
        use std::collections::BTreeMap;

        let bucket = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
        let scalar: BTreeMap<&str, sea_orm::Value> = BTreeMap::from([
            ("bucket", bucket.into()),
            ("avg_value", 2.0_f64.into()),
            ("min_value", 1.0_f64.into()),
            ("max_value", 3.0_f64.into()),
            ("count", 4_i64.into()),
            ("agg_value", 2.0_f64.into()),
        ]);
        let conn = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![scalar]])
                .append_query_errors([DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let storage = TimescaleDbStorage::new(conn, None);

        let buckets = storage.query_metrics(metric_query(7)).await.unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!((buckets[0].count, buckets[0].value), (4, 2.0));
    }

    /// With no scalar series to return, a failed histogram read is an error.
    #[tokio::test]
    async fn a_failed_histogram_read_with_nothing_else_is_an_error() {
        use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
        use std::collections::BTreeMap;

        let conn = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<BTreeMap<&str, sea_orm::Value>>::new()])
                .append_query_errors([DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let storage = TimescaleDbStorage::new(conn, None);

        let err = storage.query_metrics(metric_query(7)).await.unwrap_err();
        assert!(err.to_string().contains("connection reset"), "{err}");
    }
}
