// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Cloud half of the metric read path (ADR-043 §3 Phase C1).
//!
//! Modeled directly on [`crate::storage::cloud_spans::CloudTelemetrySpanSource`]
//! — same `clickhouse::Client` reuse pattern, same read-only/no-silent-fallback
//! rules, same wall-clock budget. See that module's docs for the reasoning that
//! is not repeated here.
//!
//! # The schema this reads (ADR-043 §5c)
//!
//! ```text
//! telemetry_metrics (
//!     project_ref     String,
//!     name            LowCardinality(String),
//!     ts              DateTime64(3),
//!     value           Float64,
//!     label_keys      Array(String),
//!     label_values    Array(String)
//! )
//! ```
//!
//! Unlike `otel_metrics`/`ChMetricRow` locally, Cloud's table carries only what
//! Phase C1 sends: a scalar value, no histogram/exponential-histogram/summary
//! fields, no `service_name`/`deployment_environment` columns of their own —
//! those travel as `(key, value)` pairs in `label_keys`/`label_values` **only
//! when the operator's metric label allowlist includes them**, which defaults
//! to empty (ADR-043 §3 Phase C1, same default-deny as spans). A caller who
//! filters or groups by `service_name`/`environment` therefore gets an honest
//! empty result rather than a wrong one when those keys are not allowlisted —
//! the read path cannot serve label data the write path was never told to
//! send.
//!
//! # What is intentionally not served from Cloud yet
//!
//! `query_metrics` refuses (rather than silently mis-answering) any request
//! for histogram summaries, quantiles, or `group_by` — the simple scalar
//! schema above has no columns to answer them from. This mirrors
//! `CloudTelemetrySpanSource::query_span_stats`'s precedent: an explicit,
//! actionable refusal beats a confidently wrong empty answer.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use temps_cloud_client::CloudLink;

use crate::error::{OtelError, StorageErrorKind};
use crate::storage::clickhouse::translate_bucket_interval;
use crate::storage::cloud_routed::CloudMetricSource;
use crate::storage::{BaselinePoint, MinuteAggregate, StorageResult};
use crate::types::{MetricAggregation, MetricBucket, MetricQuery};

/// Cloud-side table holding mirrored metric points. Must match what Temps
/// Cloud actually names it — see the module docs.
pub const CLOUD_METRICS_TABLE: &str = "telemetry_metrics";

/// Hard ceiling on rows returned/aggregated by one Cloud metric query. Same
/// reasoning as [`crate::storage::cloud_spans`]'s `MAX_ROWS`: Cloud bounds its
/// own query cost server-side, but nothing bounds what this side buffers out
/// of a successful response.
const MAX_ROWS: u64 = 5_000;

/// The Cloud-bound write projection of one metric point (ADR-043 §5c).
///
/// **Deliberately not [`crate::storage::clickhouse::ChMetricRow`].** ADR-043
/// §5c's `telemetry_metrics` table has six columns; `ChMetricRow` has 31 —
/// histogram buckets, exponential-histogram fields, exemplars, a dedup
/// `_version`, none of which the Cloud table holds. Sending `ChMetricRow`'s
/// column list to a six-column table would fail the names-and-types
/// validation ADR-043 §5d makes mandatory (or, absent that validation, insert
/// garbage). This struct *is* the allowlisted projection — the thing ADR-043
/// §2b point 4 says happens upstream of the outbox — built once, here, so
/// there is exactly one field list for what leaves the instance.
///
/// # Labels are empty until a metric label allowlist column exists
///
/// ADR-043 §3 Phase C1 specifies "the default allowlist for metrics is empty,
/// same default-deny as spans" — but unlike spans
/// (`projects.cloud_telemetry_attribute_allowlist`), no per-project metric
/// label allowlist column has shipped yet. Until one does,
/// [`project_cloud_metric_row`] always sends empty `label_keys`/`label_values`
/// — full default-deny rather than a partial, unenforceable allowlist. This
/// is the conservative direction (ships less, never more) and matches how
/// [`crate::services::otel_service::cloud_span`] behaves at `Metered`
/// fidelity before any attribute allowlist applies. Adding the column and
/// wiring it here is a follow-up, not a Phase C1 blocker for the *schema* —
/// but it does mean Cloud-primary metrics currently carry no labels.
#[derive(Debug, Clone, PartialEq, clickhouse::Row, serde::Serialize, serde::Deserialize)]
pub struct CloudMetricRow {
    pub project_ref: String,
    pub name: String,
    /// Milliseconds since the Unix epoch — the same encoding
    /// [`crate::services::otel_service::cloud_span`] uses for `ts_millis`, so
    /// the outbox payload never needs a `DateTime` (de)serializer.
    pub ts_millis: i64,
    pub value: f64,
    pub label_keys: Vec<String>,
    pub label_values: Vec<String>,
}

/// Project one metric point into the row Cloud accepts, scoping it by
/// `project_ref` — the same HMAC pseudonym spans use, computed by the same
/// function.
///
/// Returns `None` when the point cannot be projected at all:
/// - it has no scalar `value` — `MetricType::Histogram`/`ExponentialHistogram`/
///   `Summary` points carry their data in fields Cloud's scalar-only schema
///   (ADR-043 §5c) has no column for, and sending a fabricated `0.0` would be
///   a wrong answer, not a partial one (see the module docs' "what is
///   intentionally not served" note); or
/// - it cannot be scoped — telemetry switched off between the policy check
///   and here, or the link lost its credential — the same "not projectable,
///   caller stores locally instead" contract
///   [`crate::services::otel_service::cloud_span`] has for spans.
pub fn project_cloud_metric_row(
    link: &CloudLink,
    point: &crate::types::MetricPoint,
) -> Option<CloudMetricRow> {
    let value = point.value?;
    let project_ref = link
        .pseudonymize_telemetry_id("project", &point.project_id.to_string())
        .ok()?;
    Some(CloudMetricRow {
        project_ref,
        name: point.metric_name.clone(),
        ts_millis: point.timestamp.timestamp_millis(),
        value,
        // Default-deny: see the struct docs for why this is empty rather than
        // an allowlist-filtered subset of `point.attributes`.
        label_keys: Vec::new(),
        label_values: Vec::new(),
    })
}

/// Reads metrics back from Temps Cloud.
pub struct CloudTelemetryMetricSource {
    link: Arc<CloudLink>,
}

impl CloudTelemetryMetricSource {
    pub fn new(link: Arc<CloudLink>) -> Self {
        Self { link }
    }

    fn project_ref(&self, project_id: i32) -> StorageResult<String> {
        self.link
            .pseudonymize_telemetry_id("project", &project_id.to_string())
            .map_err(|error| OtelError::Storage {
                message: format!(
                    "Could not derive the Temps Cloud scoping key for project {project_id}: \
                     {error}. Cloud-held metrics for this project cannot be read until the link \
                     is healthy again."
                ),
                kind: StorageErrorKind::Precondition,
            })
    }

    fn client(&self) -> StorageResult<clickhouse::Client> {
        self.link
            .clickhouse_query_client()
            .map_err(|error| OtelError::Storage {
                message: format!("Temps Cloud telemetry read is unavailable: {error}"),
                kind: StorageErrorKind::Precondition,
            })
    }

    /// Run a Cloud read under the shared wall-clock budget. Deliberately does
    /// **not** fall back to local storage on failure — see
    /// `CloudTelemetrySpanSource::run`'s docs for why.
    async fn run<T, F>(&self, what: &str, query: F) -> StorageResult<T>
    where
        F: std::future::Future<Output = Result<T, clickhouse::error::Error>>,
    {
        match temps_cloud_client::query::within_query_budget(query).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(OtelError::Storage {
                message: format!("Temps Cloud rejected the {what} query: {error}"),
                kind: StorageErrorKind::ClickHouseOther,
            }),
            Err(error) => Err(OtelError::Storage {
                message: format!("Temps Cloud did not answer the {what} query in time: {error}"),
                kind: StorageErrorKind::ClickHouseTimeout,
            }),
        }
    }

    /// A metric-name/label filter that does not require histogram, quantile
    /// or grouping support Cloud's schema cannot answer.
    fn refuse_unsupported(&self, query: &MetricQuery) -> StorageResult<()> {
        if !query.group_by.is_empty() {
            return Err(OtelError::Validation {
                message: format!(
                    "Grouping metric queries by label (requested: {:?}) is not yet available for \
                     Cloud-primary projects. Temps Cloud's metric table stores one scalar value \
                     per point without a per-group series key. Set this project's analytics \
                     write mode back to `local` to use grouped metric charts for it.",
                    query.group_by
                ),
            });
        }
        if matches!(query.aggregation, MetricAggregation::Quantile(_)) {
            return Err(OtelError::Validation {
                message: "Quantile aggregation is not yet available for Cloud-primary metrics — \
                          Temps Cloud's metric table stores scalar points, not the histogram \
                          buckets a quantile needs. Set this project's analytics write mode back \
                          to `local` to use quantile charts for it."
                    .to_string(),
            });
        }
        Ok(())
    }

    /// `WHERE` clause + bind order shared by every query in this module.
    ///
    /// `project_ref` is deliberately not represented in `binds` — it is always
    /// the first bound value and [`bind_all`] binds it separately, so every
    /// entry in `binds` corresponds 1:1 with a `?` placeholder *after* the
    /// leading `project_ref = ?` clause.
    fn filters(&self, query: &MetricQuery) -> (String, Vec<Bound>) {
        let mut clauses = vec!["project_ref = ?".to_string()];
        let mut binds: Vec<Bound> = Vec::new();

        if let Some(name) = &query.metric_name {
            clauses.push("name = ?".into());
            binds.push(Bound::Str(name.clone()));
        }
        if let Some(start) = query.start_time {
            clauses.push("ts >= ?".into());
            binds.push(Bound::MillisI64(start.timestamp_millis()));
        }
        if let Some(end) = query.end_time {
            clauses.push("ts <= ?".into());
            binds.push(Bound::MillisI64(end.timestamp_millis()));
        }
        for (key, value) in &query.label_filters {
            clauses.push(
                "has(label_keys, ?) AND label_values[indexOf(label_keys, ?)] = ?".to_string(),
            );
            binds.push(Bound::Str(key.clone()));
            binds.push(Bound::Str(key.clone()));
            binds.push(Bound::Str(value.clone()));
        }
        if let Some(service_name) = &query.service_name {
            clauses.push(
                "has(label_keys, 'service.name') AND \
                 label_values[indexOf(label_keys, 'service.name')] = ?"
                    .to_string(),
            );
            binds.push(Bound::Str(service_name.clone()));
        }
        if let Some(environment) = &query.environment {
            clauses.push(
                "has(label_keys, 'deployment.environment') AND \
                 label_values[indexOf(label_keys, 'deployment.environment')] = ?"
                    .to_string(),
            );
            binds.push(Bound::Str(environment.clone()));
        }
        (clauses.join(" AND "), binds)
    }
}

/// A bound value, so `filters` can build one ordered list regardless of type.
enum Bound {
    Str(String),
    MillisI64(i64),
}

fn bind_all(
    mut cursor: clickhouse::query::Query,
    project_ref: &str,
    binds: &[Bound],
) -> clickhouse::query::Query {
    cursor = cursor.bind(project_ref);
    for bound in binds {
        cursor = match bound {
            Bound::Str(value) => cursor.bind(value),
            Bound::MillisI64(value) => cursor.bind(value),
        };
    }
    cursor
}

#[derive(Debug, clickhouse::Row, serde::Deserialize)]
struct CloudMetricBucketRow {
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    bucket: DateTime<Utc>,
    avg_value: f64,
    min_value: f64,
    max_value: f64,
    count: i64,
}

#[async_trait]
impl CloudMetricSource for CloudTelemetryMetricSource {
    async fn query_metrics(&self, query: MetricQuery) -> StorageResult<Vec<MetricBucket>> {
        self.refuse_unsupported(&query)?;
        let project_ref = self.project_ref(query.project_id)?;
        let client = self.client()?;
        let interval =
            translate_bucket_interval(query.bucket_interval.as_deref().unwrap_or("1 hour"));
        let (filter_sql, binds) = self.filters(&query);
        let sql = format!(
            "SELECT toStartOfInterval(ts, {interval}) AS bucket, \
                    avg(value) AS avg_value, min(value) AS min_value, max(value) AS max_value, \
                    count() AS count \
             FROM {CLOUD_METRICS_TABLE} WHERE {filter_sql} \
             GROUP BY bucket ORDER BY bucket ASC LIMIT {}",
            query.limit.unwrap_or(1000).clamp(1, MAX_ROWS),
        );
        let cursor = bind_all(client.query(&sql), &project_ref, &binds);
        let rows = self
            .run("metric bucket", cursor.fetch_all::<CloudMetricBucketRow>())
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                MetricBucket::scalar(
                    row.bucket,
                    row.avg_value,
                    row.min_value,
                    row.max_value,
                    row.count,
                )
            })
            .collect())
    }

    async fn list_metric_names(&self, project_id: i32) -> StorageResult<Vec<String>> {
        let project_ref = self.project_ref(project_id)?;
        let client = self.client()?;
        let sql = format!(
            "SELECT DISTINCT name FROM {CLOUD_METRICS_TABLE} WHERE project_ref = ? \
             ORDER BY name LIMIT {MAX_ROWS}"
        );
        self.run(
            "metric names",
            client.query(&sql).bind(project_ref).fetch_all::<String>(),
        )
        .await
    }

    async fn list_metric_label_keys(
        &self,
        project_id: i32,
        metric_name: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> StorageResult<Vec<String>> {
        let project_ref = self.project_ref(project_id)?;
        let client = self.client()?;
        let sql = format!(
            "SELECT DISTINCT arrayJoin(label_keys) AS key FROM {CLOUD_METRICS_TABLE} \
             WHERE project_ref = ? AND name = ? AND ts >= ? AND ts <= ? \
             ORDER BY key LIMIT {MAX_ROWS}"
        );
        self.run(
            "metric label keys",
            client
                .query(&sql)
                .bind(project_ref)
                .bind(metric_name)
                .bind(start_time.timestamp_millis())
                .bind(end_time.timestamp_millis())
                .fetch_all::<String>(),
        )
        .await
    }

    async fn list_metric_label_values(
        &self,
        project_id: i32,
        metric_name: &str,
        label_key: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> StorageResult<Vec<String>> {
        let project_ref = self.project_ref(project_id)?;
        let client = self.client()?;
        let sql = format!(
            "SELECT DISTINCT label_values[indexOf(label_keys, ?)] AS value \
             FROM {CLOUD_METRICS_TABLE} \
             WHERE project_ref = ? AND name = ? AND ts >= ? AND ts <= ? \
               AND has(label_keys, ?) \
             ORDER BY value LIMIT {MAX_ROWS}"
        );
        self.run(
            "metric label values",
            client
                .query(&sql)
                .bind(label_key)
                .bind(project_ref)
                .bind(metric_name)
                .bind(start_time.timestamp_millis())
                .bind(end_time.timestamp_millis())
                .bind(label_key)
                .fetch_all::<String>(),
        )
        .await
    }

    async fn get_metric_baseline(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        lookback_days: i32,
    ) -> StorageResult<Vec<BaselinePoint>> {
        let project_ref = self.project_ref(project_id)?;
        let client = self.client()?;
        let mut sql = format!(
            "SELECT toHour(ts) AS hour_of_day, toDayOfWeek(ts) AS day_of_week, \
                    avg(value) AS avg_value, stddevPop(value) AS stddev_value, count() AS sample_count \
             FROM {CLOUD_METRICS_TABLE} \
             WHERE project_ref = ? AND name = ? AND ts >= now() - INTERVAL ? DAY \
               AND has(label_keys, 'service.name') \
               AND label_values[indexOf(label_keys, 'service.name')] = ?"
        );
        if environment.is_some() {
            sql.push_str(
                " AND has(label_keys, 'deployment.environment') \
                  AND label_values[indexOf(label_keys, 'deployment.environment')] = ?",
            );
        }
        sql.push_str(" GROUP BY hour_of_day, day_of_week");

        #[derive(Debug, clickhouse::Row, serde::Deserialize)]
        struct Row {
            hour_of_day: u8,
            day_of_week: u8,
            avg_value: f64,
            stddev_value: f64,
            sample_count: i64,
        }

        let mut cursor = client
            .query(&sql)
            .bind(project_ref)
            .bind(metric_name)
            .bind(lookback_days)
            .bind(service_name);
        if let Some(environment) = environment {
            cursor = cursor.bind(environment);
        }
        let rows = self
            .run("metric baseline", cursor.fetch_all::<Row>())
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| BaselinePoint {
                hour_of_day: i32::from(row.hour_of_day),
                day_of_week: i32::from(row.day_of_week),
                avg_value: row.avg_value,
                stddev_value: row.stddev_value,
                sample_count: row.sample_count,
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
        let project_ref = self.project_ref(project_id)?;
        let client = self.client()?;
        let mut sql = format!(
            "SELECT toStartOfMinute(ts) AS bucket, avg(value) AS avg_value, count() AS count \
             FROM {CLOUD_METRICS_TABLE} \
             WHERE project_ref = ? AND name = ? AND ts >= now() - INTERVAL ? MINUTE \
               AND has(label_keys, 'service.name') \
               AND label_values[indexOf(label_keys, 'service.name')] = ?"
        );
        if environment.is_some() {
            sql.push_str(
                " AND has(label_keys, 'deployment.environment') \
                  AND label_values[indexOf(label_keys, 'deployment.environment')] = ?",
            );
        }
        sql.push_str(" GROUP BY bucket ORDER BY bucket ASC");

        #[derive(Debug, clickhouse::Row, serde::Deserialize)]
        struct Row {
            #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
            bucket: DateTime<Utc>,
            avg_value: f64,
            count: i64,
        }

        let mut cursor = client
            .query(&sql)
            .bind(project_ref)
            .bind(metric_name)
            .bind(minutes)
            .bind(service_name);
        if let Some(environment) = environment {
            cursor = cursor.bind(environment);
        }
        let rows = self
            .run("recent minute aggregates", cursor.fetch_all::<Row>())
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| MinuteAggregate {
                bucket: row.bucket,
                avg_value: row.avg_value,
                count: row.count,
            })
            .collect())
    }
}

// ── Outbox drain: entity_type = 'metric' (ADR-043 §2b/§4/§5a) ──────────────

/// Everything that can go wrong draining a batch of Cloud-primary metric
/// points out of the outbox and into Cloud.
#[derive(Debug, thiserror::Error)]
pub enum MetricDrainError {
    #[error(
        "Could not decode a Temps Cloud telemetry outbox row (id {outbox_id}) as a metric \
         point; dead-lettering it: {reason}"
    )]
    Undecodable { outbox_id: i64, reason: String },

    #[error("Could not build a Temps Cloud insert client: {source}")]
    Client {
        #[source]
        source: temps_cloud_client::CloudError,
    },

    #[error(
        "Could not dead-letter {row_count} Temps Cloud metric outbox row(s) ({reason}); they \
         stay queued, with the attempt this drain claimed given back: {source}"
    )]
    DeadLetter {
        row_count: usize,
        reason: &'static str,
        #[source]
        source: temps_cloud_client::TelemetryOutboxError,
    },

    #[error(
        "Could not read the current Cloud telemetry consent of the projects in a metric batch; \
         nothing was sent, and the batch stays queued with its attempt given back: {source}"
    )]
    Consent {
        #[source]
        source: temps_cloud_client::ConsentLookupError,
    },

    #[error(
        "Temps Cloud telemetry export was switched off, or the Cloud link changed, while a \
         metric batch was being sent; {held_back} row(s) were not sent and stay queued with \
         their attempt given back, and {delivered} row(s) Cloud had already accepted are \
         recorded as delivered"
    )]
    ExportStopped { delivered: usize, held_back: usize },

    #[error(
        "Temps Cloud did not answer an insert into {target_table} ({row_count} row(s)) within \
         {after_secs} s; {dead_lettered} of them used their last attempt and are kept as dead \
         letters, never sent, and the rest stay queued for another attempt"
    )]
    InsertTimedOut {
        target_table: String,
        row_count: usize,
        after_secs: u64,
        dead_lettered: u64,
    },

    #[error(
        "A Cloud telemetry settings change for project(s) {project_ids:?} did not commit within \
         {after_secs} s; nothing was sent, and the metric batch stays queued with its attempt \
         given back"
    )]
    ConsentGateBusy {
        project_ids: Vec<i32>,
        after_secs: u64,
    },

    #[error("Temps Cloud rejected an insert into {target_table} ({row_count} row(s)): {source}")]
    Insert {
        target_table: String,
        row_count: usize,
        #[source]
        source: clickhouse::error::Error,
    },
}

/// What one drain attempt against Cloud's insert surface did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricDrainOutcome {
    pub delivered_ids: Vec<i64>,
    pub dead_lettered_ids: Vec<i64>,
}

/// How many independent locks a [`MetricConsentGate`] spreads projects over.
/// Fixed, so the gate's memory does not grow with the number of projects;
/// two projects sharing a shard only wait for each other, never deadlock.
const METRIC_CONSENT_GATE_SHARDS: usize = 64;

/// How long the drain waits for a consent withdrawal on one of its batch's
/// projects to commit before giving those projects' rows back for a later
/// attempt. A withdrawal's writes give up on a row lock after a few seconds
/// (`CONSENT_WITHDRAWAL_LOCK_TIMEOUT`), so it rarely holds a shard this long.
const METRIC_OFFER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a settings write that withdraws a project's consent waits for a
/// metric offer in flight for that project. An offer holds its projects for
/// at most its consent read and its inserts, each bounded.
pub const CONSENT_WITHDRAWAL_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Orders the metric drain's offers against settings writes that withdraw
/// consent (a fidelity downgrade, analytics leaving Cloud), per project.
///
/// The drain holds the shards of its batch's projects shared from its
/// consent read through its inserts; such a write holds its project's shard
/// exclusively from counting the project's queued rows to its commit. The
/// write therefore waits for an offer already made under the consent it
/// replaces, and an offer that starts later reads the consent it committed.
/// A write for one project does not hold up offers for projects in other
/// shards. One per instance, in memory: the drain and the settings writes run
/// in the same process. No database lock or transaction is held across the
/// network send.
#[derive(Debug, Clone)]
pub struct MetricConsentGate(Arc<[Arc<tokio::sync::RwLock<()>>]>);

impl Default for MetricConsentGate {
    fn default() -> Self {
        Self(
            (0..METRIC_CONSENT_GATE_SHARDS)
                .map(|_| Arc::new(tokio::sync::RwLock::new(())))
                .collect(),
        )
    }
}

/// The shares a metric offer holds, one per distinct shard of its projects.
#[derive(Debug)]
pub struct MetricOffer {
    _shards: Vec<tokio::sync::OwnedRwLockReadGuard<()>>,
}

/// The exclusive hold a consent withdrawal keeps on its project's shard.
#[derive(Debug)]
pub struct ConsentWithdrawal {
    _shard: tokio::sync::OwnedRwLockWriteGuard<()>,
}

impl MetricConsentGate {
    fn shard_of(&self, project_id: i32) -> &Arc<tokio::sync::RwLock<()>> {
        &self.0[self.index_of(project_id)]
    }

    fn index_of(&self, project_id: i32) -> usize {
        project_id.unsigned_abs() as usize % self.0.len()
    }

    /// Held by the drain while it reads its batch's projects' consent and
    /// offers rows under it. Shards are taken in index order, so two offers
    /// never wait on each other in a cycle; a withdrawal holds only one.
    ///
    /// Waits at most `wait` in all. A shard still held by a withdrawal then
    /// is skipped, and the projects in it are returned as blocked: the drain
    /// gives their rows back and offers the rest. Two projects can share a
    /// shard, so a project may be blocked by another project's withdrawal,
    /// but only for this attempt.
    pub async fn offering_within(
        &self,
        project_ids: &[i32],
        wait: std::time::Duration,
    ) -> (MetricOffer, Vec<i32>) {
        let deadline = tokio::time::Instant::now() + wait;
        let mut indexes: Vec<usize> = project_ids.iter().map(|id| self.index_of(*id)).collect();
        indexes.sort_unstable();
        indexes.dedup();
        let mut shards = Vec::with_capacity(indexes.len());
        let mut blocked_indexes = Vec::new();
        for index in indexes {
            // A free shard is taken even once the deadline has passed: the
            // lock is polled before the deadline is checked.
            match tokio::time::timeout_at(deadline, Arc::clone(&self.0[index]).read_owned()).await {
                Ok(shard) => shards.push(shard),
                Err(_elapsed) => blocked_indexes.push(index),
            }
        }
        let blocked = project_ids
            .iter()
            .copied()
            .filter(|id| blocked_indexes.contains(&self.index_of(*id)))
            .collect();
        (MetricOffer { _shards: shards }, blocked)
    }

    /// Held by a settings write for `project_id` from its queue count to its
    /// commit.
    pub async fn withdrawing(&self, project_id: i32) -> ConsentWithdrawal {
        ConsentWithdrawal {
            _shard: Arc::clone(self.shard_of(project_id)).write_owned().await,
        }
    }

    /// Whether a withdrawal for `project_id` could start now.
    #[cfg(test)]
    fn withdrawal_could_start(&self, project_id: i32) -> bool {
        self.shard_of(project_id).try_write().is_ok()
    }
}

/// Where a metric batch's rows go: Temps Cloud's ClickHouse in production.
#[async_trait::async_trait]
trait MetricInsertSink: Send + Sync {
    /// Get ready to insert into `target_table`. May talk to Cloud (the
    /// ClickHouse client fetches the table's schema to validate the rows
    /// against it) but sends no row.
    async fn prepare(
        &self,
        target_table: &str,
    ) -> Result<Box<dyn PreparedMetricInsert>, clickhouse::error::Error>;
}

/// An insert [`MetricInsertSink::prepare`] got ready; nothing is sent until
/// [`PreparedMetricInsert::send`], and dropping it sends nothing.
#[async_trait::async_trait]
trait PreparedMetricInsert: Send {
    async fn send(
        self: Box<Self>,
        rows: &[(i64, CloudMetricRow)],
    ) -> Result<(), clickhouse::error::Error>;
}

struct ClickHouseMetricSink(clickhouse::Client);

#[async_trait::async_trait]
impl MetricInsertSink for ClickHouseMetricSink {
    async fn prepare(
        &self,
        target_table: &str,
    ) -> Result<Box<dyn PreparedMetricInsert>, clickhouse::error::Error> {
        // With validation on (the default) this fetches the table's schema;
        // the insert request itself only starts with the first row written.
        let insert = self.0.insert::<CloudMetricRow>(target_table).await?;
        Ok(Box::new(ClickHousePreparedInsert(insert)))
    }
}

struct ClickHousePreparedInsert(clickhouse::insert::Insert<CloudMetricRow>);

#[async_trait::async_trait]
impl PreparedMetricInsert for ClickHousePreparedInsert {
    async fn send(
        self: Box<Self>,
        rows: &[(i64, CloudMetricRow)],
    ) -> Result<(), clickhouse::error::Error> {
        let mut insert = self.0;
        for (_, row) in rows {
            insert.write(row).await?;
        }
        insert.end().await
    }
}

/// Builds the sink a batch is sent through, from the link as it is now.
type MetricSinkFactory = dyn Fn(
        &temps_cloud_client::CloudLink,
    ) -> Result<Box<dyn MetricInsertSink>, temps_cloud_client::CloudError>
    + Sync;

fn clickhouse_metric_sink(
    link: &temps_cloud_client::CloudLink,
) -> Result<Box<dyn MetricInsertSink>, temps_cloud_client::CloudError> {
    let client = link.clickhouse_insert_client()?;
    Ok(Box::new(ClickHouseMetricSink(client)))
}

/// What happened to one table's rows.
enum TableInsert {
    Sent,
    /// Export was switched off, or the link moved on, while the insert was
    /// being prepared: nothing was sent.
    Refused,
    Failed(clickhouse::error::Error),
    TimedOut,
}

/// How long one table's insert into Cloud may take. The drain holds the
/// [`MetricConsentGate`] across it, so an insert that stalls must not hold
/// back a consent withdrawal indefinitely.
const INSERT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the drain waits for the batch's projects' current consent. The
/// metric worker is the only drain of metric rows, so a stalled read must not
/// hold every project's metrics back; it matches the bound the span outbox
/// and the mirror put on the same read.
const CONSENT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Claim up to `batch_size` pending metric rows, group them by
/// `target_table`, and insert each group into Cloud via
/// [`temps_cloud_client::CloudLink::clickhouse_insert_client`].
///
/// This is the concrete realisation of ADR-043 §2b's "one background task
/// drains the shared table in batches, groups a claimed batch by
/// `(entity_type, target_table)`, and issues one insert per group" for the
/// `metric` entity type specifically. The generic claim/settle mechanics live
/// in [`temps_cloud_client::TelemetryOutbox`] (shared with every future entity
/// type); only the concrete row type (`CloudMetricRow`) and its
/// deserialization are specific to this module, because
/// `Client::insert::<T>()` requires a concrete Rust type and
/// `temps-cloud-client` cannot depend on `temps-otel` to provide one.
///
/// A row that fails to decode as JSON is dead-lettered immediately rather
/// than retried — an undecodable row can never succeed. A row whose Cloud
/// insert fails is left `pending` (via `record_attempt_failure`, called by the
/// caller once this returns) so the shared retry/backoff curve applies.
///
/// Each project's current consent is read just before the inserts: a row
/// whose project no longer allows `queryable` telemetry (its fidelity was
/// lowered, or it was deleted) is dead-lettered, never sent. A downgrade is
/// refused while rows are queued, but an ingest that resolved the project's
/// policy before the downgrade can still enqueue after its check.
pub async fn drain_metric_outbox_batch(
    link: &temps_cloud_client::CloudLink,
    outbox: &temps_cloud_client::TelemetryOutbox,
    consent: &dyn temps_cloud_client::ConsentReprojector,
    gate: &MetricConsentGate,
    batch_size: u32,
) -> Result<MetricDrainOutcome, MetricDrainError> {
    drain_metric_outbox_batch_through(
        link,
        outbox,
        consent,
        gate,
        batch_size,
        &clickhouse_metric_sink,
    )
    .await
}

async fn drain_metric_outbox_batch_through(
    link: &temps_cloud_client::CloudLink,
    outbox: &temps_cloud_client::TelemetryOutbox,
    consent: &dyn temps_cloud_client::ConsentReprojector,
    gate: &MetricConsentGate,
    batch_size: u32,
    sink: &MetricSinkFactory,
) -> Result<MetricDrainOutcome, MetricDrainError> {
    let claimed = outbox
        .claim(batch_size)
        .await
        .map_err(|source| MetricDrainError::Client {
            source: temps_cloud_client::CloudError::Rejected {
                detail: source.to_string(),
            },
        })?;

    let mut by_table: std::collections::BTreeMap<String, Vec<(i64, CloudMetricRow)>> =
        std::collections::BTreeMap::new();
    let mut project_of: std::collections::HashMap<i64, i32> = std::collections::HashMap::new();
    let mut dead_lettered_ids = Vec::new();
    // The rows whose attempt a refusal gives back. Rows given back on their
    // own (a blocked project's) leave it, so a later refusal does not give
    // their attempt back a second time.
    let mut claimed_ids: Vec<i64> = claimed.iter().map(|row| row.id).collect();

    for row in claimed {
        match serde_json::from_slice::<CloudMetricRow>(&row.row_bytes) {
            Ok(metric_row) => {
                project_of.insert(row.id, row.project_id);
                by_table
                    .entry(row.target_table.clone())
                    .or_default()
                    .push((row.id, metric_row))
            }
            Err(error) => {
                tracing::error!(
                    outbox_id = row.id,
                    %error,
                    "Temps Cloud metric outbox row could not be decoded; dead-lettering it \
                     rather than blocking the queue behind it"
                );
                dead_lettered_ids.push(row.id);
            }
        }
    }
    if !dead_lettered_ids.is_empty() {
        const UNDECODABLE: &str = "outbox row could not be decoded as a metric point";
        if let Err(source) = outbox.dead_letter(&dead_lettered_ids, UNDECODABLE).await {
            give_back_claim(outbox, &claimed_ids).await;
            return Err(MetricDrainError::DeadLetter {
                row_count: dead_lettered_ids.len(),
                reason: UNDECODABLE,
                source,
            });
        }
    }

    if by_table.is_empty() {
        return Ok(MetricDrainOutcome {
            delivered_ids: Vec::new(),
            dead_lettered_ids,
        });
    }

    // The insert client and the pseudonyms the rows are checked against are
    // read under one link generation: an enrollment or a disconnect between
    // the two moves it, and the batch is then left for the next attempt
    // rather than checked against one credential and sent with another.
    //
    // Every refusal before an insert is offered gives the claim's attempt
    // back: nothing reached Cloud, so it is not a delivery failure, and
    // counting it would dead-letter rows for the link's state rather than
    // their own.
    let generation = link.mirror_generation();
    let prepared = (|| {
        let client = sink(link)?;
        let mut expected_refs: std::collections::HashMap<i32, String> =
            std::collections::HashMap::new();
        for project_id in project_of.values() {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                expected_refs.entry(*project_id)
            {
                entry.insert(link.pseudonymize_telemetry_id("project", &project_id.to_string())?);
            }
        }
        if link.mirror_generation() != generation {
            return Err(temps_cloud_client::CloudError::Rejected {
                detail: "the Temps Cloud link changed while a metric batch was being prepared; \
                         it is retried under the link as it is now"
                    .to_string(),
            });
        }
        Ok((client, expected_refs))
    })();
    let (client, expected_refs) = match prepared {
        Ok(prepared) => prepared,
        Err(source) => {
            give_back_claim(outbox, &claimed_ids).await;
            return Err(MetricDrainError::Client { source });
        }
    };

    // A row's `project_ref` is the pseudonym of the credential it was queued
    // under. One from another credential was queued for a previous link (an
    // instance disconnected and enrolled again, possibly for another
    // organization) and is never sent under this one. Unlike spans it cannot
    // be written back locally: the row holds only Cloud's projection (no
    // metric type, unit or resource), so it is dead-lettered, with the reason.
    let mut stale_ids = Vec::new();
    for rows in by_table.values_mut() {
        rows.retain(|(id, row)| {
            let current = project_of
                .get(id)
                .and_then(|project_id| expected_refs.get(project_id))
                .is_some_and(|expected| *expected == row.project_ref);
            if !current {
                stale_ids.push(*id);
            }
            current
        });
    }
    by_table.retain(|_, rows| !rows.is_empty());
    if !stale_ids.is_empty() {
        tracing::warn!(
            outbox_ids = ?stale_ids,
            "Temps Cloud metric outbox rows were queued under a previous Cloud credential; \
             dead-lettering them rather than sending them under the current one"
        );
        const STALE: &str =
            "queued under a previous Temps Cloud credential; never sent under the current one";
        if let Err(source) = outbox.dead_letter(&stale_ids, STALE).await {
            // Nothing of this batch was offered yet: every row stays pending
            // with its attempt back, and the next attempt finds the stale ones
            // again. Reporting them settled would send the worker straight
            // back to claim them, spending an attempt each time.
            give_back_claim(outbox, &claimed_ids).await;
            return Err(MetricDrainError::DeadLetter {
                row_count: stale_ids.len(),
                reason: STALE,
                source,
            });
        }
        dead_lettered_ids.extend(stale_ids);
    }

    // Read as late as possible, after everything else that can refuse the
    // batch, so a consent change made while it was being prepared applies.
    // Unlike spans, a metric row has no metered shape to fall back to and no
    // local write-back (it holds only Cloud's projection): one that may no
    // longer leave is dead-lettered with the reason.
    //
    // Held from the consent read until the batch is settled: a settings write
    // that withdraws consent waits for this offer, and a later one cannot
    // commit between the read and the inserts.
    let mut batch_projects: Vec<i32> = by_table
        .values()
        .flatten()
        .filter_map(|(id, _)| project_of.get(id).copied())
        .collect();
    batch_projects.sort_unstable();
    batch_projects.dedup();
    // Only this batch's projects: a withdrawal committing for another
    // project does not hold the batch up. Rows of a project whose shard is
    // still held after the wait are given back; the rest are offered.
    let (_offering, blocked_projects) = gate
        .offering_within(&batch_projects, METRIC_OFFER_WAIT)
        .await;
    if !blocked_projects.is_empty() {
        let given_back =
            hold_back_blocked_projects(outbox, &mut by_table, &project_of, &blocked_projects)
                .await?;
        claimed_ids.retain(|id| !given_back.contains(id));
        batch_projects.retain(|project_id| !blocked_projects.contains(project_id));
    }
    if !batch_projects.is_empty() {
        let read = tokio::time::timeout(
            CONSENT_READ_TIMEOUT,
            consent.current_consent(&batch_projects),
        )
        .await
        .unwrap_or_else(|_elapsed| {
            Err(temps_cloud_client::ConsentLookupError {
                reason: format!(
                    "the read did not answer within {} s",
                    CONSENT_READ_TIMEOUT.as_secs()
                ),
                project_ids: batch_projects.clone(),
            })
        });
        let current = match read {
            Ok(current) => current,
            Err(source) => {
                give_back_claim(outbox, &claimed_ids).await;
                return Err(MetricDrainError::Consent { source });
            }
        };
        let mut withdrawn_ids = Vec::new();
        for rows in by_table.values_mut() {
            rows.retain(|(id, _)| {
                let allowed = project_of
                    .get(id)
                    .is_some_and(|project_id| current.allows_queryable(*project_id));
                if !allowed {
                    withdrawn_ids.push(*id);
                }
                allowed
            });
        }
        by_table.retain(|_, rows| !rows.is_empty());
        if !withdrawn_ids.is_empty() {
            tracing::warn!(
                outbox_ids = ?withdrawn_ids,
                "Temps Cloud metric outbox rows belong to projects that no longer allow \
                 queryable Cloud telemetry; dead-lettering them rather than sending them"
            );
            const WITHDRAWN: &str = "captured while the project allowed queryable Cloud \
                                     telemetry; its consent no longer does, so it is never sent";
            if let Err(source) = outbox.dead_letter(&withdrawn_ids, WITHDRAWN).await {
                give_back_claim(outbox, &claimed_ids).await;
                return Err(MetricDrainError::DeadLetter {
                    row_count: withdrawn_ids.len(),
                    reason: WITHDRAWN,
                    source,
                });
            }
            dead_lettered_ids.extend(withdrawn_ids);
        }
    }

    // `client` holds the credential it was built with, so it would keep
    // sending after export is switched off or the link moves on (both bump
    // the generation). The link is checked again before every insert,
    // including the first, which follows the consent read above: an operator
    // who switches export off while it waits stops the batch here.
    let export_open = || link.telemetry_enabled() && link.mirror_generation() == generation;
    let tables: Vec<(String, Vec<(i64, CloudMetricRow)>)> = by_table.into_iter().collect();
    let mut delivered_ids = Vec::new();
    let mut held_back: Vec<i64> = Vec::new();
    for (index, (target_table, rows)) in tables.iter().enumerate() {
        if !export_open() {
            held_back = tables[index..]
                .iter()
                .flat_map(|(_, rows)| rows.iter().map(|(id, _)| *id))
                .collect();
            break;
        }
        match insert_table(client.as_ref(), target_table, rows, &export_open).await {
            TableInsert::Sent => delivered_ids.extend(rows.iter().map(|(id, _)| *id)),
            TableInsert::Refused => {
                held_back = tables[index..]
                    .iter()
                    .flat_map(|(_, rows)| rows.iter().map(|(id, _)| *id))
                    .collect();
                break;
            }
            TableInsert::TimedOut => {
                return Err(failed_insert(outbox, target_table, rows, None).await);
            }
            TableInsert::Failed(source) => {
                return Err(failed_insert(outbox, target_table, rows, Some(source)).await);
            }
        }
    }

    if !delivered_ids.is_empty() {
        outbox
            .mark_delivered(&delivered_ids)
            .await
            .map_err(|source| MetricDrainError::Client {
                source: temps_cloud_client::CloudError::Rejected {
                    detail: source.to_string(),
                },
            })?;
    }

    if !held_back.is_empty() {
        tracing::warn!(
            outbox_ids = ?held_back,
            delivered = delivered_ids.len(),
            "Temps Cloud telemetry export was switched off or the Cloud link changed while a \
             metric batch was being sent; the rest of the batch stays queued"
        );
        give_back_claim(outbox, &held_back).await;
        return Err(MetricDrainError::ExportStopped {
            delivered: delivered_ids.len(),
            held_back: held_back.len(),
        });
    }

    Ok(MetricDrainOutcome {
        delivered_ids,
        dead_lettered_ids,
    })
}

/// Send one table's rows, within [`INSERT_TIMEOUT`].
///
/// Preparing the insert is a round trip to Cloud (the schema fetch). Export
/// switched off, or the link moved on, while it was in flight refuses the
/// table before the first row starts the insert request.
async fn insert_table(
    sink: &dyn MetricInsertSink,
    target_table: &str,
    rows: &[(i64, CloudMetricRow)],
    export_open: &(dyn Fn() -> bool + Sync),
) -> TableInsert {
    tokio::time::timeout(INSERT_TIMEOUT, async {
        let prepared = match sink.prepare(target_table).await {
            Ok(prepared) => prepared,
            Err(source) => return TableInsert::Failed(source),
        };
        if !export_open() {
            return TableInsert::Refused;
        }
        match prepared.send(rows).await {
            Ok(()) => TableInsert::Sent,
            Err(source) => TableInsert::Failed(source),
        }
    })
    .await
    .unwrap_or(TableInsert::TimedOut)
}

/// Record a failed insert on its rows and build the error the drain returns.
/// `source` is `None` when the insert timed out.
///
/// The rows stay `pending` (not dead-lettered): a failed insert may be
/// transient (Cloud restart, network blip), so they stay eligible for
/// `claim()` again while `attempts` allows it, exactly like `SpanOutbox`'s
/// worker leaves a failed shipment for the shared retry/backoff curve. Rows on
/// their last attempt become dead letters, and a timeout says how many.
async fn failed_insert(
    outbox: &temps_cloud_client::TelemetryOutbox,
    target_table: &str,
    rows: &[(i64, CloudMetricRow)],
    source: Option<clickhouse::error::Error>,
) -> MetricDrainError {
    let ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
    match source {
        Some(source) => {
            let _ = outbox
                .record_attempt_failure(&ids, &source.to_string())
                .await;
            MetricDrainError::Insert {
                target_table: target_table.to_string(),
                row_count: rows.len(),
                source,
            }
        }
        None => {
            let reason = format!(
                "Temps Cloud did not answer an insert into {target_table} ({} row(s)) within {} s",
                rows.len(),
                INSERT_TIMEOUT.as_secs()
            );
            // A failure to record it leaves the rows pending with the
            // attempt spent, so none of them became a dead letter.
            let dead_lettered = outbox
                .record_attempt_failure(&ids, &reason)
                .await
                .unwrap_or(0);
            MetricDrainError::InsertTimedOut {
                target_table: target_table.to_string(),
                row_count: rows.len(),
                after_secs: INSERT_TIMEOUT.as_secs(),
                dead_lettered,
            }
        }
    }
}

/// Take the rows of `blocked` projects out of the batch and give their
/// attempts back: a consent withdrawal sharing their gate shard did not
/// commit in time. The rest of the batch is still offered; a batch with
/// nothing left is reported as [`MetricDrainError::ConsentGateBusy`].
/// Returns the ids whose attempt was given back.
async fn hold_back_blocked_projects(
    outbox: &temps_cloud_client::TelemetryOutbox,
    by_table: &mut std::collections::BTreeMap<String, Vec<(i64, CloudMetricRow)>>,
    project_of: &std::collections::HashMap<i64, i32>,
    blocked: &[i32],
) -> Result<Vec<i64>, MetricDrainError> {
    let mut blocked_ids = Vec::new();
    for rows in by_table.values_mut() {
        rows.retain(|(id, _)| {
            let is_blocked = project_of
                .get(id)
                .is_some_and(|project_id| blocked.contains(project_id));
            if is_blocked {
                blocked_ids.push(*id);
            }
            !is_blocked
        });
    }
    by_table.retain(|_, rows| !rows.is_empty());
    give_back_claim(outbox, &blocked_ids).await;
    if by_table.is_empty() {
        return Err(MetricDrainError::ConsentGateBusy {
            project_ids: blocked.to_vec(),
            after_secs: METRIC_OFFER_WAIT.as_secs(),
        });
    }
    tracing::warn!(
        project_ids = ?blocked,
        outbox_ids = ?blocked_ids,
        after_secs = METRIC_OFFER_WAIT.as_secs(),
        "A Cloud telemetry settings change sharing these projects' consent shard did not \
         commit in time; their metric rows are given back for a later attempt and the rest \
         of the batch is offered"
    );
    Ok(blocked_ids)
}

/// Return a claim's attempt for rows this drain never offered to Cloud.
///
/// Only rows still pending are touched, so passing the whole claim after some
/// rows were settled is safe. A failure is logged, not returned: the drain is
/// already failing for the reason it reports, and the rows stay queued either
/// way, only with the attempt spent.
async fn give_back_claim(outbox: &temps_cloud_client::TelemetryOutbox, ids: &[i64]) {
    if let Err(error) = outbox.release_claim(ids).await {
        tracing::error!(
            rows = ids.len(),
            first_id = ids.first().copied(),
            last_id = ids.last().copied(),
            %error,
            "Could not give back the attempt of Temps Cloud metric outbox rows that were never \
             offered to Cloud; they stay queued with the attempt spent"
        );
    }
}

/// How long the worker sleeps after an empty claim, matching
/// [`temps_cloud_client::outbox_worker::IDLE_POLL_INTERVAL`] so the two
/// drain loops feel like one system to an operator watching logs.
pub use temps_cloud_client::outbox_worker::{BASE_BACKOFF, IDLE_POLL_INTERVAL, MAX_BACKOFF};

/// How often the metric worker does its upkeep ([`sweep_metric_outbox`]),
/// whatever the drains in between returned. A queue that never empties, or a
/// drain that fails every cycle (export switched off with rows still queued),
/// must not stop dead letters being redacted on schedule.
pub const METRIC_OUTBOX_UPKEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs [`drain_metric_outbox_batch`] until `cancel_rx` is signalled.
///
/// Same shape as `temps_cloud_client::outbox_worker::run` (drain until idle,
/// then poll; back off on failure up to [`MAX_BACKOFF`]) but specific to
/// metrics because the concrete insert type (`CloudMetricRow`) has to live in
/// this crate — see the module docs on why `temps-cloud-client` cannot own
/// this loop itself.
pub async fn run_metric_outbox_worker(
    link: Arc<temps_cloud_client::CloudLink>,
    outbox: Arc<temps_cloud_client::TelemetryOutbox>,
    consent: Arc<dyn temps_cloud_client::ConsentReprojector>,
    gate: MetricConsentGate,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    let mut backoff = BASE_BACKOFF;
    // Upkeep runs on elapsed time, first on the first cycle, not after an
    // idle drain: see `METRIC_OUTBOX_UPKEEP_INTERVAL`.
    let mut upkeep_due = tokio::time::Instant::now();
    loop {
        if *cancel_rx.borrow() {
            return;
        }
        if tokio::time::Instant::now() >= upkeep_due {
            sweep_metric_outbox(&outbox).await;
            upkeep_due = tokio::time::Instant::now() + METRIC_OUTBOX_UPKEEP_INTERVAL;
        }

        match drain_metric_outbox_batch(
            &link,
            &outbox,
            consent.as_ref(),
            &gate,
            temps_cloud_client::OUTBOX_BATCH_SIZE,
        )
        .await
        {
            Ok(outcome)
                if outcome.delivered_ids.is_empty() && outcome.dead_lettered_ids.is_empty() =>
            {
                backoff = BASE_BACKOFF;
                tokio::select! {
                    _ = tokio::time::sleep(IDLE_POLL_INTERVAL) => {}
                    _ = cancel_rx.changed() => {}
                }
            }
            Ok(_) => {
                // Work was done; loop again immediately to drain until idle,
                // same rationale as the span worker's "drains until idle
                // instead" design (see `outbox_worker` module docs).
                backoff = BASE_BACKOFF;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    backoff_secs = backoff.as_secs(),
                    "Temps Cloud metric outbox drain failed; backing off"
                );
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = cancel_rx.changed() => {}
                }
                backoff = (backoff.max(BASE_BACKOFF) * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// Upkeep of the metric rows in the outbox, the counterpart of the span
/// worker's idle sweep: delete settled rows past their retention, drop the
/// content of dead letters past theirs (keeping the failure record), remove
/// rows whose project is gone, and re-read the queue size. Failures are
/// logged; the next upkeep tries again.
async fn sweep_metric_outbox(outbox: &temps_cloud_client::TelemetryOutbox) {
    if let Err(error) = outbox.sweep_settled().await {
        tracing::warn!(%error, "Temps Cloud metric outbox sweep failed");
    }
    match outbox.redact_expired_dead_letters().await {
        Ok(0) => {}
        Ok(rows) => tracing::info!(
            rows,
            "Removed the content of dead-lettered Temps Cloud metric rows past their \
             retention; the failure record itself is kept"
        ),
        Err(error) => tracing::warn!(
            %error,
            "Could not redact expired Temps Cloud metric dead letters"
        ),
    }
    match outbox.purge_orphaned().await {
        Ok(0) => {}
        Ok(rows) => tracing::info!(
            rows,
            "Removed queued Temps Cloud metric rows whose project no longer exists"
        ),
        Err(error) => tracing::warn!(
            %error,
            "Could not purge orphaned Temps Cloud metric outbox rows"
        ),
    }
    if let Err(error) = outbox.resync().await {
        tracing::warn!(%error, "Temps Cloud metric outbox resync failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The idle sweep reaches the metric rows: settled rows are deleted,
    /// expired dead letters lose their content, orphans are purged.
    #[tokio::test]
    async fn the_idle_sweep_redacts_expired_metric_dead_letters() {
        let done = || sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 0,
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_exec_results(vec![done(), done(), done()])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );

        sweep_metric_outbox(&outbox).await;

        drop(outbox);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("the only handle")
                .into_transaction_log()
        );
        assert!(
            log.contains("SET payload_row = NULL, payload_bytes = 0"),
            "expired dead letters are redacted: {log}"
        );
        assert!(
            log.contains("DELETE FROM cloud_telemetry_outbox"),
            "settled and orphaned rows are removed: {log}"
        );
        assert!(log.contains("metric"), "{log}");
    }

    /// The upkeep runs on schedule even when every drain fails, as it does
    /// while export is off with rows still queued: dead letters past their
    /// retention are still redacted.
    #[tokio::test(start_paused = true)]
    async fn upkeep_runs_on_schedule_while_every_drain_fails() {
        // No canned results: every claim fails, so every cycle backs off.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection(),
        );
        let outbox = Arc::new(temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        ));
        let dir = tempfile::tempdir().expect("temp dir");
        let link = Arc::new(CloudLink::load(dir.path().to_path_buf(), "0.1.0-test"));
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(run_metric_outbox_worker(
            link,
            outbox.clone(),
            Arc::new(QueryableConsent),
            MetricConsentGate::default(),
            cancel_rx,
        ));

        // Three upkeep intervals of failing drains.
        tokio::time::sleep(METRIC_OUTBOX_UPKEEP_INTERVAL * 3).await;
        cancel_tx.send(true).expect("the worker is listening");
        worker.await.expect("the worker stops when cancelled");

        drop(outbox);
        let log = format!(
            "{:?}",
            Arc::try_unwrap(db)
                .expect("the only handle")
                .into_transaction_log()
        );
        let sweeps = log
            .matches("SET payload_row = NULL, payload_bytes = 0")
            .count();
        assert!(
            sweeps >= 2,
            "the upkeep ran {sweeps} time(s) in three intervals of failing drains: {log}"
        );
    }

    /// `refuse_unsupported` needs no live link — construct an unenrolled one
    /// so the pure validation logic is testable without a Cloud tenant.
    fn source() -> CloudTelemetryMetricSource {
        let dir = tempfile::tempdir().expect("temp dir");
        let link = CloudLink::load(dir.path().to_path_buf(), "0.1.0-test");
        CloudTelemetryMetricSource::new(Arc::new(link))
    }

    #[test]
    fn a_quantile_request_is_refused_rather_than_answered_wrongly() {
        let query = MetricQuery {
            project_id: 7,
            aggregation: MetricAggregation::Quantile(0.95),
            ..Default::default()
        };
        let error = source()
            .refuse_unsupported(&query)
            .expect_err("Cloud's scalar schema cannot answer a quantile request");
        assert!(error.to_string().contains("Quantile"), "{error}");
        assert!(error.to_string().contains("local"), "{error}");
    }

    #[test]
    fn a_grouped_query_is_refused_and_names_the_requested_keys() {
        let query = MetricQuery {
            project_id: 7,
            group_by: vec!["service.name".to_string()],
            ..Default::default()
        };
        let error = source()
            .refuse_unsupported(&query)
            .expect_err("Cloud's scalar schema has no per-group series key");
        assert!(error.to_string().contains("service.name"), "{error}");
    }

    #[test]
    fn an_ungrouped_scalar_query_is_accepted() {
        let query = MetricQuery {
            project_id: 7,
            aggregation: MetricAggregation::Avg,
            ..Default::default()
        };
        assert!(source().refuse_unsupported(&query).is_ok());
    }

    #[test]
    fn every_bind_in_filters_has_exactly_one_placeholder() {
        let query = MetricQuery {
            project_id: 7,
            metric_name: Some("http.server.duration".into()),
            start_time: Some(Utc::now() - chrono::Duration::hours(1)),
            end_time: Some(Utc::now()),
            service_name: Some("api".into()),
            environment: Some("production".into()),
            label_filters: vec![("route".to_string(), "/health".to_string())],
            ..Default::default()
        };
        let (clause, binds) = source().filters(&query);
        // The leading `project_ref = ?` placeholder is bound separately by
        // `bind_all` and deliberately excluded from `binds` (see `filters`'s
        // docs); every placeholder after it must have exactly one entry.
        let placeholder_count = clause.matches('?').count();
        assert_eq!(
            placeholder_count,
            binds.len() + 1,
            "a mismatch here silently filters on the wrong column: {clause}"
        );
    }

    #[test]
    fn an_unfiltered_query_still_scopes_to_the_project() {
        let (clause, binds) = source().filters(&MetricQuery {
            project_id: 7,
            ..Default::default()
        });
        assert_eq!(clause, "project_ref = ?");
        assert!(binds.is_empty());
    }

    // ── drain_metric_outbox_batch ───────────────────────────────────────

    fn metric_outbox_claim_row(
        id: i64,
        project_id: i32,
        target_table: &str,
        row_bytes: Vec<u8>,
    ) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        // Same shape as `TelemetryOutbox`'s own `claimed_generic_row_mock` —
        // duplicated here rather than exported cross-crate for tests-only
        // use, matching how other `MockDatabase` row builders in this
        // codebase stay local to the file whose decode path they exercise.
        let bytes_len = row_bytes.len() as i32;
        let mut row: std::collections::BTreeMap<&str, sea_orm::Value> =
            std::collections::BTreeMap::new();
        row.insert("id", id.into());
        row.insert("project_id", project_id.into());
        row.insert("target_table", Some(target_table.to_string()).into());
        row.insert("payload_row", Some(row_bytes).into());
        row.insert("payload_bytes", bytes_len.into());
        row.insert("enqueued_at", chrono::Utc::now().into());
        row
    }

    /// What `settle`'s `UPDATE … RETURNING payload_bytes` gives back for one row.
    fn settled_row() -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        std::collections::BTreeMap::from([("payload_bytes", 64_i32.into())])
    }

    /// A link enrolled under `current-token`, with telemetry export on.
    fn linked_metric_link(directory: &tempfile::TempDir) -> temps_cloud_client::CloudLink {
        let state_path = directory.path().join("cloud-link/state.json");
        let mut state = temps_cloud_client::EnrollmentState::new("https://cloud.test/");
        state.token = Some("current-token".to_string());
        state.tenant_id = Some(uuid::Uuid::new_v4());
        state.save(&state_path).expect("persist enrollment state");
        let link = temps_cloud_client::CloudLink::load(directory.path().to_path_buf(), "test");
        link.set_feature_switches(temps_cloud_client::CloudFeatureSwitches {
            telemetry: true,
            backups: false,
            notifications: false,
            console_access: false,
        })
        .expect("enable telemetry export");
        link
    }

    /// Every project asked about may send queryable telemetry.
    struct QueryableConsent;

    #[async_trait::async_trait]
    impl temps_cloud_client::ConsentReprojector for QueryableConsent {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<temps_cloud_client::AttributeConsent, temps_cloud_client::ConsentLookupError>
        {
            Ok(temps_cloud_client::AttributeConsent::new(
                project_ids
                    .iter()
                    .map(|id| {
                        (
                            *id,
                            temps_cloud_client::ProjectConsent::Queryable {
                                allowed_keys: Default::default(),
                            },
                        )
                    })
                    .collect(),
            ))
        }
    }

    /// Every project asked about has lowered its fidelity.
    struct MeteredOnlyConsent;

    #[async_trait::async_trait]
    impl temps_cloud_client::ConsentReprojector for MeteredOnlyConsent {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<temps_cloud_client::AttributeConsent, temps_cloud_client::ConsentLookupError>
        {
            Ok(temps_cloud_client::AttributeConsent::new(
                project_ids
                    .iter()
                    .map(|id| (*id, temps_cloud_client::ProjectConsent::MeteredOnly))
                    .collect(),
            ))
        }
    }

    /// The consent cannot be read.
    struct UnreadableConsent;

    #[async_trait::async_trait]
    impl temps_cloud_client::ConsentReprojector for UnreadableConsent {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<temps_cloud_client::AttributeConsent, temps_cloud_client::ConsentLookupError>
        {
            Err(temps_cloud_client::ConsentLookupError {
                project_ids: project_ids.to_vec(),
                reason: "connection reset".to_string(),
            })
        }
    }

    /// The operator switches telemetry export off while the consent is being
    /// read; the project still answers queryable.
    struct SwitchesExportOffWhileReading<'a> {
        link: &'a temps_cloud_client::CloudLink,
    }

    #[async_trait::async_trait]
    impl temps_cloud_client::ConsentReprojector for SwitchesExportOffWhileReading<'_> {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<temps_cloud_client::AttributeConsent, temps_cloud_client::ConsentLookupError>
        {
            self.link
                .set_feature_switches(temps_cloud_client::CloudFeatureSwitches::default())
                .expect("switch telemetry export off");
            QueryableConsent.current_consent(project_ids).await
        }
    }

    /// The consent read never answers (a lock held on `projects`).
    struct StalledConsent;

    #[async_trait::async_trait]
    impl temps_cloud_client::ConsentReprojector for StalledConsent {
        async fn current_consent(
            &self,
            _project_ids: &[i32],
        ) -> Result<temps_cloud_client::AttributeConsent, temps_cloud_client::ConsentLookupError>
        {
            std::future::pending().await
        }
    }

    /// A claim of one row whose drain gives the attempt back: the claim, then
    /// the release.
    fn claim_then_give_back(
        link: &temps_cloud_client::CloudLink,
        id: i64,
    ) -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![current_row_claim(link, id)]])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        )
    }

    fn assert_claimed_then_given_back(db: Arc<sea_orm::DatabaseConnection>) {
        let log = Arc::try_unwrap(db)
            .expect("the only handle")
            .into_transaction_log();
        assert_eq!(log.len(), 2, "claim, then give the attempt back: {log:?}");
        assert!(
            format!("{:?}", log[1]).contains("attempts = GREATEST(attempts - 1, 0)"),
            "{:?}",
            log[1]
        );
    }

    /// Records whether a consent withdrawal could have committed while the
    /// drain was reading consent; answers queryable.
    struct ObservesTheGate<'a> {
        gate: &'a MetricConsentGate,
        withdrawal_could_commit: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl temps_cloud_client::ConsentReprojector for ObservesTheGate<'_> {
        async fn current_consent(
            &self,
            project_ids: &[i32],
        ) -> Result<temps_cloud_client::AttributeConsent, temps_cloud_client::ConsentLookupError>
        {
            self.withdrawal_could_commit.store(
                project_ids
                    .iter()
                    .any(|project_id| self.gate.withdrawal_could_start(*project_id)),
                std::sync::atomic::Ordering::SeqCst,
            );
            QueryableConsent.current_consent(project_ids).await
        }
    }

    /// A downgrade's commit must not land between the drain's consent read
    /// and its inserts: the drain holds the gate across both, and lets go
    /// once the batch is settled.
    #[tokio::test]
    async fn the_drain_holds_off_consent_withdrawals_from_its_consent_read_to_its_inserts() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![current_row_claim(&link, 8)]])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db,
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let gate = MetricConsentGate::default();
        let consent = ObservesTheGate {
            gate: &gate,
            withdrawal_could_commit: std::sync::atomic::AtomicBool::new(true),
        };

        // The insert client points at an unreachable backend: the insert
        // fails, which is enough to see the gate held and then released.
        let _ = drain_metric_outbox_batch(&link, &outbox, &consent, &gate, 10).await;

        assert!(
            !consent
                .withdrawal_could_commit
                .load(std::sync::atomic::Ordering::SeqCst),
            "a withdrawal could have committed during the consent read"
        );
        assert!(
            gate.withdrawal_could_start(9),
            "the drain lets go of the gate once the batch is settled"
        );
    }

    /// A sink that records the rows that reached it. It can switch export
    /// off while the insert is being prepared (the schema fetch), or never
    /// answer the send.
    #[derive(Clone, Default)]
    struct RecordingSink {
        switch_export_off_while_preparing: Option<Arc<temps_cloud_client::CloudLink>>,
        stall_send: bool,
        sent_rows: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct RecordingInsert {
        stall_send: bool,
        sent_rows: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl MetricInsertSink for RecordingSink {
        async fn prepare(
            &self,
            _target_table: &str,
        ) -> Result<Box<dyn PreparedMetricInsert>, clickhouse::error::Error> {
            if let Some(link) = self.switch_export_off_while_preparing.as_ref() {
                link.set_feature_switches(temps_cloud_client::CloudFeatureSwitches::default())
                    .expect("switch telemetry export off");
            }
            Ok(Box::new(RecordingInsert {
                stall_send: self.stall_send,
                sent_rows: Arc::clone(&self.sent_rows),
            }))
        }
    }

    #[async_trait::async_trait]
    impl PreparedMetricInsert for RecordingInsert {
        async fn send(
            self: Box<Self>,
            rows: &[(i64, CloudMetricRow)],
        ) -> Result<(), clickhouse::error::Error> {
            if self.stall_send {
                std::future::pending::<()>().await;
            }
            self.sent_rows
                .fetch_add(rows.len(), std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    async fn drain_through(
        link: &temps_cloud_client::CloudLink,
        outbox: &temps_cloud_client::TelemetryOutbox,
        gate: &MetricConsentGate,
        sink: &RecordingSink,
    ) -> Result<MetricDrainOutcome, MetricDrainError> {
        let sink = sink.clone();
        let factory = move |_: &temps_cloud_client::CloudLink| -> Result<
            Box<dyn MetricInsertSink>,
            temps_cloud_client::CloudError,
        > { Ok(Box::new(sink.clone())) };
        drain_metric_outbox_batch_through(link, outbox, &QueryableConsent, gate, 10, &factory).await
    }

    /// A claim of one row that is then delivered: the claim, then the settle.
    fn claim_then_deliver(
        link: &temps_cloud_client::CloudLink,
        id: i64,
    ) -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![current_row_claim(link, id)]])
                .append_query_results(vec![vec![settled_row()]])
                .into_connection(),
        )
    }

    /// The ClickHouse client fetches the table's schema before the first row
    /// is written. Export switched off during that round trip must stop the
    /// batch before any row is sent, with the attempt given back.
    #[tokio::test]
    async fn export_switched_off_while_the_insert_is_prepared_sends_no_row() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = Arc::new(linked_metric_link(&directory));
        let db = claim_then_give_back(&link, 11);
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let sink = RecordingSink {
            switch_export_off_while_preparing: Some(Arc::clone(&link)),
            ..Default::default()
        };

        let error = drain_through(&link, &outbox, &MetricConsentGate::default(), &sink)
            .await
            .expect_err("a batch whose export was switched off is not sent");

        assert!(
            matches!(
                error,
                MetricDrainError::ExportStopped {
                    delivered: 0,
                    held_back: 1
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            sink.sent_rows.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no row reached Cloud"
        );
        drop(outbox);
        assert_claimed_then_given_back(db);
    }

    #[tokio::test]
    async fn a_prepared_insert_is_sent_while_export_stays_on() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            claim_then_deliver(&link, 12),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let sink = RecordingSink::default();

        let outcome = drain_through(&link, &outbox, &MetricConsentGate::default(), &sink)
            .await
            .expect("the batch is delivered");

        assert_eq!(outcome.delivered_ids, vec![12]);
        assert_eq!(sink.sent_rows.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A timed-out insert on the rows' last attempt turns them into dead
    /// letters; the error says so instead of promising a retry.
    #[tokio::test(start_paused = true)]
    async fn an_insert_that_times_out_on_its_last_attempt_reports_its_dead_letters() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![current_row_claim(&link, 13)]])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![settled_row()]])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db,
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let sink = RecordingSink {
            stall_send: true,
            ..Default::default()
        };

        let error = drain_through(&link, &outbox, &MetricConsentGate::default(), &sink)
            .await
            .expect_err("an unanswered insert times out");

        assert!(
            matches!(
                error,
                MetricDrainError::InsertTimedOut {
                    row_count: 1,
                    dead_lettered: 1,
                    ..
                }
            ),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("1 of them used their last attempt"),
            "{message}"
        );
        assert!(!message.contains("are retried"), "{message}");
    }

    /// A consent withdrawal in progress for one project does not hold up
    /// delivery of another project's metrics.
    #[tokio::test]
    async fn a_withdrawal_for_another_project_does_not_hold_up_a_batch() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            claim_then_deliver(&link, 14),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let gate = MetricConsentGate::default();
        // The batch's row belongs to project 9; project 10 is in another shard.
        let _withdrawal = gate.withdrawing(10).await;

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drain_through(&link, &outbox, &gate, &RecordingSink::default()),
        )
        .await
        .expect("the batch is not held up by another project's withdrawal")
        .expect("the batch is delivered");

        assert_eq!(outcome.delivered_ids, vec![14]);
    }

    #[tokio::test]
    async fn an_offer_waits_only_for_a_withdrawal_on_one_of_its_projects() {
        let gate = MetricConsentGate::default();
        let withdrawal = gate.withdrawing(1).await;

        let wait = std::time::Duration::from_millis(50);
        let (_offer, blocked) = gate.offering_within(&[2, 3], wait).await;
        assert!(blocked.is_empty(), "other projects are not held up");
        let (offer, blocked) = gate.offering_within(&[2, 1], wait).await;
        assert_eq!(
            blocked,
            vec![1],
            "only the withdrawing project is blocked once the wait is over"
        );
        assert!(
            gate.shard_of(2).try_write().is_err(),
            "the other project's shard is held for the offer"
        );
        drop(offer);

        drop(withdrawal);
        let (_offer, blocked) = gate.offering_within(&[2, 1], wait).await;
        assert!(
            blocked.is_empty(),
            "the offer goes ahead once the withdrawal committed"
        );
    }

    /// Projects 1 and 65 share a gate shard. A withdrawal for 65 that does not
    /// commit in time holds back only project 1's rows: another project's rows
    /// in the same batch are still delivered.
    #[tokio::test(start_paused = true)]
    async fn a_shard_collision_holds_back_only_the_blocked_projects_rows() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![
                    row_claim_for(&link, 21, 1),
                    row_claim_for(&link, 22, 2),
                ]])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_results(vec![vec![settled_row()]])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let gate = MetricConsentGate::default();
        let _withdrawal = gate.withdrawing(65).await;
        let sink = RecordingSink::default();

        let outcome = drain_through(&link, &outbox, &gate, &sink)
            .await
            .expect("the unblocked project's rows are delivered");

        assert_eq!(outcome.delivered_ids, vec![22]);
        assert_eq!(sink.sent_rows.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(outbox);
        let log = Arc::try_unwrap(db)
            .expect("the only handle")
            .into_transaction_log();
        let given_back = format!("{:?}", log[1]);
        assert!(
            given_back.contains("attempts = GREATEST(attempts - 1, 0)")
                && given_back.contains("BigInt(Some(21))")
                && !given_back.contains("BigInt(Some(22))"),
            "only project 1's row is given back: {given_back}"
        );
    }

    /// The insert client was built, and the generation checked, before the
    /// consent read. Export switched off during the read must still stop
    /// the batch: nothing is inserted and the attempt is given back.
    #[tokio::test]
    async fn export_switched_off_during_the_consent_read_sends_nothing() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let db = claim_then_give_back(&link, 6);
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );

        let error = drain_metric_outbox_batch(
            &link,
            &outbox,
            &SwitchesExportOffWhileReading { link: &link },
            &MetricConsentGate::default(),
            10,
        )
        .await
        .expect_err("a batch whose export was switched off is not sent");

        assert!(
            matches!(
                error,
                MetricDrainError::ExportStopped {
                    delivered: 0,
                    held_back: 1
                }
            ),
            "{error:?}"
        );
        drop(outbox);
        assert_claimed_then_given_back(db);
    }

    /// A consent read that never answers gives up at its deadline, so the
    /// only metric worker keeps moving (and can see cancellation).
    #[tokio::test(start_paused = true)]
    async fn a_stalled_consent_read_gives_up_at_its_deadline_and_gives_the_attempt_back() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let db = claim_then_give_back(&link, 7);
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );

        let started = tokio::time::Instant::now();
        let error = drain_metric_outbox_batch(
            &link,
            &outbox,
            &StalledConsent,
            &MetricConsentGate::default(),
            10,
        )
        .await
        .expect_err("a batch whose consent never answers is not sent");
        assert_eq!(
            started.elapsed(),
            CONSENT_READ_TIMEOUT,
            "the drain waits for the consent read exactly until its deadline"
        );

        match &error {
            MetricDrainError::Consent { source } => {
                assert_eq!(source.project_ids, vec![9]);
                assert!(source.reason.contains("within 10 s"), "{error}");
            }
            other => panic!("expected a consent error, got {other:?}"),
        }
        drop(outbox);
        assert_claimed_then_given_back(db);
    }

    /// A blocked project's rows get their attempt back once. When the
    /// consent read for the rest of the batch then fails, only the rest get
    /// theirs back: giving the blocked rows a second one would let them retry
    /// past the attempt limit.
    #[tokio::test(start_paused = true)]
    async fn a_failed_consent_read_does_not_give_a_blocked_rows_attempt_back_twice() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let released = || sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![
                    row_claim_for(&link, 31, 1),
                    row_claim_for(&link, 32, 2),
                ]])
                .append_exec_results(vec![released(), released()])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let gate = MetricConsentGate::default();
        let _withdrawal = gate.withdrawing(65).await;
        let sink = RecordingSink::default();
        let factory = move |_: &temps_cloud_client::CloudLink| -> Result<
            Box<dyn MetricInsertSink>,
            temps_cloud_client::CloudError,
        > { Ok(Box::new(sink.clone())) };

        let error = drain_metric_outbox_batch_through(
            &link,
            &outbox,
            &UnreadableConsent,
            &gate,
            10,
            &factory,
        )
        .await
        .expect_err("an unreadable consent sends nothing");

        assert!(
            matches!(error, MetricDrainError::Consent { .. }),
            "{error:?}"
        );
        drop(outbox);
        let log = Arc::try_unwrap(db)
            .expect("the only handle")
            .into_transaction_log();
        assert_eq!(log.len(), 3, "claim, then two releases: {log:?}");
        let blocked = format!("{:?}", log[1]);
        let rest = format!("{:?}", log[2]);
        assert!(
            blocked.contains("BigInt(Some(31))") && !blocked.contains("BigInt(Some(32))"),
            "the blocked project's row is given back first: {blocked}"
        );
        assert!(
            rest.contains("BigInt(Some(32))") && !rest.contains("BigInt(Some(31))"),
            "the blocked row's attempt is not given back again: {rest}"
        );
    }

    /// A batch whose every project is blocked by a withdrawal is given back
    /// whole, and the drain says which projects waited.
    #[tokio::test(start_paused = true)]
    async fn a_batch_blocked_for_all_its_projects_is_given_back() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let db = claim_then_give_back(&link, 23);
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let gate = MetricConsentGate::default();
        let _withdrawal = gate.withdrawing(9).await;
        let sink = RecordingSink::default();

        let error = drain_through(&link, &outbox, &gate, &sink)
            .await
            .expect_err("nothing can be offered while the withdrawal holds the shard");

        assert!(
            matches!(&error, MetricDrainError::ConsentGateBusy { project_ids, .. } if project_ids == &vec![9]),
            "{error:?}"
        );
        assert_eq!(sink.sent_rows.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(outbox);
        assert_claimed_then_given_back(db);
    }

    /// A current-credential row for project 9, claimed as outbox row `id`.
    fn current_row_claim(
        link: &temps_cloud_client::CloudLink,
        id: i64,
    ) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        row_claim_for(link, id, 9)
    }

    /// A current-credential row for `project_id`, claimed as outbox row `id`.
    fn row_claim_for(
        link: &temps_cloud_client::CloudLink,
        id: i64,
        project_id: i32,
    ) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        let row = CloudMetricRow {
            project_ref: link
                .pseudonymize_telemetry_id("project", &project_id.to_string())
                .expect("a linked link pseudonymizes"),
            ..sample_metric_row()
        };
        metric_outbox_claim_row(
            id,
            project_id,
            "otel_metrics",
            serde_json::to_vec(&row).expect("serialize test row"),
        )
    }

    /// An ingest that resolved the project's policy before its fidelity was
    /// lowered can enqueue after the downgrade's queue check. The drain reads
    /// the consent again before sending: the row is dead-lettered, never
    /// inserted.
    #[tokio::test]
    async fn a_row_whose_project_no_longer_allows_queryable_telemetry_is_never_sent() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![current_row_claim(&link, 4)]])
                .append_query_results(vec![vec![settled_row()]])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db,
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );

        // With queryable consent this row reaches the (unreachable) insert
        // client; here it must not.
        let outcome = drain_metric_outbox_batch(
            &link,
            &outbox,
            &MeteredOnlyConsent,
            &MetricConsentGate::default(),
            10,
        )
        .await
        .expect("a withdrawn row is settled, not an error");

        assert_eq!(outcome.dead_lettered_ids, vec![4]);
        assert!(outcome.delivered_ids.is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_consent_sends_nothing_and_gives_the_attempt_back() {
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![current_row_claim(&link, 5)]])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );

        let error = drain_metric_outbox_batch(
            &link,
            &outbox,
            &UnreadableConsent,
            &MetricConsentGate::default(),
            10,
        )
        .await
        .expect_err("a batch whose consent cannot be read is not sent");

        assert!(
            matches!(error, MetricDrainError::Consent { .. }),
            "{error:?}"
        );
        drop(outbox);
        let log = Arc::try_unwrap(db)
            .expect("the only handle")
            .into_transaction_log();
        assert_eq!(log.len(), 2, "claim, then give the attempt back: {log:?}");
        assert!(
            format!("{:?}", log[1]).contains("attempts = GREATEST(attempts - 1, 0)"),
            "{:?}",
            log[1]
        );
    }

    fn sample_metric_row() -> CloudMetricRow {
        CloudMetricRow {
            project_ref: "proj_ref_abc".to_string(),
            name: "http.server.duration".to_string(),
            ts_millis: 1_700_000_000_000,
            value: 12.5,
            label_keys: Vec::new(),
            label_values: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_row_that_fails_json_decoding_is_dead_lettered_without_an_insert_attempt() {
        // Garbage bytes can never succeed no matter how many times they are
        // retried, so this must not consume an insert attempt or block the
        // rows behind it — it goes straight to `dead_letter` instead of
        // `record_attempt_failure`.
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![metric_outbox_claim_row(
                    1,
                    9,
                    "otel_metrics",
                    b"not valid json".to_vec(),
                )]])
                // `dead_letter` settles with one `UPDATE … RETURNING
                // payload_bytes` query.
                .append_query_results(vec![vec![settled_row()]])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db,
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let link = temps_cloud_client::CloudLink::load(dir.path().to_path_buf(), "0.1.0-test");

        let outcome = drain_metric_outbox_batch(
            &link,
            &outbox,
            &QueryableConsent,
            &MetricConsentGate::default(),
            10,
        )
        .await
        .expect("an all-undecodable batch is not itself an error");

        assert_eq!(outcome.dead_lettered_ids, vec![1]);
        assert!(outcome.delivered_ids.is_empty());
    }

    #[tokio::test]
    async fn a_row_queued_under_a_previous_credential_is_dead_lettered_and_never_sent() {
        // The instance was disconnected and enrolled again (possibly for
        // another organization). A metric row queued before carries the old
        // credential's pseudonym; it is never inserted under the new one.
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let current_ref = link
            .pseudonymize_telemetry_id("project", "9")
            .expect("a linked link pseudonymizes");
        let stale = CloudMetricRow {
            project_ref: "pseudonym-of-a-previous-credential".to_string(),
            ..sample_metric_row()
        };
        assert_ne!(stale.project_ref, current_ref);

        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![metric_outbox_claim_row(
                    3,
                    9,
                    "otel_metrics",
                    serde_json::to_vec(&stale).expect("serialize test row"),
                )]])
                .append_query_results(vec![vec![settled_row()]])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db,
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );

        // Before, this row went to the insert client (here an unreachable
        // backend, so an `Insert` error).
        let outcome = drain_metric_outbox_batch(
            &link,
            &outbox,
            &QueryableConsent,
            &MetricConsentGate::default(),
            10,
        )
        .await
        .expect("a batch of stale rows sends nothing and is not an error");

        assert_eq!(outcome.dead_lettered_ids, vec![3]);
        assert!(outcome.delivered_ids.is_empty());
    }

    #[tokio::test]
    async fn stale_rows_that_cannot_be_dead_lettered_stay_queued_with_their_attempt_given_back() {
        // The dead-letter of a row queued under a previous credential fails.
        // Before, the failure was logged and the row still reported as
        // dead-lettered: the worker took that as progress, claimed it again at
        // once, and spent every attempt until the row could no longer be
        // claimed, though it was never offered to Cloud. Now the drain fails,
        // the claim's attempt is given back, and nothing is inserted.
        let directory = tempfile::tempdir().expect("temp dir");
        let link = linked_metric_link(&directory);
        let stale = CloudMetricRow {
            project_ref: "pseudonym-of-a-previous-credential".to_string(),
            ..sample_metric_row()
        };
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![metric_outbox_claim_row(
                    3,
                    9,
                    "otel_metrics",
                    serde_json::to_vec(&stale).expect("serialize test row"),
                )]])
                .append_query_errors(vec![sea_orm::DbErr::Custom(
                    "the database refused the update".to_string(),
                )])
                .append_exec_results(vec![sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db.clone(),
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );

        let error = drain_metric_outbox_batch(
            &link,
            &outbox,
            &QueryableConsent,
            &MetricConsentGate::default(),
            10,
        )
        .await
        .expect_err("a dead-letter that failed is not progress");

        assert!(
            matches!(error, MetricDrainError::DeadLetter { row_count: 1, .. }),
            "{error:?}"
        );
        drop(outbox);
        let log = Arc::try_unwrap(db)
            .expect("the only handle")
            .into_transaction_log();
        assert_eq!(
            log.len(),
            3,
            "claim, dead-letter, give the attempt back: {log:?}"
        );
        let release = format!("{:?}", log[2]);
        assert!(
            release.contains("attempts = GREATEST(attempts - 1, 0)"),
            "{release}"
        );
    }

    #[tokio::test]
    async fn a_decodable_row_with_no_linked_cloud_account_surfaces_a_client_error() {
        // A row that decodes fine but has nowhere to ship (this instance was
        // never enrolled) must surface as an error the worker's backoff curve
        // can act on — never silently dropped and never dead-lettered, since
        // enrollment can be completed later and the row should still be
        // deliverable then.
        let row_bytes = serde_json::to_vec(&sample_metric_row()).expect("serialize test row");
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(vec![vec![metric_outbox_claim_row(
                    2,
                    9,
                    "otel_metrics",
                    row_bytes,
                )]])
                .into_connection(),
        );
        let outbox = temps_cloud_client::TelemetryOutbox::new(
            db,
            temps_entities::cloud_telemetry_outbox::CloudTelemetryOutboxEntityType::Metric,
            1_000_000,
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let link = temps_cloud_client::CloudLink::load(dir.path().to_path_buf(), "0.1.0-test");

        let error = drain_metric_outbox_batch(
            &link,
            &outbox,
            &QueryableConsent,
            &MetricConsentGate::default(),
            10,
        )
        .await
        .expect_err("an unenrolled instance cannot build an insert client");

        assert!(
            matches!(error, MetricDrainError::Client { .. }),
            "expected a Client error, got {error:?}"
        );
    }
}
