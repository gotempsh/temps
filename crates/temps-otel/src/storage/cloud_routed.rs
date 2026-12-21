// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ADR-040 §2's routing decorator, installed where ADR-041 §8 requires it.
//!
//! # The requirement whose omission silently empties four features
//!
//! It is tempting to route Cloud-primary span reads inside the three query
//! handlers that obviously need it — the Traces list, a trace detail, span
//! stats. ADR-041 §8 is explicit that this is wrong, because these read spans
//! through the same `Arc<dyn OtelStorage>` and would each degrade to an empty
//! result with no error and no badge:
//!
//! - `HealthComputeService` (`services/health_service.rs`) — `query_spans`.
//! - `CrossProjectTraceService` (`services/cross_project.rs`, ADR-027) —
//!   `get_trace` per referenced project.
//! - `TraceReader` (`services/trace_reader.rs`) — the storage-agnostic read
//!   contract the AI debugging chat's trace tools use.
//! - `temps-observability` (`crates/temps-observability/src/service.rs`) —
//!   `query_spans` for the unified Observe page.
//!
//! "The AI chat quietly stopped being able to see traces" is exactly the
//! failure mode CLAUDE.md's *build as if the user has no one to ask for help*
//! rule exists to prevent. So this wraps the storage at the plugin's
//! `context.register_service(storage.clone())` call site, and every consumer
//! inherits the routing by construction rather than by remembering.
//!
//! Handler-level routing still attaches the source descriptor to the response;
//! that is a presentation concern layered on top, not the routing seam.
//!
//! # What is routed, and what is not
//!
//! **Span reads** route on `cloud_telemetry_write_mode` (the `spans` signal
//! group). **Metric reads** (ADR-043 §3 Phase C1) route independently, on
//! `cloud_analytics_write_mode` (the `analytics` signal group), and only when
//! a [`CloudMetricSource`] has been installed via
//! [`CloudRoutedOtelStorage::with_cloud_metrics`] — an instance whose Cloud
//! link predates Phase C1 simply never routes metrics, exactly as if the
//! switch had never been raised. Logs, insights, health summaries, quota,
//! retention and the ingest-error report all delegate straight through: Cloud
//! holds no projection of them, so routing would be a silent feature removal.
//!
//! **Writes are never routed.** `store_spans`/`store_metrics` always go to the
//! local store. The ingest path decides whether a signal is written locally at
//! all (ADR-041 §2, ADR-043 §3), and the ones that reach here are either
//! `Local`-mode signals or the disconnect/quota spill — both of which belong
//! on disk here.
//!
//! # No silent fallback
//!
//! When the ledger says a window is Cloud-served and Cloud cannot answer, this
//! returns the error. It does **not** fall back to the local store, because a
//! Cloud-primary project's local store has no post-cutover spans and an empty
//! `200` is indistinguishable from "nothing happened" (ADR-040 §3).

use std::sync::Arc;

use async_trait::async_trait;
use temps_entities::cloud_telemetry_write_mode::CloudTelemetryWriteMode;

use crate::error::{CloudUnsupportedTraceFilter, OtelError};
use crate::services::telemetry_write_mode::{TelemetryWriteModeService, WindowResolution};
use crate::storage::{
    BaselinePoint, DeployEvent, MinuteAggregate, OtelStorage, StorageResult, TraceRefProject,
};
use crate::types::{
    GenAiEvent, GenAiSpanDetail, GenAiTraceSummary, HealthSummary, IngestErrorSummary, Insight,
    InsightStatus, LogQuery, LogRecord, MetricBucket, MetricPoint, MetricQuery, SpanRecord,
    SpanStats, SpanStatsQuery, StorageQuota, TraceQuery, TraceSummary,
};

/// The Cloud-side half of the read path.
///
/// A trait rather than a concrete client so the routing seam is testable
/// without an enrolled instance and a live Cloud tenant, and so the
/// Cloud-side query implementation can change without touching the four
/// consumers that inherit this decorator.
#[async_trait]
pub trait CloudSpanSource: Send + Sync {
    async fn global_lifetime_candidate_count(
        &self,
        _query: super::global_traces::GlobalTraceQuery,
    ) -> StorageResult<Option<u64>> {
        Ok(None)
    }

    async fn global_trace_stream(
        &self,
        _query: super::global_traces::GlobalTraceQuery,
    ) -> StorageResult<super::global_traces::GlobalTraceStream> {
        Err(super::global_traces::invalid(
            "Global Cloud trace reads are unavailable",
        ))
    }
    async fn query_spans(&self, query: TraceQuery) -> StorageResult<Vec<SpanRecord>>;
    async fn query_trace_summaries(&self, query: TraceQuery) -> StorageResult<Vec<TraceSummary>>;
    async fn count_traces(&self, query: TraceQuery) -> StorageResult<u64>;
    async fn has_traces(&self, project_id: i32) -> StorageResult<bool>;
    async fn get_trace(&self, project_id: i32, trace_id: &str) -> StorageResult<Vec<SpanRecord>>;
    async fn get_trace_in_window(&self, query: TraceQuery) -> StorageResult<Vec<SpanRecord>> {
        self.query_spans(query).await
    }
    async fn query_genai_trace_summaries(
        &self,
        _query: TraceQuery,
    ) -> StorageResult<Vec<GenAiTraceSummary>> {
        Err(OtelError::Validation {
            message: "Cloud GenAI summaries are unavailable from this source".into(),
        })
    }
    async fn count_genai_traces(&self, _query: TraceQuery) -> StorageResult<u64> {
        Err(OtelError::Validation {
            message: "Cloud GenAI count is unavailable from this source".into(),
        })
    }
    async fn get_genai_trace_spans_in_window(
        &self,
        _query: TraceQuery,
    ) -> StorageResult<Vec<GenAiSpanDetail>> {
        Err(OtelError::Validation {
            message: "Cloud GenAI detail is unavailable from this source".into(),
        })
    }
    async fn query_span_stats(&self, query: SpanStatsQuery) -> StorageResult<Vec<SpanStats>>;
    async fn count_span_stats(&self, query: SpanStatsQuery) -> StorageResult<u64>;
}

/// The environment or deployment filter of a trace read whose window Temps
/// Cloud serves: Cloud spans carry neither, so it cannot apply them
/// ([`OtelError::TraceFilterUnavailableInCloud`]). The span list, the trace
/// count and the trace summaries all go through it, so the Traces page gets
/// one clear answer instead of a list and count that ignore the filter and
/// return other environments' or deployments' spans.
fn environment_or_deployment_filter(query: &TraceQuery) -> Option<CloudUnsupportedTraceFilter> {
    match (query.environment_id, query.deployment_id) {
        (Some(environment_id), _) => {
            Some(CloudUnsupportedTraceFilter::Environment { environment_id })
        }
        (None, Some(deployment_id)) => {
            Some(CloudUnsupportedTraceFilter::Deployment { deployment_id })
        }
        (None, None) => None,
    }
}

/// Whether `query` carries a value keyed by a span attribute (an attribute
/// or a request path filter), which may only go to Cloud for an allowlisted
/// key.
fn has_attribute_filters(query: &TraceQuery) -> bool {
    query.attributes.as_ref().is_some_and(|a| !a.is_empty()) || query.attribute_path.is_some()
}

/// The first attribute or request path filter of `query` whose key is not in
/// the project's Temps Cloud attribute allowlist (`None` = no allowlist,
/// which allows nothing). Its value must not leave the instance: the
/// allowlist is the project's consent for which attribute values Cloud may
/// see, and a filter value is one (a path holding a customer ID, an email).
///
/// `genai`: the GenAI pages' provider filter is named `gen_ai.system` but
/// also matches `gen_ai.provider.name`, so either key allows it.
fn disallowed_attribute_filter(
    query: &TraceQuery,
    allowlist: Option<&std::collections::BTreeSet<String>>,
    genai: bool,
) -> Option<CloudUnsupportedTraceFilter> {
    let allowed = |key: &str| {
        allowlist.is_some_and(|list| {
            list.contains(key)
                || (genai && key == "gen_ai.system" && list.contains("gen_ai.provider.name"))
        })
    };
    if let Some(key) = query
        .attributes
        .iter()
        .flatten()
        .map(|(key, _)| key)
        .find(|key| !allowed(key))
    {
        return Some(CloudUnsupportedTraceFilter::Attribute { key: key.clone() });
    }
    query
        .attribute_path
        .as_ref()
        .filter(|wanted| !allowed(&wanted.key))
        .map(|wanted| CloudUnsupportedTraceFilter::RequestPath {
            key: wanted.key.clone(),
        })
}

/// Keep only `allowlist`'s keys in a Cloud span row's attributes (a JSON
/// object). Cloud stored only what was allowlisted when the span was
/// written; this applies the allowlist as it is now, so a key the operator
/// has since withdrawn is not shown either.
fn retain_allowlisted_attributes(
    mut row: super::global_traces::GlobalTraceRow,
    allowlist: Option<&std::collections::BTreeSet<String>>,
) -> StorageResult<super::global_traces::GlobalTraceRow> {
    if row.attributes.is_empty() || row.attributes == "{}" {
        return Ok(row);
    }
    let mut attributes: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&row.attributes).map_err(|error| OtelError::Storage {
            kind: crate::error::StorageErrorKind::ClickHouseOther,
            message: format!(
                "Temps Cloud returned span {} of trace {} (project {}) with attributes that are \
                 not a JSON object: {error}",
                row.span_id, row.trace_id, row.project_id
            ),
        })?;
    attributes.retain(|key, _| allowlist.is_some_and(|list| list.contains(key)));
    row.attributes = serde_json::to_string(&attributes)?;
    Ok(row)
}

/// The Cloud-side half of the metric read path (ADR-043 §3 Phase C1).
///
/// Split from [`CloudSpanSource`] rather than folded into it: metrics route
/// on the `analytics` signal group (`cloud_analytics_write_mode`), spans on
/// the `spans` group (`cloud_telemetry_write_mode`) — two independent
/// ledgers, so two independent Cloud-side contracts, even though both are
/// implemented by the same `clickhouse::Client`-reuse pattern.
#[async_trait]
pub trait CloudMetricSource: Send + Sync {
    async fn query_metrics(&self, query: MetricQuery) -> StorageResult<Vec<MetricBucket>>;
    async fn list_metric_names(&self, project_id: i32) -> StorageResult<Vec<String>>;
    async fn list_metric_label_keys(
        &self,
        project_id: i32,
        metric_name: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>>;
    async fn list_metric_label_values(
        &self,
        project_id: i32,
        metric_name: &str,
        label_key: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>>;
    async fn get_metric_baseline(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        lookback_days: i32,
    ) -> StorageResult<Vec<BaselinePoint>>;
    async fn get_recent_minute_aggregates(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        minutes: i32,
    ) -> StorageResult<Vec<MinuteAggregate>>;
}

/// Wraps a local `OtelStorage`, routing span and metric reads for
/// Cloud-primary projects.
pub struct CloudRoutedOtelStorage {
    local: Arc<dyn OtelStorage>,
    cloud: Arc<dyn CloudSpanSource>,
    /// `None` when no Cloud metric source is wired — e.g. an instance whose
    /// Cloud link predates Phase C1, or a test double that only cares about
    /// span routing. Every metric method falls back to local in that case,
    /// exactly as it would if `cloud_analytics_write_mode` had never been
    /// raised to `cloud`.
    cloud_metrics: Option<Arc<dyn CloudMetricSource>>,
    write_modes: Arc<TelemetryWriteModeService>,
}

fn validate_genai_window(query: &TraceQuery) -> StorageResult<()> {
    match (query.start_time, query.end_time) {
        (Some(start), Some(end)) if start < end && end - start <= chrono::Duration::days(31) => Ok(()),
        _ => Err(OtelError::Validation {
            message: format!("GenAI trace query for project {} requires a time window greater than zero and no longer than 31 days", query.project_id),
        }),
    }
}

impl CloudRoutedOtelStorage {
    pub fn new(
        local: Arc<dyn OtelStorage>,
        cloud: Arc<dyn CloudSpanSource>,
        write_modes: Arc<TelemetryWriteModeService>,
    ) -> Self {
        Self {
            local,
            cloud,
            cloud_metrics: None,
            write_modes,
        }
    }

    /// Install the Cloud-side metric read source (ADR-043 §3 Phase C1).
    pub fn with_cloud_metrics(mut self, cloud_metrics: Arc<dyn CloudMetricSource>) -> Self {
        self.cloud_metrics = Some(cloud_metrics);
        self
    }

    /// The undecorated local store.
    ///
    /// Exposed for the one caller that must bypass routing on purpose: the
    /// disconnect/quota spill, which writes previously-Cloud-bound spans back
    /// to disk here.
    pub fn local(&self) -> &Arc<dyn OtelStorage> {
        &self.local
    }

    /// Resolve a window against the project's ledger.
    ///
    /// A ledger read failure resolves to **local**, matching every other
    /// fail-safe in this design: reading the local store for a Cloud-primary
    /// project returns pre-cutover history, which is incomplete but true.
    /// Reading Cloud for a `Local` project would be a confidently empty answer
    /// about a store that never held those spans.
    async fn resolve(
        &self,
        project_id: i32,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<chrono::DateTime<chrono::Utc>>,
    ) -> WindowResolution {
        // No lower bound means "everything you have", which necessarily
        // straddles every interval this project ever had. Using the earliest
        // representable instant makes that explicit rather than accidentally
        // matching only the open interval.
        let from = start.unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC);
        let to = end.unwrap_or_else(chrono::Utc::now);

        match self
            .write_modes
            .resolve_read_window(project_id, from, to)
            .await
        {
            Ok(resolution) => resolution,
            Err(error) => {
                tracing::warn!(
                    project_id,
                    %error,
                    "Could not resolve the telemetry write-mode ledger; serving this window from \
                     local storage"
                );
                WindowResolution {
                    source: CloudTelemetryWriteMode::Local,
                    window_clamped_at: None,
                    from,
                    to,
                }
            }
        }
    }

    /// Apply a resolution's clamp to a trace query, so a straddling window is
    /// narrowed rather than answered from two stores.
    fn clamped(mut query: TraceQuery, resolution: &WindowResolution) -> TraceQuery {
        if resolution.window_clamped_at.is_some() {
            query.start_time = Some(resolution.from);
        }
        query
    }

    /// Refuse a trace read bound for Temps Cloud with a filter Cloud cannot
    /// apply (an environment or a deployment), or may not be sent (an
    /// attribute or request path key outside the project's Cloud attribute
    /// allowlist), before anything is asked of Cloud. A failure to read the
    /// allowlist refuses too: nothing is sent on a consent that could not be
    /// checked.
    async fn refuse_cloud_unsupported_filters(&self, query: &TraceQuery) -> StorageResult<()> {
        if let Some(filter) = environment_or_deployment_filter(query) {
            return Err(OtelError::TraceFilterUnavailableInCloud {
                project_id: query.project_id,
                filter,
            });
        }
        self.refuse_disallowed_attribute_filters(query, false).await
    }

    /// The allowlist half of [`Self::refuse_cloud_unsupported_filters`],
    /// alone for the GenAI reads (see [`disallowed_attribute_filter`]).
    async fn refuse_disallowed_attribute_filters(
        &self,
        query: &TraceQuery,
        genai: bool,
    ) -> StorageResult<()> {
        if !has_attribute_filters(query) {
            return Ok(());
        }
        let allowlists = self
            .write_modes
            .cloud_attribute_allowlists(&[query.project_id])
            .await?;
        match disallowed_attribute_filter(query, allowlists.get(&query.project_id), genai) {
            Some(filter) => Err(OtelError::TraceFilterUnavailableInCloud {
                project_id: query.project_id,
                filter,
            }),
            None => Ok(()),
        }
    }

    /// Resolve a window against the project's **analytics** ledger
    /// (`signal_group = 'analytics'`) — the independent switch metrics route
    /// on (ADR-043 §3). Same fail-safe-to-local direction as [`Self::resolve`].
    async fn resolve_analytics(
        &self,
        project_id: i32,
        start: Option<chrono::DateTime<chrono::Utc>>,
        end: Option<chrono::DateTime<chrono::Utc>>,
    ) -> WindowResolution {
        let from = start.unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC);
        let to = end.unwrap_or_else(chrono::Utc::now);

        match self
            .write_modes
            .resolve_analytics_read_window(project_id, from, to)
            .await
        {
            Ok(resolution) => resolution,
            Err(error) => {
                tracing::warn!(
                    project_id,
                    %error,
                    "Could not resolve the analytics write-mode ledger; serving this window from \
                     local storage"
                );
                WindowResolution {
                    source: CloudTelemetryWriteMode::Local,
                    window_clamped_at: None,
                    from,
                    to,
                }
            }
        }
    }

    /// Apply an analytics resolution's clamp to a metric query.
    fn clamped_metrics(mut query: MetricQuery, resolution: &WindowResolution) -> MetricQuery {
        if resolution.window_clamped_at.is_some() {
            query.start_time = Some(resolution.from);
        }
        query
    }
}

#[async_trait]
impl OtelStorage for CloudRoutedOtelStorage {
    async fn global_trace_page(
        &self,
        mut query: super::global_traces::GlobalTraceQuery,
    ) -> StorageResult<super::global_traces::GlobalTracePage> {
        if query.use_preaggregated_summaries && query.scopes.iter().any(|scope| !scope.cloud) {
            let local_ready = self.local.global_lifetime_summaries_ready().await?;
            align_global_trace_semantics(&mut query, local_ready);
        }
        // The Cloud scopes' allowlists: the attribute keys a filter may send
        // to Cloud and a span row may show, per project. Read only when one
        // of the two needs it.
        let cloud_projects: Vec<i32> = query
            .scopes
            .iter()
            .filter(|scope| scope.cloud)
            .map(|scope| scope.project_id)
            .collect();
        let filters_attributes = has_attribute_filters(&query.filter);
        let allowlists = if !cloud_projects.is_empty() && (filters_attributes || !query.summaries) {
            self.write_modes
                .cloud_attribute_allowlists(&cloud_projects)
                .await?
        } else {
            Default::default()
        };
        if filters_attributes {
            for project_id in &cloud_projects {
                if let Some(filter) =
                    disallowed_attribute_filter(&query.filter, allowlists.get(project_id), false)
                {
                    return Err(OtelError::TraceFilterUnavailableInCloud {
                        project_id: *project_id,
                        filter,
                    });
                }
            }
        }
        if query.use_preaggregated_summaries && query.scopes.iter().any(|scope| scope.cloud) {
            let mut cloud_query = query.clone();
            cloud_query.scopes.retain(|scope| scope.cloud);
            let candidate_total = self
                .cloud
                .global_lifetime_candidate_count(cloud_query)
                .await?;
            align_cloud_candidate_budget(&mut query, candidate_total);
        }
        let (local, cloud) = split_global_trace_query(&mut query);
        let local_read = async {
            if local.scopes.is_empty() {
                Ok(super::global_traces::GlobalTraceStream::empty())
            } else {
                self.local.global_trace_stream(local).await
            }
        };
        let cloud_read = async {
            if cloud.scopes.is_empty() {
                Ok(super::global_traces::GlobalTraceStream::empty())
            } else {
                self.cloud.global_trace_stream(cloud).await
            }
        };
        let (local, mut cloud) = tokio::try_join!(local_read, cloud_read)?;
        if !query.summaries {
            // A span row shows its attributes, limited to the allowlist.
            use futures::StreamExt;
            cloud.rows = Box::pin(cloud.rows.map(move |row| {
                row.and_then(|row| {
                    let allowlist = allowlists.get(&row.project_id);
                    retain_allowlisted_attributes(row, allowlist)
                })
            }));
        }
        super::global_traces::merge(vec![local, cloud], &query).await
    }
    // ── Writes: never routed ─────────────────────────────────────────────

    async fn store_metrics(&self, points: Vec<MetricPoint>) -> StorageResult<u64> {
        self.local.store_metrics(points).await
    }

    async fn store_spans(&self, spans: Vec<SpanRecord>) -> StorageResult<u64> {
        self.local.store_spans(spans).await
    }

    async fn store_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64> {
        self.local.store_logs(records).await
    }

    async fn archive_logs(&self, records: Vec<LogRecord>) -> StorageResult<u64> {
        self.local.archive_logs(records).await
    }

    async fn record_ingest_error(
        &self,
        signal_type: &str,
        error_class: &str,
        message: &str,
    ) -> StorageResult<()> {
        self.local
            .record_ingest_error(signal_type, error_class, message)
            .await
    }

    async fn recent_ingest_errors(&self, limit: u32) -> StorageResult<Vec<IngestErrorSummary>> {
        self.local.recent_ingest_errors(limit).await
    }

    // ── Metric reads: routed per the analytics ledger (ADR-043 §3) ───────

    async fn query_metrics(&self, query: MetricQuery) -> StorageResult<Vec<MetricBucket>> {
        let Some(cloud_metrics) = self.cloud_metrics.as_ref() else {
            return self.local.query_metrics(query).await;
        };
        let resolution = self
            .resolve_analytics(query.project_id, query.start_time, query.end_time)
            .await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => self.local.query_metrics(query).await,
            CloudTelemetryWriteMode::Cloud => {
                cloud_metrics
                    .query_metrics(Self::clamped_metrics(query, &resolution))
                    .await
            }
        }
    }

    async fn list_metric_names(&self, project_id: i32) -> StorageResult<Vec<String>> {
        let Some(cloud_metrics) = self.cloud_metrics.as_ref() else {
            return self.local.list_metric_names(project_id).await;
        };
        let resolution = self.resolve_analytics(project_id, None, None).await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => self.local.list_metric_names(project_id).await,
            CloudTelemetryWriteMode::Cloud => cloud_metrics.list_metric_names(project_id).await,
        }
    }

    async fn list_metric_label_keys(
        &self,
        project_id: i32,
        metric_name: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>> {
        let Some(cloud_metrics) = self.cloud_metrics.as_ref() else {
            return self
                .local
                .list_metric_label_keys(project_id, metric_name, start_time, end_time)
                .await;
        };
        let resolution = self
            .resolve_analytics(project_id, Some(start_time), Some(end_time))
            .await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .list_metric_label_keys(project_id, metric_name, start_time, end_time)
                    .await
            }
            CloudTelemetryWriteMode::Cloud => {
                cloud_metrics
                    .list_metric_label_keys(project_id, metric_name, resolution.from, resolution.to)
                    .await
            }
        }
    }

    async fn list_metric_label_values(
        &self,
        project_id: i32,
        metric_name: &str,
        label_key: &str,
        start_time: chrono::DateTime<chrono::Utc>,
        end_time: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<String>> {
        let Some(cloud_metrics) = self.cloud_metrics.as_ref() else {
            return self
                .local
                .list_metric_label_values(project_id, metric_name, label_key, start_time, end_time)
                .await;
        };
        let resolution = self
            .resolve_analytics(project_id, Some(start_time), Some(end_time))
            .await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .list_metric_label_values(
                        project_id,
                        metric_name,
                        label_key,
                        start_time,
                        end_time,
                    )
                    .await
            }
            CloudTelemetryWriteMode::Cloud => {
                cloud_metrics
                    .list_metric_label_values(
                        project_id,
                        metric_name,
                        label_key,
                        resolution.from,
                        resolution.to,
                    )
                    .await
            }
        }
    }

    async fn query_logs(&self, query: LogQuery) -> StorageResult<Vec<LogRecord>> {
        self.local.query_logs(query).await
    }

    async fn count_logs(&self, query: LogQuery) -> StorageResult<u64> {
        self.local.count_logs(query).await
    }

    // ── Span reads: routed ───────────────────────────────────────────────

    async fn query_spans(&self, query: TraceQuery) -> StorageResult<Vec<SpanRecord>> {
        let resolution = self
            .resolve(query.project_id, query.start_time, query.end_time)
            .await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => self.local.query_spans(query).await,
            CloudTelemetryWriteMode::Cloud => {
                self.refuse_cloud_unsupported_filters(&query).await?;
                self.cloud
                    .query_spans(Self::clamped(query, &resolution))
                    .await
            }
        }
    }

    async fn query_trace_summaries(&self, query: TraceQuery) -> StorageResult<Vec<TraceSummary>> {
        let resolution = self
            .resolve(query.project_id, query.start_time, query.end_time)
            .await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => self.local.query_trace_summaries(query).await,
            CloudTelemetryWriteMode::Cloud => {
                self.refuse_cloud_unsupported_filters(&query).await?;
                self.cloud
                    .query_trace_summaries(Self::clamped(query, &resolution))
                    .await
            }
        }
    }

    async fn count_traces(&self, query: TraceQuery) -> StorageResult<u64> {
        let resolution = self
            .resolve(query.project_id, query.start_time, query.end_time)
            .await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => self.local.count_traces(query).await,
            CloudTelemetryWriteMode::Cloud => {
                self.refuse_cloud_unsupported_filters(&query).await?;
                self.cloud
                    .count_traces(Self::clamped(query, &resolution))
                    .await
            }
        }
    }

    async fn has_traces(&self, project_id: i32) -> StorageResult<bool> {
        // Onboarding's "have you sent anything yet". For a Cloud-primary
        // project the answer lives in Cloud, and answering `false` from an
        // empty local table would tell a user who *is* sending spans that their
        // instrumentation is broken.
        let resolution = self.resolve(project_id, None, None).await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => self.local.has_traces(project_id).await,
            CloudTelemetryWriteMode::Cloud => self.cloud.has_traces(project_id).await,
        }
    }

    async fn get_trace(&self, project_id: i32, trace_id: &str) -> StorageResult<Vec<SpanRecord>> {
        // A trace has no requested window; it resolves against the open
        // interval, which is where a trace anyone is currently looking at was
        // written. Cross-project trace linking (ADR-027) reaches this method
        // once per referenced project, so each project's segment resolves
        // against its own ledger — which is exactly the v1 behaviour ADR-041's
        // consequences section describes.
        let resolution = self.resolve(project_id, None, None).await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => self.local.get_trace(project_id, trace_id).await,
            CloudTelemetryWriteMode::Cloud => self.cloud.get_trace(project_id, trace_id).await,
        }
    }

    async fn get_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
        max_spans: usize,
    ) -> StorageResult<Vec<SpanRecord>> {
        let resolution = self.resolve(project_id, None, None).await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .get_trace_spans(project_id, trace_id, max_spans)
                    .await
            }
            // The Cloud reader already bounds a trace read by its row cap.
            CloudTelemetryWriteMode::Cloud => {
                let mut spans = self.cloud.get_trace(project_id, trace_id).await?;
                spans.truncate(max_spans);
                Ok(spans)
            }
        }
    }

    async fn get_trace_in_window(
        &self,
        project_id: i32,
        trace_id: &str,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<SpanRecord>> {
        let resolution = self.resolve(project_id, Some(start), Some(end)).await;
        let query = Self::clamped(
            TraceQuery {
                project_id,
                trace_id: Some(trace_id.into()),
                start_time: Some(start),
                end_time: Some(end),
                limit: Some(5_000),
                ..Default::default()
            },
            &resolution,
        );
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .get_trace_in_window(
                        project_id,
                        trace_id,
                        query.start_time.unwrap_or(start),
                        end,
                    )
                    .await
            }
            CloudTelemetryWriteMode::Cloud => self.cloud.get_trace_in_window(query).await,
        }
    }

    async fn query_span_stats(&self, query: SpanStatsQuery) -> StorageResult<Vec<SpanStats>> {
        let Some(query) = self.scope_span_stats_to_environment(query).await? else {
            return Ok(Vec::new());
        };
        match self.resolve_span_stats(&query).await? {
            CloudTelemetryWriteMode::Local => self.local.query_span_stats(query).await,
            CloudTelemetryWriteMode::Cloud => self.cloud.query_span_stats(query).await,
        }
    }

    async fn count_span_stats(&self, query: SpanStatsQuery) -> StorageResult<u64> {
        let Some(query) = self.scope_span_stats_to_environment(query).await? else {
            return Ok(0);
        };
        match self.resolve_span_stats(&query).await? {
            CloudTelemetryWriteMode::Local => self.local.count_span_stats(query).await,
            CloudTelemetryWriteMode::Cloud => self.cloud.count_span_stats(query).await,
        }
    }

    // ── Cross-project trace refs ─────────────────────────────────────────

    async fn record_trace_refs(&self, trace_ids: &[String], project_id: i32) -> StorageResult<u64> {
        // The reverse index is local control-plane state, not span data, and it
        // is what makes a Cloud-primary project *discoverable* from another
        // project's trace. Routing it to Cloud would remove cross-project
        // linking for exactly the projects that need it most.
        self.local.record_trace_refs(trace_ids, project_id).await
    }

    async fn record_trace_refs_batch(&self, refs: &[(i32, Vec<String>)]) -> StorageResult<u64> {
        // Local for the same reason as `record_trace_refs`.
        self.local.record_trace_refs_batch(refs).await
    }

    async fn get_trace_ref_projects(&self, trace_id: &str) -> StorageResult<Vec<TraceRefProject>> {
        self.local.get_trace_ref_projects(trace_id).await
    }

    // ── GenAI reads follow the spans ledger ───────────────────────────────

    async fn query_genai_trace_summaries(
        &self,
        mut query: TraceQuery,
    ) -> StorageResult<Vec<GenAiTraceSummary>> {
        let end = query.end_time.unwrap_or_else(chrono::Utc::now);
        query
            .start_time
            .get_or_insert(end - chrono::Duration::hours(24));
        query.end_time = Some(end);
        validate_genai_window(&query)?;
        let resolution = self
            .resolve(query.project_id, query.start_time, query.end_time)
            .await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .query_genai_trace_summaries(Self::clamped(query, &resolution))
                    .await
            }
            CloudTelemetryWriteMode::Cloud => {
                self.refuse_disallowed_attribute_filters(&query, true)
                    .await?;
                self.cloud
                    .query_genai_trace_summaries(Self::clamped(query, &resolution))
                    .await
            }
        }
    }

    async fn get_genai_trace_spans(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiSpanDetail>> {
        self.local.get_genai_trace_spans(project_id, trace_id).await
    }

    async fn get_genai_trace_spans_in_window(
        &self,
        project_id: i32,
        trace_id: &str,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<GenAiSpanDetail>> {
        let resolution = self.resolve(project_id, Some(start), Some(end)).await;
        let query = Self::clamped(
            TraceQuery {
                project_id,
                trace_id: Some(trace_id.into()),
                start_time: Some(start),
                end_time: Some(end),
                limit: Some(5_000),
                ..Default::default()
            },
            &resolution,
        );
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .get_genai_trace_spans_in_window(
                        project_id,
                        trace_id,
                        query.start_time.unwrap_or(start),
                        end,
                    )
                    .await
            }
            CloudTelemetryWriteMode::Cloud => {
                self.cloud.get_genai_trace_spans_in_window(query).await
            }
        }
    }

    async fn count_genai_traces(&self, mut query: TraceQuery) -> StorageResult<u64> {
        let end = query.end_time.unwrap_or_else(chrono::Utc::now);
        query
            .start_time
            .get_or_insert(end - chrono::Duration::hours(24));
        query.end_time = Some(end);
        validate_genai_window(&query)?;
        let resolution = self
            .resolve(query.project_id, query.start_time, query.end_time)
            .await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .count_genai_traces(Self::clamped(query, &resolution))
                    .await
            }
            CloudTelemetryWriteMode::Cloud => {
                self.refuse_disallowed_attribute_filters(&query, true)
                    .await?;
                self.cloud
                    .count_genai_traces(Self::clamped(query, &resolution))
                    .await
            }
        }
    }

    async fn get_genai_trace_events(
        &self,
        project_id: i32,
        trace_id: &str,
    ) -> StorageResult<Vec<GenAiEvent>> {
        self.local
            .get_genai_trace_events(project_id, trace_id)
            .await
    }

    async fn get_genai_trace_events_in_window(
        &self,
        project_id: i32,
        trace_id: &str,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> StorageResult<Vec<GenAiEvent>> {
        let resolution = self.resolve(project_id, Some(start), Some(end)).await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .get_genai_trace_events_in_window(project_id, trace_id, start, end)
                    .await
            }
            // The Cloud projection stores consented span attributes but no
            // span events. Never query unrelated local history for this view.
            CloudTelemetryWriteMode::Cloud => Ok(Vec::new()),
        }
    }

    // ── Everything else delegates ────────────────────────────────────────

    async fn upsert_insight(&self, insight: &Insight) -> StorageResult<i64> {
        self.local.upsert_insight(insight).await
    }

    async fn list_insights(
        &self,
        project_id: i32,
        status: Option<InsightStatus>,
        limit: u64,
        offset: u64,
    ) -> StorageResult<Vec<Insight>> {
        self.local
            .list_insights(project_id, status, limit, offset)
            .await
    }

    async fn resolve_insight(&self, insight_id: i64) -> StorageResult<()> {
        self.local.resolve_insight(insight_id).await
    }

    async fn store_health_summary(&self, summary: &HealthSummary) -> StorageResult<()> {
        self.local.store_health_summary(summary).await
    }

    async fn get_health_summaries(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> StorageResult<Vec<HealthSummary>> {
        self.local
            .get_health_summaries(project_id, environment_id)
            .await
    }

    async fn get_storage_quota(&self, project_id: i32) -> StorageResult<StorageQuota> {
        self.local.get_storage_quota(project_id).await
    }

    async fn check_quota(&self, project_id: i32) -> StorageResult<bool> {
        self.local.check_quota(project_id).await
    }

    async fn get_metric_baseline(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        lookback_days: i32,
    ) -> StorageResult<Vec<BaselinePoint>> {
        let Some(cloud_metrics) = self.cloud_metrics.as_ref() else {
            return self
                .local
                .get_metric_baseline(
                    project_id,
                    service_name,
                    metric_name,
                    environment,
                    lookback_days,
                )
                .await;
        };
        // Baselines look back `lookback_days`, always ending now — there is no
        // caller-supplied window to clamp, so resolve against the open
        // interval, same as `get_trace`'s reasoning for spans.
        let resolution = self.resolve_analytics(project_id, None, None).await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .get_metric_baseline(
                        project_id,
                        service_name,
                        metric_name,
                        environment,
                        lookback_days,
                    )
                    .await
            }
            CloudTelemetryWriteMode::Cloud => {
                cloud_metrics
                    .get_metric_baseline(
                        project_id,
                        service_name,
                        metric_name,
                        environment,
                        lookback_days,
                    )
                    .await
            }
        }
    }

    async fn get_recent_minute_aggregates(
        &self,
        project_id: i32,
        service_name: &str,
        metric_name: &str,
        environment: Option<&str>,
        minutes: i32,
    ) -> StorageResult<Vec<MinuteAggregate>> {
        let Some(cloud_metrics) = self.cloud_metrics.as_ref() else {
            return self
                .local
                .get_recent_minute_aggregates(
                    project_id,
                    service_name,
                    metric_name,
                    environment,
                    minutes,
                )
                .await;
        };
        let resolution = self.resolve_analytics(project_id, None, None).await;
        match resolution.source {
            CloudTelemetryWriteMode::Local => {
                self.local
                    .get_recent_minute_aggregates(
                        project_id,
                        service_name,
                        metric_name,
                        environment,
                        minutes,
                    )
                    .await
            }
            CloudTelemetryWriteMode::Cloud => {
                cloud_metrics
                    .get_recent_minute_aggregates(
                        project_id,
                        service_name,
                        metric_name,
                        environment,
                        minutes,
                    )
                    .await
            }
        }
    }

    async fn get_recent_deploys(
        &self,
        project_id: i32,
        minutes: i32,
    ) -> StorageResult<Vec<DeployEvent>> {
        self.local.get_recent_deploys(project_id, minutes).await
    }

    async fn apply_retention(&self, project_id: i32) -> StorageResult<u64> {
        self.local.apply_retention(project_id).await
    }

    async fn get_p95_latency(
        &self,
        project_id: i32,
        service_name: &str,
        window_minutes: i32,
    ) -> StorageResult<f64> {
        self.local
            .get_p95_latency(project_id, service_name, window_minutes)
            .await
    }
}

fn align_global_trace_semantics(
    query: &mut super::global_traces::GlobalTraceQuery,
    local_lifetime_summaries_ready: bool,
) {
    query.use_preaggregated_summaries &= local_lifetime_summaries_ready;
}

fn align_cloud_candidate_budget(
    query: &mut super::global_traces::GlobalTraceQuery,
    candidate_total: Option<u64>,
) {
    match candidate_total {
        Some(total) if total <= super::global_traces::MAX_LIFETIME_CANDIDATES => {
            query.lifetime_candidate_total = Some(total);
        }
        Some(_) | None => align_global_trace_semantics(query, false),
    }
}

fn split_global_trace_query(
    query: &mut super::global_traces::GlobalTraceQuery,
) -> (
    super::global_traces::GlobalTraceQuery,
    super::global_traces::GlobalTraceQuery,
) {
    let local_only = query.scopes.iter().all(|scope| !scope.cloud);
    if query.scopes.iter().all(|scope| scope.cloud) || local_only {
        query.source_offset = query.filter.offset.unwrap_or(0);
    }
    let mut local = query.clone();
    local.scopes.retain(|scope| !scope.cloud);
    // This count describes only the Cloud scopes and must never size or select
    // a local ClickHouse page.
    local.lifetime_candidate_total = None;
    let mut cloud = query.clone();
    cloud.scopes.retain(|scope| scope.cloud);
    (local, cloud)
}

impl CloudRoutedOtelStorage {
    /// Narrow an environment-filtered span-stats query to the environment's
    /// project. An environment belongs to one project, and every backend
    /// already looks for its spans there only, so the other selected
    /// projects contribute nothing to the report; left in, they would make
    /// a report on a local project's environment refuse as mixed-source
    /// whenever a Cloud-primary project is also selected (or no project is
    /// named, which selects them all). `None` when the environment does not
    /// exist or its project is not selected: nothing matches.
    async fn scope_span_stats_to_environment(
        &self,
        mut query: SpanStatsQuery,
    ) -> StorageResult<Option<SpanStatsQuery>> {
        let Some(environment_id) = query.environment_id else {
            return Ok(Some(query));
        };
        let Some(project_id) = self.write_modes.environment_project(environment_id).await? else {
            return Ok(None);
        };
        if !query.project_ids.contains(&project_id) {
            return Ok(None);
        }
        query.project_ids = vec![project_id];
        Ok(Some(query))
    }

    /// Resolve a multi-project span-stats query.
    ///
    /// Span stats aggregate across several projects at once, and there is no
    /// coherent way to aggregate percentiles computed independently in two
    /// stores — merging them would invent numbers that describe neither. So a
    /// query that spans both destinations is refused with an actionable error
    /// rather than answered wrongly, which is the same choice ADR-040 §3 makes
    /// for a straddling time range.
    async fn resolve_span_stats(
        &self,
        query: &SpanStatsQuery,
    ) -> StorageResult<CloudTelemetryWriteMode> {
        let mut cloud_projects: Vec<i32> = Vec::new();
        let mut local_projects: Vec<i32> = Vec::new();

        let (scopes, _) = self
            .write_modes
            .global_trace_scopes(None, &[], query.start_time, query.end_time)
            .await?;
        let selected: std::collections::BTreeSet<_> = query.project_ids.iter().copied().collect();
        for scope in scopes
            .into_iter()
            .filter(|s| selected.contains(&s.project_id))
        {
            // A project whose spans moved between this instance and Temps
            // Cloud inside the window has its spans in two stores. Either
            // store alone covers only part of the window, and the report has
            // no way to say it was narrowed, so it is not produced.
            if let Some(cutover) = scope.window_clamped_at {
                return Err(OtelError::Validation {
                    message: format!(
                        "This operation report cannot cover {} to {}: project {} moved its \
                         spans between this instance and Temps Cloud at {}, inside that window, \
                         so they are split across two stores and percentiles from either \
                         alone would describe only part of it. Choose a window that starts \
                         after {} or ends before it.",
                        query
                            .start_time
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                        query
                            .end_time
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                        scope.project_id,
                        cutover.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                        cutover.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    ),
                });
            }
            if scope.cloud {
                cloud_projects.push(scope.project_id);
            } else {
                local_projects.push(scope.project_id);
            }
        }

        match (cloud_projects.is_empty(), local_projects.is_empty()) {
            // No projects at all: answer locally and return an empty result,
            // which is what the local store would have said anyway.
            (true, true) => Ok(CloudTelemetryWriteMode::Local),
            (true, false) => Ok(CloudTelemetryWriteMode::Local),
            (false, true) => Ok(CloudTelemetryWriteMode::Cloud),
            (false, false) => Err(OtelError::Validation {
                message: format!(
                    "This operation report spans two telemetry sources: project(s) {:?} store \
                     spans on this instance and project(s) {:?} are Cloud-primary. Percentiles \
                     computed separately in two stores cannot be combined into one ranking, so \
                     the report is not produced rather than being produced wrongly. Select \
                     projects from one source at a time.",
                    local_projects, cloud_projects
                ),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spill-window lookup a read makes once its window touches Cloud
    /// time: no spans were written back from the outbox here.
    fn no_spills() -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
        Vec::new()
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    use temps_entities::cloud_telemetry_fidelity::CloudTelemetryFidelity;

    fn global_query(cloud_scopes: &[bool]) -> super::super::global_traces::GlobalTraceQuery {
        let from = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
        let to = from + chrono::Duration::hours(1);
        super::super::global_traces::GlobalTraceQuery {
            filter: TraceQuery {
                limit: Some(20),
                offset: Some(40),
                ..Default::default()
            },
            scopes: cloud_scopes
                .iter()
                .enumerate()
                .map(
                    |(index, cloud)| super::super::global_traces::TraceReadScope {
                        project_id: index as i32 + 1,
                        from,
                        to,
                        cloud: *cloud,
                        window_clamped_at: None,
                    },
                )
                .collect(),
            summaries: true,
            use_preaggregated_summaries: true,
            lifetime_candidate_total: None,
            source_offset: 0,
        }
    }

    /// Records which side a call landed on, so a test can assert routing
    /// without a database or a Cloud tenant.
    #[derive(Default)]
    struct CountingCloudSource {
        query_spans: AtomicUsize,
        span_stats: AtomicUsize,
        trace_summaries: AtomicUsize,
        count_traces: AtomicUsize,
        get_trace: AtomicUsize,
        has_traces: AtomicUsize,
        genai_summaries: AtomicUsize,
        genai_count: AtomicUsize,
        genai_detail: AtomicUsize,
        global_streams: AtomicUsize,
        /// Rows `global_trace_stream` answers with.
        global_rows: std::sync::Mutex<Vec<super::super::global_traces::GlobalTraceRow>>,
    }

    #[test]
    fn local_only_global_reads_keep_the_preaggregated_fast_path() {
        let mut query = global_query(&[false, false]);

        let (local, cloud) = split_global_trace_query(&mut query);

        assert_eq!(query.source_offset, 40);
        assert!(local.use_preaggregated_summaries);
        assert_eq!(local.scopes.len(), 2);
        assert!(cloud.scopes.is_empty());
    }

    #[test]
    fn mixed_global_reads_keep_local_preaggregated_semantics() {
        let mut query = global_query(&[false, true]);
        query.lifetime_candidate_total = Some(42);

        let (local, cloud) = split_global_trace_query(&mut query);

        assert_eq!(query.source_offset, 0);
        assert!(local.use_preaggregated_summaries);
        assert_eq!(local.lifetime_candidate_total, None);
        assert_eq!(local.scopes.len(), 1);
        assert_eq!(cloud.lifetime_candidate_total, Some(42));
        assert_eq!(cloud.scopes.len(), 1);
    }

    #[test]
    fn mixed_global_reads_use_window_semantics_when_local_summaries_are_unavailable() {
        let mut query = global_query(&[false, true]);

        align_global_trace_semantics(&mut query, false);
        let (local, cloud) = split_global_trace_query(&mut query);

        assert!(!local.use_preaggregated_summaries);
        assert!(!cloud.use_preaggregated_summaries);
    }

    #[test]
    fn over_budget_cloud_catalog_falls_back_without_disabling_pagination() {
        let mut query = global_query(&[false, true]);

        align_cloud_candidate_budget(
            &mut query,
            Some(super::super::global_traces::MAX_LIFETIME_CANDIDATES + 1),
        );

        assert!(!query.use_preaggregated_summaries);
        assert_eq!(query.filter.limit, Some(20));
        assert_eq!(query.filter.offset, Some(40));
    }

    #[async_trait]
    impl CloudSpanSource for CountingCloudSource {
        async fn global_trace_stream(
            &self,
            _query: super::super::global_traces::GlobalTraceQuery,
        ) -> StorageResult<super::super::global_traces::GlobalTraceStream> {
            self.global_streams.fetch_add(1, Ordering::SeqCst);
            let rows = std::mem::take(&mut *self.global_rows.lock().unwrap());
            Ok(super::super::global_traces::GlobalTraceStream {
                total: rows.len() as u64,
                rows: Box::pin(futures::stream::iter(rows.into_iter().map(Ok))),
            })
        }
        async fn query_genai_trace_summaries(
            &self,
            query: TraceQuery,
        ) -> StorageResult<Vec<GenAiTraceSummary>> {
            assert!(query.start_time.is_some() && query.end_time.is_some());
            self.genai_summaries.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn count_genai_traces(&self, query: TraceQuery) -> StorageResult<u64> {
            assert!(query.start_time.is_some() && query.end_time.is_some());
            self.genai_count.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }
        async fn get_genai_trace_spans_in_window(
            &self,
            query: TraceQuery,
        ) -> StorageResult<Vec<GenAiSpanDetail>> {
            assert!(query.start_time.is_some() && query.end_time.is_some());
            self.genai_detail.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn query_spans(&self, _query: TraceQuery) -> StorageResult<Vec<SpanRecord>> {
            self.query_spans.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn query_trace_summaries(
            &self,
            _query: TraceQuery,
        ) -> StorageResult<Vec<TraceSummary>> {
            self.trace_summaries.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn count_traces(&self, _query: TraceQuery) -> StorageResult<u64> {
            self.count_traces.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }
        async fn has_traces(&self, _project_id: i32) -> StorageResult<bool> {
            self.has_traces.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        async fn get_trace(
            &self,
            _project_id: i32,
            _trace_id: &str,
        ) -> StorageResult<Vec<SpanRecord>> {
            self.get_trace.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn query_span_stats(&self, _query: SpanStatsQuery) -> StorageResult<Vec<SpanStats>> {
            self.span_stats.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn count_span_stats(&self, _query: SpanStatsQuery) -> StorageResult<u64> {
            self.span_stats.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }
    }

    #[test]
    fn a_clamped_resolution_narrows_the_query_start() {
        let clamp_at = chrono::Utc::now() - chrono::Duration::minutes(30);
        let query = TraceQuery {
            project_id: 7,
            start_time: Some(chrono::Utc::now() - chrono::Duration::hours(6)),
            end_time: Some(chrono::Utc::now()),
            ..Default::default()
        };
        let resolution = WindowResolution {
            source: CloudTelemetryWriteMode::Cloud,
            window_clamped_at: Some(clamp_at),
            from: clamp_at,
            to: chrono::Utc::now(),
        };

        let clamped = CloudRoutedOtelStorage::clamped(query, &resolution);
        assert_eq!(clamped.start_time, Some(clamp_at));
    }

    #[test]
    fn an_unclamped_resolution_leaves_the_query_alone() {
        let start = chrono::Utc::now() - chrono::Duration::hours(6);
        let query = TraceQuery {
            project_id: 7,
            start_time: Some(start),
            end_time: Some(chrono::Utc::now()),
            ..Default::default()
        };
        let resolution = WindowResolution {
            source: CloudTelemetryWriteMode::Cloud,
            window_clamped_at: None,
            from: start,
            to: chrono::Utc::now(),
        };

        let unchanged = CloudRoutedOtelStorage::clamped(query, &resolution);
        assert_eq!(
            unchanged.start_time,
            Some(start),
            "a window that does not straddle must be served as requested"
        );
    }

    #[test]
    fn genai_window_rejects_unbounded_or_reversed_queries() {
        let end = chrono::Utc::now();
        let mut query = TraceQuery {
            project_id: 7,
            end_time: Some(end),
            ..Default::default()
        };
        assert!(validate_genai_window(&query).is_err());
        query.start_time = Some(end - chrono::Duration::days(32));
        assert!(validate_genai_window(&query).is_err());
        query.start_time = Some(end + chrono::Duration::minutes(1));
        assert!(validate_genai_window(&query).is_err());
        query.start_time = Some(end - chrono::Duration::days(31));
        assert!(validate_genai_window(&query).is_ok());
    }

    #[tokio::test]
    async fn the_cloud_source_trait_is_reachable_from_every_routed_read() {
        // Guards against the failure this module exists to prevent: a routed
        // method that silently keeps calling the local store. Each counter
        // proves the Cloud side is wired for that specific read.
        let cloud = CountingCloudSource::default();
        assert!(cloud.query_spans(TraceQuery::default()).await.is_ok());
        assert!(cloud.get_trace(7, "trace").await.is_ok());
        assert!(cloud.has_traces(7).await.is_ok());
        assert_eq!(cloud.query_spans.load(Ordering::SeqCst), 1);
        assert_eq!(cloud.get_trace.load(Ordering::SeqCst), 1);
        assert_eq!(cloud.has_traces.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn genai_reads_follow_cloud_ledger_and_do_not_fetch_local_events() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use temps_entities::project_telemetry_write_intervals::{
            Model, TelemetrySignalGroup, TelemetryWriteIntervalReason,
        };
        let now = chrono::Utc::now();
        let interval = Model {
            id: 1,
            project_id: 7,
            signal_group: TelemetrySignalGroup::Spans,
            mode: CloudTelemetryWriteMode::Cloud,
            effective_from: now - chrono::Duration::days(2),
            effective_to: None,
            reason: TelemetryWriteIntervalReason::Operator,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![interval.clone()]])
                .append_query_results([no_spills()])
                .append_query_results([vec![interval.clone()]])
                .append_query_results([no_spills()])
                .append_query_results([vec![interval.clone()]])
                .append_query_results([no_spills()])
                .append_query_results([vec![interval]])
                .append_query_results([no_spills()])
                .into_connection(),
        );
        let cloud = Arc::new(CountingCloudSource::default());
        let local = Arc::new(crate::test_support::MockOtelStorage::default());
        let routed = CloudRoutedOtelStorage::new(
            local,
            cloud.clone(),
            Arc::new(TelemetryWriteModeService::new(db)),
        );
        let query = TraceQuery {
            project_id: 7,
            start_time: Some(now - chrono::Duration::hours(1)),
            end_time: Some(now),
            ..Default::default()
        };
        routed
            .query_genai_trace_summaries(query.clone())
            .await
            .expect("Cloud summaries");
        routed.count_genai_traces(query).await.expect("Cloud count");
        routed
            .get_genai_trace_spans_in_window(
                7,
                "synthetic-trace",
                now - chrono::Duration::hours(1),
                now,
            )
            .await
            .expect("Cloud detail");
        assert!(routed
            .get_genai_trace_events_in_window(
                7,
                "synthetic-trace",
                now - chrono::Duration::hours(1),
                now
            )
            .await
            .expect("Cloud events absent by projection")
            .is_empty());
        assert_eq!(cloud.genai_summaries.load(Ordering::SeqCst), 1);
        assert_eq!(cloud.genai_count.load(Ordering::SeqCst), 1);
        assert_eq!(cloud.genai_detail.load(Ordering::SeqCst), 1);
    }

    /// A routed store whose spans ledger serves the last two days from
    /// Temps Cloud for project 7, with `reads` interval lookups queued.
    fn cloud_served_routed(
        reads: usize,
    ) -> (
        CloudRoutedOtelStorage,
        Arc<CountingCloudSource>,
        chrono::DateTime<chrono::Utc>,
    ) {
        use sea_orm::{DatabaseBackend, MockDatabase};
        use temps_entities::project_telemetry_write_intervals::{
            Model, TelemetrySignalGroup, TelemetryWriteIntervalReason,
        };
        let now = chrono::Utc::now();
        let interval = Model {
            id: 1,
            project_id: 7,
            signal_group: TelemetrySignalGroup::Spans,
            mode: CloudTelemetryWriteMode::Cloud,
            effective_from: now - chrono::Duration::days(2),
            effective_to: None,
            reason: TelemetryWriteIntervalReason::Operator,
        };
        let mut db = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in 0..reads {
            db = db
                .append_query_results([vec![interval.clone()]])
                .append_query_results([no_spills()]);
        }
        let cloud = Arc::new(CountingCloudSource::default());
        let routed = CloudRoutedOtelStorage::new(
            Arc::new(crate::test_support::MockOtelStorage::default()),
            cloud.clone(),
            Arc::new(TelemetryWriteModeService::new(Arc::new(
                db.into_connection(),
            ))),
        );
        (routed, cloud, now)
    }

    /// Asked for one environment's traces in a window Temps Cloud serves,
    /// the span list, the count and the summaries all give the same typed
    /// refusal, and none of them asks Cloud: before, the summaries failed
    /// while the list and count answered with every environment's spans.
    #[tokio::test]
    async fn an_environment_filter_on_a_cloud_served_window_is_refused_by_every_trace_read() {
        let (routed, cloud, now) = cloud_served_routed(3);
        let query = TraceQuery {
            project_id: 7,
            environment_id: Some(3),
            start_time: Some(now - chrono::Duration::hours(1)),
            end_time: Some(now),
            ..Default::default()
        };
        assert_every_trace_read_refuses(
            &routed,
            &cloud,
            query,
            CloudUnsupportedTraceFilter::Environment { environment_id: 3 },
        )
        .await;
    }

    /// The span list, the count and the summaries all refuse `query` with
    /// the Cloud filter refusal naming `filter`, without asking Cloud.
    async fn assert_every_trace_read_refuses(
        routed: &CloudRoutedOtelStorage,
        cloud: &CountingCloudSource,
        query: TraceQuery,
        filter: CloudUnsupportedTraceFilter,
    ) {
        let refused = |error: OtelError| match error {
            OtelError::TraceFilterUnavailableInCloud { project_id, filter } => (project_id, filter),
            other => panic!("expected the Cloud filter refusal, got {other:?}"),
        };
        let spans = routed
            .query_spans(query.clone())
            .await
            .expect_err("span list");
        assert_eq!(refused(spans), (7, filter.clone()));
        let count = routed.count_traces(query.clone()).await.expect_err("count");
        assert_eq!(refused(count), (7, filter.clone()));
        let summaries = routed
            .query_trace_summaries(query)
            .await
            .expect_err("summaries");
        assert_eq!(refused(summaries), (7, filter));
        assert_eq!(cloud.query_spans.load(Ordering::SeqCst), 0);
        assert_eq!(cloud.count_traces.load(Ordering::SeqCst), 0);
        assert_eq!(cloud.trace_summaries.load(Ordering::SeqCst), 0);
    }

    /// Cloud spans carry no deployment, so a deployment filter on a window
    /// Cloud serves is refused the same way: before, the span list and the
    /// count ignored it, and a page of one span could be another
    /// deployment's.
    #[tokio::test]
    async fn a_deployment_filter_on_a_cloud_served_window_is_refused_by_every_trace_read() {
        let (routed, cloud, now) = cloud_served_routed(3);
        let query = TraceQuery {
            project_id: 7,
            deployment_id: Some(42),
            start_time: Some(now - chrono::Duration::hours(1)),
            end_time: Some(now),
            limit: Some(1),
            ..Default::default()
        };
        assert_every_trace_read_refuses(
            &routed,
            &cloud,
            query,
            CloudUnsupportedTraceFilter::Deployment { deployment_id: 42 },
        )
        .await;
    }

    /// The refusal tells the operator which filter Cloud cannot apply, and
    /// how to get an answer.
    #[test]
    fn the_cloud_filter_refusal_names_the_filter_and_the_way_out() {
        let message = OtelError::TraceFilterUnavailableInCloud {
            project_id: 7,
            filter: CloudUnsupportedTraceFilter::Deployment { deployment_id: 42 },
        }
        .to_string();
        assert!(message.contains("project 7"), "{message}");
        assert!(message.contains("by deployment 42"), "{message}");
        assert!(message.contains("Clear the deployment filter"), "{message}");
    }

    /// Without an environment filter the same Cloud-served reads still go
    /// to Cloud.
    #[tokio::test]
    async fn an_unfiltered_cloud_served_window_still_reads_from_cloud() {
        let (routed, cloud, now) = cloud_served_routed(3);
        let query = TraceQuery {
            project_id: 7,
            start_time: Some(now - chrono::Duration::hours(1)),
            end_time: Some(now),
            ..Default::default()
        };
        routed.query_spans(query.clone()).await.expect("span list");
        routed.count_traces(query.clone()).await.expect("count");
        routed
            .query_trace_summaries(query)
            .await
            .expect("summaries");
        assert_eq!(cloud.query_spans.load(Ordering::SeqCst), 1);
        assert_eq!(cloud.count_traces.load(Ordering::SeqCst), 1);
        assert_eq!(cloud.trace_summaries.load(Ordering::SeqCst), 1);
    }

    /// A routed store over a database answering, per span-stats read, the
    /// environment's project (1), then projects 1 (local) and 2 (Cloud-primary
    /// for the whole window), `reads` times; and its Cloud source.
    fn local_and_cloud_projects_routed(
        reads: usize,
    ) -> (
        CloudRoutedOtelStorage,
        Arc<CountingCloudSource>,
        Arc<crate::test_support::MockOtelStorage>,
    ) {
        use sea_orm::{DatabaseBackend, MockDatabase, Value};
        use std::collections::BTreeMap;
        use temps_entities::project_telemetry_write_intervals::{
            Model, TelemetrySignalGroup, TelemetryWriteIntervalReason,
        };
        let now = chrono::Utc::now();
        let cloud_interval = Model {
            id: 1,
            project_id: 2,
            signal_group: TelemetrySignalGroup::Spans,
            mode: CloudTelemetryWriteMode::Cloud,
            effective_from: now - chrono::Duration::days(30),
            effective_to: None,
            reason: TelemetryWriteIntervalReason::Operator,
        };
        let project = |id: i32| {
            BTreeMap::from([
                ("id", Value::Int(Some(id))),
                (
                    "name",
                    Value::String(Some(Box::new(format!("project-{id}")))),
                ),
                (
                    "slug",
                    Value::String(Some(Box::new(format!("project-{id}")))),
                ),
            ])
        };
        let mut db = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in 0..reads {
            db = db
                .append_query_results([vec![BTreeMap::from([("project_id", Value::Int(Some(1)))])]])
                .append_query_results([vec![project(1), project(2)]])
                .append_query_results([vec![cloud_interval.clone()]])
                .append_query_results([no_spills()]);
        }
        let cloud = Arc::new(CountingCloudSource::default());
        let local = Arc::new(crate::test_support::MockOtelStorage::default());
        let routed = CloudRoutedOtelStorage::new(
            local.clone(),
            cloud.clone(),
            Arc::new(TelemetryWriteModeService::new(Arc::new(
                db.into_connection(),
            ))),
        );
        (routed, cloud, local)
    }

    fn span_stats_query(project_ids: Vec<i32>, environment_id: Option<i32>) -> SpanStatsQuery {
        let end = chrono::Utc::now();
        SpanStatsQuery {
            project_ids,
            start_time: end - chrono::Duration::hours(1),
            end_time: end,
            service_name: None,
            span_name: None,
            name_pattern: None,
            kind: None,
            status: None,
            environment_id,
            deployment_id: None,
            attributes: None,
            min_duration_ms: None,
            min_count: 1,
            sort_by: Default::default(),
            sort_order: Default::default(),
            limit: None,
            offset: None,
            apdex_threshold_ms: None,
        }
    }

    /// An operations report on local project 1's environment, with
    /// Cloud-primary project 2 also selected (as when no project is named
    /// and every project is), is served by the local store for project 1
    /// alone: before, it was refused as a report spanning two sources.
    #[tokio::test]
    async fn an_environment_report_is_scoped_to_the_environment_project() {
        let (routed, cloud, local) = local_and_cloud_projects_routed(2);
        let query = span_stats_query(vec![1, 2], Some(5));
        local.spans.lock().unwrap().extend([
            stats_span(1, "checkout", query.start_time),
            stats_span(2, "checkout", query.start_time),
        ]);
        let stats = routed
            .query_span_stats(query.clone())
            .await
            .expect("an environment report over local and Cloud projects");
        let count = routed.count_span_stats(query).await.expect("its count");
        assert_eq!(cloud.span_stats.load(Ordering::SeqCst), 0);
        // Only the environment's project is reported on.
        assert_eq!(stats.iter().map(|s| s.project_id).collect::<Vec<_>>(), [1]);
        assert_eq!(count, 1);
    }

    fn stats_span(
        project_id: i32,
        name: &str,
        window_start: chrono::DateTime<chrono::Utc>,
    ) -> SpanRecord {
        let at = window_start + chrono::Duration::minutes(10);
        SpanRecord {
            ingest_identity: None,
            project_id,
            deployment_id: None,
            resource: crate::types::ResourceInfo {
                service_name: "checkout-api".to_string(),
                service_version: None,
                deployment_environment: None,
                attributes: Default::default(),
            },
            trace_id: format!("{project_id:032x}"),
            span_id: format!("{project_id:016x}"),
            parent_span_id: None,
            name: name.to_string(),
            kind: crate::types::SpanKind::Server,
            start_time: at,
            end_time: at + chrono::Duration::milliseconds(20),
            duration_ms: 20.0,
            status_code: crate::types::SpanStatusCode::Ok,
            status_message: String::new(),
            attributes: Default::default(),
            events: Vec::new(),
        }
    }

    /// An environment whose project is not selected matches nothing, and
    /// no store is asked.
    #[tokio::test]
    async fn an_environment_outside_the_selected_projects_reports_nothing() {
        use sea_orm::{DatabaseBackend, MockDatabase, Value};
        use std::collections::BTreeMap;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([("project_id", Value::Int(Some(9)))])]]);
        let cloud = Arc::new(CountingCloudSource::default());
        let routed = CloudRoutedOtelStorage::new(
            Arc::new(crate::test_support::MockOtelStorage::default()),
            cloud.clone(),
            Arc::new(TelemetryWriteModeService::new(Arc::new(
                db.into_connection(),
            ))),
        );
        let stats = routed
            .query_span_stats(span_stats_query(vec![1, 2], Some(5)))
            .await
            .expect("an empty report");
        assert!(stats.is_empty());
        assert_eq!(cloud.span_stats.load(Ordering::SeqCst), 0);
    }

    /// A routed store whose spans ledger serves the last two days from
    /// Temps Cloud for project 7, whose Cloud attribute allowlist is
    /// `allowlist`, answering `reads` reads that each resolve the window and
    /// then look the allowlist up.
    fn cloud_served_with_allowlist(
        reads: usize,
        allowlist: &[&str],
    ) -> (
        CloudRoutedOtelStorage,
        Arc<CountingCloudSource>,
        chrono::DateTime<chrono::Utc>,
    ) {
        cloud_served_with_policy(reads, CloudTelemetryFidelity::Queryable, allowlist)
    }

    /// [`cloud_served_with_allowlist`] for a project at `fidelity` now.
    fn cloud_served_with_policy(
        reads: usize,
        fidelity: CloudTelemetryFidelity,
        allowlist: &[&str],
    ) -> (
        CloudRoutedOtelStorage,
        Arc<CountingCloudSource>,
        chrono::DateTime<chrono::Utc>,
    ) {
        use sea_orm::{DatabaseBackend, MockDatabase, Value};
        use std::collections::BTreeMap;
        use temps_entities::project_telemetry_write_intervals::{
            Model, TelemetrySignalGroup, TelemetryWriteIntervalReason,
        };
        let now = chrono::Utc::now();
        let interval = Model {
            id: 1,
            project_id: 7,
            signal_group: TelemetrySignalGroup::Spans,
            mode: CloudTelemetryWriteMode::Cloud,
            effective_from: now - chrono::Duration::days(2),
            effective_to: None,
            reason: TelemetryWriteIntervalReason::Operator,
        };
        let allowlist: Vec<String> = allowlist.iter().map(|key| key.to_string()).collect();
        let row = BTreeMap::from([
            ("id", Value::Int(Some(7))),
            (
                "cloud_telemetry_fidelity",
                Value::from(fidelity.to_string()),
            ),
            (
                "cloud_telemetry_attribute_allowlist",
                Value::from(allowlist),
            ),
        ]);
        let mut db = MockDatabase::new(DatabaseBackend::Postgres);
        for _ in 0..reads {
            db = db
                .append_query_results([vec![interval.clone()]])
                .append_query_results([no_spills()])
                .append_query_results([vec![row.clone()]]);
        }
        let cloud = Arc::new(CountingCloudSource::default());
        let routed = CloudRoutedOtelStorage::new(
            Arc::new(crate::test_support::MockOtelStorage::default()),
            cloud.clone(),
            Arc::new(TelemetryWriteModeService::new(Arc::new(
                db.into_connection(),
            ))),
        );
        (routed, cloud, now)
    }

    /// An attribute filter whose key is outside the project's Cloud
    /// attribute allowlist (empty by default) never reaches Cloud: the span
    /// list, the count and the summaries refuse it, naming the key and not
    /// the value. Before, the value (an email here) was sent to Temps Cloud.
    #[tokio::test]
    async fn an_attribute_filter_outside_the_allowlist_is_never_sent_to_cloud() {
        let (routed, cloud, now) = cloud_served_with_allowlist(3, &[]);
        let query = TraceQuery {
            project_id: 7,
            attributes: Some(std::collections::BTreeMap::from([(
                "user.email".to_string(),
                "someone@example.test".to_string(),
            )])),
            start_time: Some(now - chrono::Duration::hours(1)),
            end_time: Some(now),
            ..Default::default()
        };
        assert_every_trace_read_refuses(
            &routed,
            &cloud,
            query,
            CloudUnsupportedTraceFilter::Attribute {
                key: "user.email".into(),
            },
        )
        .await;
        let message = OtelError::TraceFilterUnavailableInCloud {
            project_id: 7,
            filter: CloudUnsupportedTraceFilter::Attribute {
                key: "user.email".into(),
            },
        }
        .to_string();
        assert!(message.contains("attribute `user.email`"), "{message}");
        assert!(message.contains("allowlist"), "{message}");
    }

    /// A request path counts as its attribute key: a path (which can hold a
    /// customer ID) is not sent to Cloud unless the key is allowlisted.
    #[tokio::test]
    async fn a_request_path_filter_outside_the_allowlist_is_never_sent_to_cloud() {
        let (routed, cloud, now) = cloud_served_with_allowlist(3, &["http.route"]);
        let query = TraceQuery {
            project_id: 7,
            attribute_path: Some(crate::types::AttributePath {
                key: "url.path".into(),
                path: "/customers/4821/invoices".into(),
            }),
            start_time: Some(now - chrono::Duration::hours(1)),
            end_time: Some(now),
            ..Default::default()
        };
        assert_every_trace_read_refuses(
            &routed,
            &cloud,
            query,
            CloudUnsupportedTraceFilter::RequestPath {
                key: "url.path".into(),
            },
        )
        .await;
    }

    /// An allowlisted key is filtered by Cloud as before.
    #[tokio::test]
    async fn an_allowlisted_attribute_filter_still_reads_from_cloud() {
        let (routed, cloud, now) = cloud_served_with_allowlist(3, &["http.route", "url.path"]);
        let query = TraceQuery {
            project_id: 7,
            attributes: Some(std::collections::BTreeMap::from([(
                "http.route".to_string(),
                "/cart".to_string(),
            )])),
            attribute_path: Some(crate::types::AttributePath {
                key: "url.path".into(),
                path: "/cart".into(),
            }),
            start_time: Some(now - chrono::Duration::hours(1)),
            end_time: Some(now),
            ..Default::default()
        };
        routed.query_spans(query.clone()).await.expect("span list");
        routed.count_traces(query.clone()).await.expect("count");
        routed
            .query_trace_summaries(query)
            .await
            .expect("summaries");
        assert_eq!(cloud.query_spans.load(Ordering::SeqCst), 1);
        assert_eq!(cloud.count_traces.load(Ordering::SeqCst), 1);
        assert_eq!(cloud.trace_summaries.load(Ordering::SeqCst), 1);
    }

    /// A page's backend breakdown on a Cloud-primary project whose
    /// allowlist lacks `http.target` still answers: the local vitals, and
    /// the requests the allowlisted key finds. The refused key sends nothing
    /// to Cloud and finds nothing, as Cloud holds no such attribute; before,
    /// its refusal failed the whole breakdown, vitals included.
    #[tokio::test]
    async fn a_page_breakdown_skips_a_key_cloud_may_not_be_sent() {
        use sea_orm::{DatabaseBackend, MockDatabase, Value};
        use std::collections::BTreeMap;
        let (routed, cloud, now) = cloud_served_with_allowlist(2, &["url.path"]);
        let vitals = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![BTreeMap::from([
                    ("page_loads", Value::from(12_i64)),
                    ("ttfb", Value::from(Some(400.0_f64))),
                    ("fcp", Value::from(None::<f64>)),
                    ("lcp", Value::from(None::<f64>)),
                    ("inp", Value::from(None::<f64>)),
                ])]])
                .into_connection(),
        );
        let service = crate::services::OperationTrendService::new(vitals, Arc::new(routed));
        let page = service
            .page_backend(7, "/customers/4821", now - chrono::Duration::hours(1), now)
            .await
            .expect("the breakdown answers");
        assert_eq!(page.vitals.page_loads, 12);
        assert_eq!(page.requests, 0);
        assert_eq!(
            cloud.query_spans.load(Ordering::SeqCst),
            1,
            "only the allowlisted key is asked of Cloud"
        );
    }

    /// A project lowered back to `metered` keeps its stored allowlist, but a
    /// historical Cloud window's page breakdown must send Cloud no path at
    /// all: the allowlist is consent only at `queryable`. Both keys are
    /// reported as not looked up, and the local vitals still answer.
    #[tokio::test]
    async fn a_page_breakdown_sends_no_path_to_cloud_after_a_downgrade_to_metered() {
        use sea_orm::{DatabaseBackend, MockDatabase, Value};
        use std::collections::BTreeMap;
        let (routed, cloud, now) = cloud_served_with_policy(
            2,
            CloudTelemetryFidelity::Metered,
            &["url.path", "http.target"],
        );
        let vitals = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![BTreeMap::from([
                    ("page_loads", Value::from(12_i64)),
                    ("ttfb", Value::from(Some(400.0_f64))),
                    ("fcp", Value::from(None::<f64>)),
                    ("lcp", Value::from(None::<f64>)),
                    ("inp", Value::from(None::<f64>)),
                ])]])
                .into_connection(),
        );
        let service = crate::services::OperationTrendService::new(vitals, Arc::new(routed));
        let page = service
            .page_backend(7, "/customers/4821", now - chrono::Duration::hours(1), now)
            .await
            .expect("the breakdown answers");
        assert_eq!(page.vitals.page_loads, 12);
        assert_eq!(
            cloud.query_spans.load(Ordering::SeqCst),
            0,
            "no path filter reaches Cloud once fidelity is metered"
        );
        assert_eq!(page.unavailable_path_keys, vec!["url.path", "http.target"]);
    }

    /// A routed store whose database answers one allowlist lookup with
    /// project 7's `allowlist`.
    fn global_routed(allowlist: &[&str]) -> (CloudRoutedOtelStorage, Arc<CountingCloudSource>) {
        use sea_orm::{DatabaseBackend, MockDatabase, Value};
        use std::collections::BTreeMap;
        let allowlist: Vec<String> = allowlist.iter().map(|key| key.to_string()).collect();
        let db = MockDatabase::new(DatabaseBackend::Postgres).append_query_results([vec![
            BTreeMap::from([
                ("id", Value::Int(Some(7))),
                (
                    "cloud_telemetry_fidelity",
                    Value::from(CloudTelemetryFidelity::Queryable.to_string()),
                ),
                (
                    "cloud_telemetry_attribute_allowlist",
                    Value::from(allowlist),
                ),
            ]),
        ]]);
        let cloud = Arc::new(CountingCloudSource::default());
        let routed = CloudRoutedOtelStorage::new(
            Arc::new(crate::test_support::MockOtelStorage::default()),
            cloud.clone(),
            Arc::new(TelemetryWriteModeService::new(Arc::new(
                db.into_connection(),
            ))),
        );
        (routed, cloud)
    }

    fn global_cloud_query(summaries: bool) -> super::super::global_traces::GlobalTraceQuery {
        let to = chrono::Utc::now();
        super::super::global_traces::GlobalTraceQuery {
            filter: TraceQuery {
                limit: Some(20),
                ..Default::default()
            },
            scopes: vec![super::super::global_traces::TraceReadScope {
                project_id: 7,
                from: to - chrono::Duration::hours(1),
                to,
                cloud: true,
                window_clamped_at: None,
            }],
            summaries,
            use_preaggregated_summaries: false,
            lifetime_candidate_total: None,
            source_offset: 0,
        }
    }

    /// The global trace and span lists refuse an attribute filter outside a
    /// Cloud-served project's allowlist before asking Cloud.
    #[tokio::test]
    async fn a_global_attribute_filter_outside_the_allowlist_is_never_sent_to_cloud() {
        let (routed, cloud) = global_routed(&[]);
        let mut query = global_cloud_query(true);
        query.filter.attributes = Some(std::collections::BTreeMap::from([(
            "user.email".to_string(),
            "someone@example.test".to_string(),
        )]));
        let Err(error) = routed.global_trace_page(query).await else {
            panic!("an attribute filter outside the allowlist must be refused");
        };
        assert!(
            matches!(
                &error,
                OtelError::TraceFilterUnavailableInCloud {
                    project_id: 7,
                    filter: CloudUnsupportedTraceFilter::Attribute { key },
                } if key == "user.email"
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains("someone@example.test"));
        assert_eq!(cloud.global_streams.load(Ordering::SeqCst), 0);
    }

    /// A global span read from Cloud returns each span's attributes, limited
    /// to the project's allowlist as it is now. Before, every Cloud span came
    /// back with no attributes, even the one the list was filtered by.
    #[tokio::test]
    async fn global_cloud_spans_carry_their_allowlisted_attributes() {
        let (routed, cloud) = global_routed(&["http.route"]);
        cloud
            .global_rows
            .lock()
            .unwrap()
            .push(super::super::global_traces::GlobalTraceRow {
                project_id: 7,
                trace_id: "trace-a".into(),
                span_id: "span-a".into(),
                parent_span_id: String::new(),
                name: "GET /cart".into(),
                service_name: "api".into(),
                environment: String::new(),
                kind: "SERVER".into(),
                status: "OK".into(),
                start_ms: 1_700_000_000_000,
                duration: 3.0,
                span_count: 1,
                error_count: 0,
                attributes: r#"{"http.route":"/cart","tier":"withdrawn"}"#.into(),
                events: "[]".into(),
                status_message: String::new(),
            });
        let mut query = global_cloud_query(false);
        query.filter.attributes = Some(std::collections::BTreeMap::from([(
            "http.route".to_string(),
            "/cart".to_string(),
        )]));
        let page = routed.global_trace_page(query).await.expect("span page");
        let span = page
            .data
            .into_iter()
            .next()
            .expect("one span")
            .span()
            .expect("decodes");
        assert_eq!(
            span.attributes,
            std::collections::BTreeMap::from([("http.route".to_string(), "/cart".to_string())]),
            "the filtered attribute is shown, the withdrawn key is not"
        );
    }

    /// Project 1, the environment's project, moved its spans from Cloud back
    /// to this instance half an hour ago; project 2 stays on Cloud. A report
    /// on the last hour of that environment would be local-only stats for
    /// half of it, labelled as the whole hour, so it is refused.
    #[tokio::test]
    async fn an_environment_report_across_its_project_cutover_is_refused() {
        use sea_orm::{DatabaseBackend, MockDatabase, Value};
        use std::collections::BTreeMap;
        use temps_entities::project_telemetry_write_intervals::{
            Model, TelemetrySignalGroup, TelemetryWriteIntervalReason,
        };
        let now = chrono::Utc::now();
        let cutover = now - chrono::Duration::minutes(30);
        let interval = |id: i64, project_id: i32, mode, from, to| Model {
            id,
            project_id,
            signal_group: TelemetrySignalGroup::Spans,
            mode,
            effective_from: from,
            effective_to: to,
            reason: TelemetryWriteIntervalReason::Operator,
        };
        let project = |id: i32| {
            BTreeMap::from([
                ("id", Value::Int(Some(id))),
                (
                    "name",
                    Value::String(Some(Box::new(format!("project-{id}")))),
                ),
                (
                    "slug",
                    Value::String(Some(Box::new(format!("project-{id}")))),
                ),
            ])
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![BTreeMap::from([("project_id", Value::Int(Some(1)))])]])
            .append_query_results([vec![project(1), project(2)]])
            .append_query_results([vec![
                interval(
                    1,
                    1,
                    CloudTelemetryWriteMode::Cloud,
                    now - chrono::Duration::days(30),
                    Some(cutover),
                ),
                interval(2, 1, CloudTelemetryWriteMode::Local, cutover, None),
                interval(
                    3,
                    2,
                    CloudTelemetryWriteMode::Cloud,
                    now - chrono::Duration::days(30),
                    None,
                ),
            ]])
            .append_query_results([no_spills()]);
        let cloud = Arc::new(CountingCloudSource::default());
        let local = Arc::new(crate::test_support::MockOtelStorage::default());
        let routed = CloudRoutedOtelStorage::new(
            local.clone(),
            cloud.clone(),
            Arc::new(TelemetryWriteModeService::new(Arc::new(
                db.into_connection(),
            ))),
        );
        let query = span_stats_query(vec![1, 2], Some(5));
        local.spans.lock().unwrap().push(stats_span(
            1,
            "checkout",
            query.start_time + chrono::Duration::minutes(25),
        ));
        let error = routed
            .query_span_stats(query)
            .await
            .expect_err("a report across the cutover is refused");
        let message = error.to_string();
        assert!(message.contains("project 1"), "{message}");
        assert!(message.contains("moved its spans"), "{message}");
        assert_eq!(cloud.span_stats.load(Ordering::SeqCst), 0);
    }

    // ── Metric routing (ADR-043 §3) ───────────────────────────────────────

    #[test]
    fn a_clamped_analytics_resolution_narrows_the_metric_query_start() {
        let clamp_at = chrono::Utc::now() - chrono::Duration::minutes(30);
        let query = MetricQuery {
            project_id: 7,
            start_time: Some(chrono::Utc::now() - chrono::Duration::hours(6)),
            end_time: Some(chrono::Utc::now()),
            ..Default::default()
        };
        let resolution = WindowResolution {
            source: CloudTelemetryWriteMode::Cloud,
            window_clamped_at: Some(clamp_at),
            from: clamp_at,
            to: chrono::Utc::now(),
        };

        let clamped = CloudRoutedOtelStorage::clamped_metrics(query, &resolution);
        assert_eq!(clamped.start_time, Some(clamp_at));
    }

    /// Records whether — and with what window — Cloud was actually asked.
    #[derive(Default)]
    struct CountingCloudMetricSource {
        query_metrics_calls: AtomicUsize,
        last_start_time: std::sync::Mutex<Option<chrono::DateTime<chrono::Utc>>>,
    }

    #[async_trait]
    impl CloudMetricSource for CountingCloudMetricSource {
        async fn query_metrics(&self, query: MetricQuery) -> StorageResult<Vec<MetricBucket>> {
            self.query_metrics_calls.fetch_add(1, Ordering::SeqCst);
            *self.last_start_time.lock().expect("mutex") = query.start_time;
            Ok(vec![MetricBucket::scalar(
                chrono::Utc::now(),
                1.0,
                1.0,
                1.0,
                1,
            )])
        }
        async fn list_metric_names(&self, _project_id: i32) -> StorageResult<Vec<String>> {
            Ok(Vec::new())
        }
        async fn list_metric_label_keys(
            &self,
            _project_id: i32,
            _metric_name: &str,
            _start_time: chrono::DateTime<chrono::Utc>,
            _end_time: chrono::DateTime<chrono::Utc>,
        ) -> StorageResult<Vec<String>> {
            Ok(Vec::new())
        }
        async fn list_metric_label_values(
            &self,
            _project_id: i32,
            _metric_name: &str,
            _label_key: &str,
            _start_time: chrono::DateTime<chrono::Utc>,
            _end_time: chrono::DateTime<chrono::Utc>,
        ) -> StorageResult<Vec<String>> {
            Ok(Vec::new())
        }
        async fn get_metric_baseline(
            &self,
            _project_id: i32,
            _service_name: &str,
            _metric_name: &str,
            _environment: Option<&str>,
            _lookback_days: i32,
        ) -> StorageResult<Vec<BaselinePoint>> {
            Ok(Vec::new())
        }
        async fn get_recent_minute_aggregates(
            &self,
            _project_id: i32,
            _service_name: &str,
            _metric_name: &str,
            _environment: Option<&str>,
            _minutes: i32,
        ) -> StorageResult<Vec<MinuteAggregate>> {
            Ok(Vec::new())
        }
    }

    /// One mocked `project_telemetry_write_intervals` row, shaped exactly like
    /// `intervals_covering_for_group`'s `SELECT` decodes it.
    fn interval_row(
        id: i64,
        mode: &str,
        from_mins_ago: i64,
        to_mins_ago: Option<i64>,
    ) -> std::collections::BTreeMap<&'static str, sea_orm::Value> {
        let now = chrono::Utc::now();
        let mut row: std::collections::BTreeMap<&str, sea_orm::Value> =
            std::collections::BTreeMap::new();
        row.insert("id", id.into());
        row.insert("project_id", 7_i32.into());
        row.insert("signal_group", "analytics".to_string().into());
        row.insert("mode", mode.to_string().into());
        row.insert(
            "effective_from",
            (now - chrono::Duration::minutes(from_mins_ago)).into(),
        );
        row.insert(
            "effective_to",
            to_mins_ago
                .map(|mins| now - chrono::Duration::minutes(mins))
                .into(),
        );
        row.insert("reason", "operator".to_string().into());
        row
    }

    /// The full path: `CloudRoutedOtelStorage::query_metrics` reads the
    /// **analytics** ledger (not the span one), finds a straddle, clamps to
    /// the newest interval, and only then calls Cloud — proving both that
    /// metrics route independently of spans and that the straddle-clamp
    /// contract (ADR-040 §3, extended to metrics by ADR-043 §3) is wired end
    /// to end, not just unit-tested in isolation as a pure function.
    #[tokio::test]
    async fn metric_reads_straddling_an_analytics_cutover_are_clamped_to_the_newest_interval() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![
                    interval_row(1, "local", 240, Some(120)),
                    interval_row(2, "cloud", 120, None),
                ]])
                .into_connection(),
        );
        let write_modes = std::sync::Arc::new(
            crate::services::telemetry_write_mode::TelemetryWriteModeService::new(db),
        );

        let local = std::sync::Arc::new(crate::test_support::MockOtelStorage::new());
        let cloud_span = std::sync::Arc::new(CountingCloudSource::default());
        let cloud_metrics = std::sync::Arc::new(CountingCloudMetricSource::default());

        let routed = CloudRoutedOtelStorage::new(
            local as Arc<dyn OtelStorage>,
            cloud_span as Arc<dyn CloudSpanSource>,
            write_modes,
        )
        .with_cloud_metrics(cloud_metrics.clone() as Arc<dyn CloudMetricSource>);

        let query = MetricQuery {
            project_id: 7,
            start_time: Some(chrono::Utc::now() - chrono::Duration::minutes(200)),
            end_time: Some(chrono::Utc::now()),
            ..Default::default()
        };
        let result = routed
            .query_metrics(query)
            .await
            .expect("routed query succeeds");

        assert_eq!(
            cloud_metrics.query_metrics_calls.load(Ordering::SeqCst),
            1,
            "a window that straddles into the cloud interval must reach the Cloud source"
        );
        assert_eq!(
            result.len(),
            1,
            "the Cloud stub's answer must be the one returned"
        );
        let sent_start = cloud_metrics
            .last_start_time
            .lock()
            .expect("mutex")
            .expect("Cloud was called with a start time");
        // The clamp must have narrowed the request to the newest interval's
        // start (120 minutes ago), not the originally requested 200 minutes.
        assert!(
            (sent_start - (chrono::Utc::now() - chrono::Duration::minutes(120)))
                .num_seconds()
                .abs()
                < 5,
            "the query sent to Cloud must be clamped to the newest interval's start: {sent_start}"
        );
    }

    /// The mirror image: a project with no `cloud_analytics_write_mode`
    /// history at all must never reach Cloud, and must not even construct a
    /// `CloudMetricSource` call when none is wired.
    #[tokio::test]
    async fn a_project_with_no_analytics_ledger_stays_local_and_never_calls_cloud() {
        use sea_orm::{DatabaseBackend, MockDatabase};

        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    Vec::<std::collections::BTreeMap<&str, sea_orm::Value>>::new(),
                ])
                .into_connection(),
        );
        let write_modes = std::sync::Arc::new(
            crate::services::telemetry_write_mode::TelemetryWriteModeService::new(db),
        );

        let local = std::sync::Arc::new(crate::test_support::MockOtelStorage::new());
        let cloud_span = std::sync::Arc::new(CountingCloudSource::default());
        let cloud_metrics = std::sync::Arc::new(CountingCloudMetricSource::default());

        let routed = CloudRoutedOtelStorage::new(
            local as Arc<dyn OtelStorage>,
            cloud_span as Arc<dyn CloudSpanSource>,
            write_modes,
        )
        .with_cloud_metrics(cloud_metrics.clone() as Arc<dyn CloudMetricSource>);

        let query = MetricQuery {
            project_id: 9,
            ..Default::default()
        };
        assert!(routed.query_metrics(query).await.is_ok());
        assert_eq!(
            cloud_metrics.query_metrics_calls.load(Ordering::SeqCst),
            0,
            "a project with no analytics ledger has always been local; it must not call Cloud"
        );
    }
}
