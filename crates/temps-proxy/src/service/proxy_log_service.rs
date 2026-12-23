// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::traffic_aggregation::{
    TrafficAggregationRequest, TrafficAggregationResponse, MAX_TRAFFIC_PAGE_SIZE,
};
use chrono::{DateTime, Utc};
use sea_orm::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use temps_core::UtcDateTime;
use temps_entities::proxy_logs;
use thiserror::Error;
use utoipa::ToSchema;

#[derive(Error, Debug)]
pub enum ProxyLogServiceError {
    #[error("Database error: {0}")]
    DatabaseError(#[from] sea_orm::DbErr),

    #[error("Invalid filter parameters: {0}")]
    InvalidFilter(String),

    #[error("Traffic aggregation rate limit exceeded: {reason}")]
    TrafficAggregationRateLimited { reason: &'static str },

    #[error("Traffic aggregation exceeded its {timeout_seconds}-second execution deadline")]
    TrafficAggregationTimeout { timeout_seconds: u64 },

    /// The grouping produced more distinct groups than the storage backend will
    /// aggregate (ClickHouse `max_rows_to_group_by` with
    /// `group_by_overflow_mode = throw`).
    ///
    /// This is the ceiling that the old blanket 7-day cap on high-cardinality
    /// dimensions was standing in for. Reporting it directly is strictly better:
    /// it fires only for the projects that actually exceed the limit, and it can
    /// say what to change. Grouping by raw `path` is the usual trigger, since
    /// paths are not template-normalized and `/users/1` and `/users/2` count as
    /// two groups.
    #[error(
        "Traffic aggregation grouped by {dimensions} produced more than {max_groups} \
         distinct groups over this time range. Narrow the range, add a filter, or \
         group by fewer dimensions."
    )]
    TrafficAggregationTooManyGroups { dimensions: String, max_groups: u64 },

    /// A ClickHouse operation failed. `operation` names the storage method
    /// (e.g. `list_with_filters`, `write_batch`) so logs/responses can identify
    /// exactly which read/write path hit the backend error. Not a `#[from]` of
    /// `clickhouse::error::Error` because we always want the operation context.
    #[error("ClickHouse error during {operation}: {reason}")]
    ClickHouse { operation: String, reason: String },
}

/// Postgres SQLSTATE for `deadlock_detected`.
const SQLSTATE_DEADLOCK_DETECTED: &str = "40P01";
/// Postgres SQLSTATE for `serialization_failure`.
const SQLSTATE_SERIALIZATION_FAILURE: &str = "40001";

impl ProxyLogServiceError {
    /// `true` when Postgres rolled the statement back because of a lock or
    /// serialization conflict (`40P01` deadlock detected, `40001`
    /// serialization failure) and re-running the identical statement is the
    /// documented remedy. Both leave no partial rows behind, so retrying
    /// cannot duplicate entries. Every other error -- connection loss,
    /// constraint violations, a ClickHouse failure -- is not retried: it will
    /// not change on a second attempt, or a second attempt could duplicate
    /// rows.
    pub fn is_transient_write_conflict(&self) -> bool {
        use sea_orm::{DbErr, RuntimeErr};

        let error = match self {
            ProxyLogServiceError::DatabaseError(
                DbErr::Exec(RuntimeErr::SqlxError(error))
                | DbErr::Query(RuntimeErr::SqlxError(error)),
            ) => error,
            ProxyLogServiceError::DatabaseError(_)
            | ProxyLogServiceError::InvalidFilter(_)
            | ProxyLogServiceError::TrafficAggregationRateLimited { .. }
            | ProxyLogServiceError::TrafficAggregationTimeout { .. }
            | ProxyLogServiceError::TrafficAggregationTooManyGroups { .. }
            | ProxyLogServiceError::ClickHouse { .. } => return false,
        };
        error
            .as_database_error()
            .and_then(|database_error| database_error.code())
            .is_some_and(|code| {
                code == SQLSTATE_DEADLOCK_DETECTED || code == SQLSTATE_SERIALIZATION_FAILURE
            })
    }
}

/// Response model for proxy logs
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProxyLogResponse {
    pub id: i32,
    pub timestamp: String,
    pub method: String,
    pub path: String,
    pub query_string: Option<String>,
    pub host: String,
    pub status_code: i16,
    pub response_time_ms: Option<i32>,
    pub request_source: String,
    pub is_system_request: bool,
    pub routing_status: String,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub session_id: Option<i32>,
    pub visitor_id: Option<i32>,
    pub container_id: Option<String>,
    pub upstream_host: Option<String>,
    pub error_message: Option<String>,
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    pub referrer: Option<String>,
    pub request_id: String,
    pub ip_geolocation_id: Option<i32>,
    pub browser: Option<String>,
    pub browser_version: Option<String>,
    pub operating_system: Option<String>,
    pub device_type: Option<String>,
    pub is_bot: Option<bool>,
    pub bot_name: Option<String>,
    pub request_size_bytes: Option<i64>,
    pub response_size_bytes: Option<i64>,
    pub cache_status: Option<String>,
    /// Inbound request headers, credential values already replaced with
    /// `[REDACTED]` at ingest (see [`crate::redaction`]). `None` when the entry
    /// predates header capture or was written by a path that doesn't record
    /// them; an empty map means "captured, but no headers", which is different
    /// and worth being able to tell apart.
    ///
    /// A `BTreeMap` rather than a raw `serde_json::Value` so the schema stays
    /// typed and the UI gets a stable alphabetical ordering for free.
    pub request_headers: Option<BTreeMap<String, String>>,
    /// Upstream response headers, redacted on the same terms as
    /// [`Self::request_headers`].
    pub response_headers: Option<BTreeMap<String, String>>,
    /// What Shield would have done with the request: `log`, `challenge` or
    /// `block`. `None` when no reputation list holds the client.
    #[schema(example = "block")]
    pub shield_verdict: Option<String>,
    /// The lists that hold the client, and the range on each.
    #[schema(example = json!(["spamhaus_drop (192.0.2.0/24)"]))]
    pub shield_reasons: Vec<String>,
    /// The client's JA4 TLS fingerprint, when its source gives one.
    #[schema(example = "t13d1516h2_8daaf6152771_e5627efa2ab1")]
    pub ja4: Option<String>,
    /// Where the JA4 came from: `direct`, `cloudflare`, `bunny`, `local` or
    /// `edge`.
    #[schema(example = "direct")]
    pub ja4_source: Option<String>,
}

/// The stored reasons, a JSON array of strings; anything else reads as none.
pub fn shield_reasons_from_json(value: Option<serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::Array(reasons)) => reasons
            .iter()
            .filter_map(|reason| reason.as_str().map(str::to_string))
            .collect(),
        Some(_) | None => Vec::new(),
    }
}

/// The reasons as stored: `None` when there are none.
pub fn shield_reasons_to_json(reasons: &[String]) -> Option<serde_json::Value> {
    (!reasons.is_empty()).then(|| serde_json::Value::from(reasons.to_vec()))
}

/// Convert a stored header blob into a typed, sorted map.
///
/// Headers are persisted as a flat JSON object. A non-object blob yields `None`
/// rather than being surfaced half-parsed — a malformed blob is a storage-layer
/// bug, and rendering fragments of it in the console would be misleading.
/// Non-string values shouldn't occur (the proxy writes `HashMap<String,
/// String>`) but are stringified rather than dropped, so a surprise is visible
/// instead of silently missing.
fn headers_from_json(value: Option<serde_json::Value>) -> Option<BTreeMap<String, String>> {
    let serde_json::Value::Object(object) = value? else {
        return None;
    };
    let mut headers = object
        .into_iter()
        .map(|(name, value)| match value {
            serde_json::Value::String(text) => (name, text),
            other => (name, other.to_string()),
        })
        .collect();
    // Older rows can predate ingestion redaction. Apply the current policy
    // after conversion so non-string values also pass through it.
    crate::redaction::redact_headers(&mut headers);
    Some(headers)
}

impl From<proxy_logs::Model> for ProxyLogResponse {
    fn from(model: proxy_logs::Model) -> Self {
        Self {
            id: model.id,
            timestamp: model.timestamp.to_rfc3339(),
            method: model.method,
            path: model.path,
            query_string: model.query_string,
            host: model.host,
            status_code: model.status_code,
            response_time_ms: model.response_time_ms,
            request_source: model.request_source,
            is_system_request: model.is_system_request,
            routing_status: model.routing_status,
            project_id: model.project_id,
            environment_id: model.environment_id,
            deployment_id: model.deployment_id,
            session_id: model.session_id,
            visitor_id: model.visitor_id,
            container_id: model.container_id,
            upstream_host: model.upstream_host,
            error_message: model.error_message,
            client_ip: model.client_ip,
            user_agent: model.user_agent,
            referrer: model.referrer,
            request_id: model.request_id,
            ip_geolocation_id: model.ip_geolocation_id,
            browser: model.browser,
            browser_version: model.browser_version,
            operating_system: model.operating_system,
            device_type: model.device_type,
            is_bot: model.is_bot,
            bot_name: model.bot_name,
            request_size_bytes: model.request_size_bytes,
            response_size_bytes: model.response_size_bytes,
            cache_status: model.cache_status,
            request_headers: headers_from_json(model.request_headers),
            response_headers: headers_from_json(model.response_headers),
            shield_verdict: model.shield_verdict,
            shield_reasons: shield_reasons_from_json(model.shield_reasons),
            ja4: model.ja4,
            ja4_source: model.ja4_source,
        }
    }
}

/// Request to create a proxy log entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateProxyLogRequest {
    pub method: String,
    pub path: String,
    pub query_string: Option<String>,
    pub host: String,
    pub status_code: i16,
    pub response_time_ms: Option<i32>,
    pub request_source: String,
    pub is_system_request: bool,
    pub routing_status: String,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub session_id: Option<i32>,
    pub visitor_id: Option<i32>,
    /// Visitor UUID from the stateless cookie codec; used by the batch writer
    /// to resolve the UUID → i32 FK at flush time via the moka cache.
    pub visitor_uuid: Option<String>,
    /// Session UUID from the stateless cookie codec; used analogously.
    pub session_uuid: Option<String>,
    pub container_id: Option<String>,
    pub upstream_host: Option<String>,
    pub error_message: Option<String>,
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    pub referrer: Option<String>,
    pub request_id: String,
    pub ip_geolocation_id: Option<i32>,
    pub browser: Option<String>,
    pub browser_version: Option<String>,
    pub operating_system: Option<String>,
    pub device_type: Option<String>,
    pub is_bot: Option<bool>,
    pub bot_name: Option<String>,
    pub request_size_bytes: Option<i64>,
    pub response_size_bytes: Option<i64>,
    pub cache_status: Option<String>,
    pub request_headers: Option<serde_json::Value>,
    pub response_headers: Option<serde_json::Value>,
    /// W3C `traceparent` trace_id (32 hex chars) extracted from inbound
    /// headers. `None` when the client didn't send `traceparent`. Lets the
    /// unified Observe view join this row with child OTel spans, runtime
    /// log lines, and any captured exceptions for the same trace.
    pub trace_id: Option<String>,
    /// Set by the deployment runtime (or async stamping) when this request
    /// produced a captured exception. Lets the Observe row deep-link to the
    /// error group without an extra query.
    pub error_group_id: Option<i32>,
    /// What Shield would have done with the request (ADR 066 D1): `log`,
    /// `challenge` or `block`. `None` when no list holds the client.
    #[serde(default)]
    pub shield_verdict: Option<String>,
    /// Why, e.g. `spamhaus_drop (192.0.2.0/24)`. Empty when
    /// `shield_verdict` is `None`.
    #[serde(default)]
    pub shield_reasons: Vec<String>,
    /// The client's JA4 TLS fingerprint (ADR 066 D4). `None` when its
    /// source gives none: plain HTTP, a CDN without the header.
    #[serde(default)]
    pub ja4: Option<String>,
    /// Where the JA4 came from: `direct`, `cloudflare`, `bunny`, `local` or
    /// `edge`. `None` when the client could not be resolved.
    #[serde(default)]
    pub ja4_source: Option<String>,
}

pub struct ProxyLogService {
    db: Arc<DatabaseConnection>,
    ip_service: Arc<temps_geo::IpAddressService>,
    /// Optional alternative storage backend. When `Some`, every read method that
    /// the HTTP handlers call dispatches to this trait object (the ClickHouse
    /// backend) instead of running the inline TimescaleDB query. When `None`
    /// (the default), the inline TimescaleDB logic runs unchanged —
    /// byte-for-byte identical to the prior behaviour.
    ///
    /// IMPORTANT: this is ALWAYS `None` for the `ProxyLogService` that the
    /// [`crate::storage::TimescaleDbProxyLogStore`] holds internally as its read
    /// relay, so the TimescaleDB trait impl never recurses back into a dispatch.
    storage: Option<Arc<dyn crate::storage::ProxyLogStorage>>,
    aggregate_slots: Arc<tokio::sync::Semaphore>,
    aggregate_limits: moka::future::Cache<i32, Arc<AggregateLimitState>>,
}

const MAX_CONCURRENT_TRAFFIC_AGGREGATIONS: usize = 4;
const MAX_TRAFFIC_AGGREGATIONS_PER_PROJECT_PER_MINUTE: usize = 60;
const TRAFFIC_AGGREGATION_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an aggregation waits for a free slot before it is refused as busy.
const TRAFFIC_AGGREGATION_SLOT_WAIT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct AggregateLimitState {
    recent_requests: Mutex<VecDeque<Instant>>,
}

impl AggregateLimitState {
    fn record_request(&self, now: Instant) -> bool {
        let mut requests = self
            .recent_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cutoff = now - Duration::from_secs(60);
        while requests.front().is_some_and(|started| *started <= cutoff) {
            requests.pop_front();
        }
        if requests.len() >= MAX_TRAFFIC_AGGREGATIONS_PER_PROJECT_PER_MINUTE {
            return false;
        }
        requests.push_back(now);
        true
    }
}

fn aggregate_limit_cache() -> moka::future::Cache<i32, Arc<AggregateLimitState>> {
    moka::future::Cache::builder()
        .max_capacity(1_024)
        .time_to_idle(Duration::from_secs(10 * 60))
        .build()
}

/// The ±1-day lookup window around a row's event time, used to bound
/// hypertable/partition scans in the single-row lookups. Uses checked
/// arithmetic and saturates at the representable range so a hostile or absurd
/// `timestamp` query parameter (e.g. `+262142-12-31`) can never panic the
/// handler on overflow — a bare `ts + Duration::days(1)` would `expect()`.
fn day_window(ts: UtcDateTime) -> (UtcDateTime, UtcDateTime) {
    let day = chrono::Duration::days(1);
    let lo = ts
        .checked_sub_signed(day)
        .unwrap_or(chrono::DateTime::<Utc>::MIN_UTC);
    let hi = ts
        .checked_add_signed(day)
        .unwrap_or(chrono::DateTime::<Utc>::MAX_UTC);
    (lo, hi)
}

impl ProxyLogService {
    /// Construct a service that talks directly to TimescaleDB (the default).
    pub fn new(db: Arc<DatabaseConnection>, ip_service: Arc<temps_geo::IpAddressService>) -> Self {
        Self {
            db,
            ip_service,
            storage: None,
            aggregate_slots: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_TRAFFIC_AGGREGATIONS,
            )),
            aggregate_limits: aggregate_limit_cache(),
        }
    }

    /// Construct a service that dispatches every read through the supplied
    /// storage backend (used to serve handlers from ClickHouse when
    /// `TEMPS_CLICKHOUSE_*` is configured). The `db` / `ip_service` are still
    /// held so any non-dispatched path (e.g. `create`) keeps working, but the
    /// list / lookup / stats methods delegate to `storage`.
    pub fn with_storage(
        db: Arc<DatabaseConnection>,
        ip_service: Arc<temps_geo::IpAddressService>,
        storage: Arc<dyn crate::storage::ProxyLogStorage>,
    ) -> Self {
        Self {
            db,
            ip_service,
            storage: Some(storage),
            aggregate_slots: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_TRAFFIC_AGGREGATIONS,
            )),
            aggregate_limits: aggregate_limit_cache(),
        }
    }

    pub async fn aggregate_traffic(
        &self,
        project_id: i32,
        request: TrafficAggregationRequest,
    ) -> Result<TrafficAggregationResponse, ProxyLogServiceError> {
        request.validate()?;
        let project_limit = self
            .aggregate_limits
            .get_with(project_id, async {
                Arc::new(AggregateLimitState::default())
            })
            .await;
        if !project_limit.record_request(Instant::now()) {
            return Err(ProxyLogServiceError::TrafficAggregationRateLimited {
                reason: "project request budget exhausted",
            });
        }
        let _permit =
            acquire_aggregate_slot(&self.aggregate_slots, TRAFFIC_AGGREGATION_SLOT_WAIT).await?;

        let query = async {
            if let Some(storage) = &self.storage {
                return storage.aggregate_traffic(project_id, request).await;
            }
            let storage = crate::storage::TimescaleDbProxyLogStore::new(
                self.db.clone(),
                self.ip_service.clone(),
            );
            crate::storage::ProxyLogStorage::aggregate_traffic(&storage, project_id, request).await
        };
        tokio::time::timeout(TRAFFIC_AGGREGATION_TIMEOUT, query)
            .await
            .map_err(|_| ProxyLogServiceError::TrafficAggregationTimeout {
                timeout_seconds: TRAFFIC_AGGREGATION_TIMEOUT.as_secs(),
            })?
    }

    /// Create a new proxy log entry asynchronously
    pub async fn create(
        &self,
        mut request: CreateProxyLogRequest,
    ) -> Result<proxy_logs::Model, ProxyLogServiceError> {
        // Strip credentials before anything is written. The batched hot path
        // redacts in `send_or_drop`; this is the other way a row reaches the
        // table, so it redacts too — a caller must not be able to persist a
        // `Cookie` header or an OAuth `?code=` by picking this entry point.
        crate::redaction::redact_log_entry(&mut request);

        let now = Utc::now();
        let created_date = now.date_naive();

        // Enrich with IP geolocation if not provided
        if request.ip_geolocation_id.is_none() {
            if let Some(ref client_ip) = request.client_ip {
                if let Ok(geolocation_id) = self.ip_service.get_or_create_ip(client_ip).await {
                    request.ip_geolocation_id = Some(geolocation_id.id);
                }
            }
        }

        // Parse user agent if not already parsed
        if request.browser.is_none() {
            if let Some(ref ua_string) = request.user_agent {
                let parser = woothee::parser::Parser::new();
                if let Some(ua) = parser.parse(ua_string) {
                    request.browser = Some(ua.name.to_string());
                    request.browser_version = Some(ua.version.to_string());
                    request.operating_system = Some(ua.os.to_string());
                    request.device_type = match ua.category {
                        "smartphone" => Some("mobile".to_string()),
                        "mobilephone" => Some("mobile".to_string()),
                        "pc" => Some("desktop".to_string()),
                        _ => Some(ua.category.to_string()),
                    };
                }
            }
        }

        // Detect bots/crawlers if not already detected. AI-agent detection runs
        // first so the canonical agent name (e.g. `GPTBot`, `ClaudeBot`) wins
        // over the looser substring `CrawlerDetector` would otherwise return.
        // That keeps `GROUP BY bot_name` aggregations stable on the analytics
        // side and avoids a second `user_agent ILIKE` scan per request.
        if request.is_bot.is_none() {
            if let Some(ref ua_string) = request.user_agent {
                if let Some(ai) = crate::ai_agent_detector::detect(Some(ua_string)) {
                    request.is_bot = Some(true);
                    request.bot_name = Some(ai.agent.to_string());
                } else {
                    let crawler_name =
                        crate::crawler_detector::CrawlerDetector::get_crawler_name(Some(ua_string));
                    request.is_bot = Some(crawler_name.is_some());
                    request.bot_name = crawler_name;
                }
            }
        }

        let new_log = proxy_logs::ActiveModel {
            timestamp: Set(now),
            method: Set(request.method),
            path: Set(request.path),
            query_string: Set(request.query_string),
            host: Set(request.host),
            status_code: Set(request.status_code),
            response_time_ms: Set(request.response_time_ms),
            request_source: Set(request.request_source),
            is_system_request: Set(request.is_system_request),
            routing_status: Set(request.routing_status),
            project_id: Set(request.project_id),
            environment_id: Set(request.environment_id),
            deployment_id: Set(request.deployment_id),
            session_id: Set(request.session_id),
            visitor_id: Set(request.visitor_id),
            container_id: Set(request.container_id),
            upstream_host: Set(request.upstream_host),
            error_message: Set(request.error_message),
            client_ip: Set(request.client_ip),
            user_agent: Set(request.user_agent),
            referrer: Set(request.referrer),
            request_id: Set(request.request_id),
            ip_geolocation_id: Set(request.ip_geolocation_id),
            browser: Set(request.browser),
            browser_version: Set(request.browser_version),
            operating_system: Set(request.operating_system),
            device_type: Set(request.device_type),
            is_bot: Set(request.is_bot),
            bot_name: Set(request.bot_name),
            request_size_bytes: Set(request.request_size_bytes),
            response_size_bytes: Set(request.response_size_bytes),
            cache_status: Set(request.cache_status),
            request_headers: Set(request.request_headers),
            response_headers: Set(request.response_headers),
            created_date: Set(created_date),
            trace_id: Set(request.trace_id),
            error_group_id: Set(request.error_group_id),
            ..Default::default()
        };

        let result = new_log.insert(self.db.as_ref()).await?;
        Ok(result)
    }

    /// Get proxy logs with filters and pagination
    /// Build the filtered + sorted Sea-ORM select for the proxy-log list.
    ///
    /// Returns the query plus whether any narrowing predicate was applied
    /// (drives the planner-stats approximate-count fast path in
    /// [`Self::list_with_filters`]). Shared by the counted pagination path and
    /// the count-free [`Self::list_page`] feed path so the two can never drift.
    fn build_list_query(
        start_date: Option<UtcDateTime>,
        end_date: Option<UtcDateTime>,
        filters: crate::handler::proxy_logs::ProxyLogsQuery,
    ) -> (sea_orm::Select<proxy_logs::Entity>, bool) {
        let mut query = proxy_logs::Entity::find();

        // Whether any narrowing predicate is set. When nothing is filtered,
        // the pagination total is just the whole-table row count, which on
        // this hypertable we can read from planner stats in microseconds via
        // `approximate_row_count` instead of scanning every chunk with
        // `COUNT(*)`. Sort/pagination fields do not narrow the result set, so
        // they are excluded. Computed up front, before the blocks below
        // consume the owned filter fields.
        let has_filters = start_date.is_some()
            || end_date.is_some()
            || filters.project_id.is_some()
            || filters.environment_id.is_some()
            || filters.deployment_id.is_some()
            || filters.session_id.is_some()
            || filters.visitor_id.is_some()
            || filters.method.is_some()
            || filters.host.is_some()
            || filters.path.is_some()
            || filters.path_exact.is_some()
            || filters.client_ip.is_some()
            || filters.exclude_synthetic == Some(true)
            || filters.status_code.is_some()
            || filters.response_time_min.is_some()
            || filters.response_time_max.is_some()
            || filters.routing_status.is_some()
            || filters.request_source.is_some()
            || filters.is_system_request.is_some()
            || filters.user_agent.is_some()
            || filters.browser.is_some()
            || filters.operating_system.is_some()
            || filters.device_type.is_some()
            || filters.is_bot.is_some()
            || filters.exclude_bots == Some(true)
            || filters.bot_name.is_some()
            || filters.ai_provider.is_some()
            || filters.ai_agent.is_some()
            || filters.is_ai_agent.is_some()
            || filters.request_size_min.is_some()
            || filters.request_size_max.is_some()
            || filters.response_size_min.is_some()
            || filters.response_size_max.is_some()
            || filters.cache_status.is_some()
            || filters.container_id.is_some()
            || filters.upstream_host.is_some()
            || filters.has_error.is_some();

        // Project/Environment/Deployment filters
        if let Some(pid) = filters.project_id {
            query = query.filter(proxy_logs::Column::ProjectId.eq(pid));
        }
        if let Some(eid) = filters.environment_id {
            query = query.filter(proxy_logs::Column::EnvironmentId.eq(eid));
        }
        if let Some(did) = filters.deployment_id {
            query = query.filter(proxy_logs::Column::DeploymentId.eq(did));
        }
        if let Some(sid) = filters.session_id {
            query = query.filter(proxy_logs::Column::SessionId.eq(sid));
        }
        if let Some(vid) = filters.visitor_id {
            query = query.filter(proxy_logs::Column::VisitorId.eq(vid));
        }

        // Date range filters
        if let Some(start_date) = start_date {
            query = query.filter(proxy_logs::Column::Timestamp.gte(start_date));
        }
        if let Some(end_date) = end_date {
            query = query.filter(proxy_logs::Column::Timestamp.lt(end_date));
        }

        if filters.exclude_synthetic == Some(true) {
            query = query
                .filter(proxy_logs::Column::RequestSource.ne("temps_monitor"))
                .filter(
                    Condition::any()
                        .add(proxy_logs::Column::UserAgent.is_null())
                        .add(proxy_logs::Column::UserAgent.not_like("Temps-Status-Monitor/%")),
                );
        }

        // Request filters
        if let Some(method) = filters.method {
            query = query.filter(proxy_logs::Column::Method.eq(method));
        }
        if let Some(host) = filters.host {
            query = query.filter(proxy_logs::Column::Host.contains(&host));
        }
        if let Some(path) = filters.path {
            query = query.filter(proxy_logs::Column::Path.contains(&path));
        }
        if let Some(path) = filters.path_exact {
            query = query.filter(proxy_logs::Column::Path.eq(path));
        }
        if let Some(ip) = filters.client_ip {
            query = query.filter(proxy_logs::Column::ClientIp.eq(ip));
        }

        // Response filters
        if let Some(code) = filters.status_code {
            query = query.filter(proxy_logs::Column::StatusCode.eq(code));
        }
        if let Some(min_time) = filters.response_time_min {
            query = query.filter(proxy_logs::Column::ResponseTimeMs.gte(min_time));
        }
        if let Some(max_time) = filters.response_time_max {
            query = query.filter(proxy_logs::Column::ResponseTimeMs.lte(max_time));
        }

        // Routing filters
        if let Some(status) = filters.routing_status {
            query = query.filter(proxy_logs::Column::RoutingStatus.eq(status));
        }
        if let Some(source) = filters.request_source {
            query = query.filter(proxy_logs::Column::RequestSource.eq(source));
        }
        if let Some(is_system) = filters.is_system_request {
            query = query.filter(proxy_logs::Column::IsSystemRequest.eq(is_system));
        }

        // User agent filters
        if let Some(ua) = filters.user_agent {
            query = query.filter(proxy_logs::Column::UserAgent.contains(&ua));
        }
        if let Some(browser) = filters.browser {
            query = query.filter(proxy_logs::Column::Browser.eq(browser));
        }
        if let Some(os) = filters.operating_system {
            query = query.filter(proxy_logs::Column::OperatingSystem.eq(os));
        }
        if let Some(device) = filters.device_type {
            query = query.filter(proxy_logs::Column::DeviceType.eq(device));
        }

        // Bot filters
        if let Some(is_bot) = filters.is_bot {
            query = query.filter(proxy_logs::Column::IsBot.eq(is_bot));
        }
        if filters.exclude_bots == Some(true) {
            // Tri-state exclusion: drop detected bots but keep rows whose
            // is_bot is NULL (older rows without detection metadata).
            query = query.filter(
                proxy_logs::Column::IsBot
                    .eq(false)
                    .or(proxy_logs::Column::IsBot.is_null()),
            );
        }
        if let Some(bot_name) = filters.bot_name {
            query = query.filter(proxy_logs::Column::BotName.contains(&bot_name));
        }

        // AI agent filters use the canonical agent names persisted at ingest
        // time. `bot_name` was set by `ai_agent_detector::detect`, so equality
        // matches are sufficient — no SQL regex needed.
        if let Some(agent) = filters.ai_agent {
            query = query
                .filter(proxy_logs::Column::IsBot.eq(true))
                .filter(proxy_logs::Column::BotName.eq(agent));
        }
        if let Some(provider) = filters.ai_provider {
            let agents_for_provider: Vec<String> = crate::ai_agent_detector::known_agents()
                .iter()
                .filter(|(_, m)| m.provider.eq_ignore_ascii_case(&provider))
                .map(|(_, m)| m.agent.to_string())
                .collect();
            if agents_for_provider.is_empty() {
                // Unknown provider — return no rows rather than the entire table.
                query = query.filter(proxy_logs::Column::Id.eq(-1));
            } else {
                query = query
                    .filter(proxy_logs::Column::IsBot.eq(true))
                    .filter(proxy_logs::Column::BotName.is_in(agents_for_provider));
            }
        }
        if let Some(true) = filters.is_ai_agent {
            let known: Vec<String> = crate::ai_agent_detector::known_agents()
                .iter()
                .map(|(_, m)| m.agent.to_string())
                .collect();
            query = query
                .filter(proxy_logs::Column::IsBot.eq(true))
                .filter(proxy_logs::Column::BotName.is_in(known));
        } else if let Some(false) = filters.is_ai_agent {
            let known: Vec<String> = crate::ai_agent_detector::known_agents()
                .iter()
                .map(|(_, m)| m.agent.to_string())
                .collect();
            // A browser request has no bot name, and `NULL NOT IN (...)` is
            // unknown in SQL, so the NULL branch keeps human traffic.
            query = query.filter(
                Condition::any()
                    .add(proxy_logs::Column::BotName.is_null())
                    .add(proxy_logs::Column::BotName.is_not_in(known)),
            );
        }

        // Size filters
        if let Some(min_req_size) = filters.request_size_min {
            query = query.filter(proxy_logs::Column::RequestSizeBytes.gte(min_req_size));
        }
        if let Some(max_req_size) = filters.request_size_max {
            query = query.filter(proxy_logs::Column::RequestSizeBytes.lte(max_req_size));
        }
        if let Some(min_res_size) = filters.response_size_min {
            query = query.filter(proxy_logs::Column::ResponseSizeBytes.gte(min_res_size));
        }
        if let Some(max_res_size) = filters.response_size_max {
            query = query.filter(proxy_logs::Column::ResponseSizeBytes.lte(max_res_size));
        }

        // Cache filters
        if let Some(cache_status) = filters.cache_status {
            query = query.filter(proxy_logs::Column::CacheStatus.eq(cache_status));
        }

        // Container filters
        if let Some(container_id) = filters.container_id {
            query = query.filter(proxy_logs::Column::ContainerId.eq(container_id));
        }
        if let Some(upstream_host) = filters.upstream_host {
            query = query.filter(proxy_logs::Column::UpstreamHost.contains(&upstream_host));
        }

        // Error filter
        if let Some(has_error) = filters.has_error {
            if has_error {
                query = query.filter(proxy_logs::Column::ErrorMessage.is_not_null());
            } else {
                query = query.filter(proxy_logs::Column::ErrorMessage.is_null());
            }
        }

        // Sorting - support both snake_case and alternative naming
        let sort_col = match filters.sort_by.as_deref() {
            Some("timestamp") | None => proxy_logs::Column::Timestamp,
            Some("response_time") | Some("response_time_ms") => proxy_logs::Column::ResponseTimeMs,
            Some("status_code") => proxy_logs::Column::StatusCode,
            Some("method") => proxy_logs::Column::Method,
            Some("host") => proxy_logs::Column::Host,
            Some("path") => proxy_logs::Column::Path,
            Some("request_size") | Some("request_size_bytes") => {
                proxy_logs::Column::RequestSizeBytes
            }
            Some("response_size") | Some("response_size_bytes") => {
                proxy_logs::Column::ResponseSizeBytes
            }
            Some("client_ip") => proxy_logs::Column::ClientIp,
            Some("routing_status") => proxy_logs::Column::RoutingStatus,
            Some("project_id") => proxy_logs::Column::ProjectId,
            Some("environment_id") => proxy_logs::Column::EnvironmentId,
            Some("deployment_id") => proxy_logs::Column::DeploymentId,
            Some("request_source") => proxy_logs::Column::RequestSource,
            Some("browser") => proxy_logs::Column::Browser,
            Some("operating_system") => proxy_logs::Column::OperatingSystem,
            Some("device_type") => proxy_logs::Column::DeviceType,
            Some("is_bot") => proxy_logs::Column::IsBot,
            Some("is_system_request") => proxy_logs::Column::IsSystemRequest,
            _ => proxy_logs::Column::Timestamp,
        };

        // `id` is the unique tiebreaker. Without it, rows that share the sort
        // value (a status code, a method, a host) come back in an unspecified
        // order, so LIMIT/OFFSET pages overlap or skip rows and "Next page"
        // shows the same rows again.
        query = match filters.sort_order.as_deref() {
            Some("asc") => query
                .order_by_asc(sort_col)
                .order_by_asc(proxy_logs::Column::Id),
            _ => query
                .order_by_desc(sort_col)
                .order_by_desc(proxy_logs::Column::Id),
        };

        (query, has_filters)
    }

    /// Resolve a caller-supplied range into a bounded, capped window.
    ///
    /// Delegates to [`temps_core::time_window`], which owns the contract shared
    /// by every high-volume read endpoint: a default lower bound so omitting a
    /// date never means "scan the retention window", and a maximum span so a
    /// single request cannot ask for a query that takes tens of seconds. See
    /// that module for the measurements behind both numbers.
    ///
    /// `project_scoped` selects which cap applies — pass `true` only when the
    /// caller's OWN filters already narrow to one `project_id`. A query with no
    /// project filter scans every project's rows and must stay on the tighter
    /// unscoped cap no matter what the caller intends to do with the result.
    ///
    /// Returns the window as the `(start, end)` pair the storage layer takes,
    /// so callers stay unchanged apart from the `?`.
    fn resolve_window(
        start_date: Option<UtcDateTime>,
        end_date: Option<UtcDateTime>,
        project_scoped: bool,
    ) -> Result<(Option<UtcDateTime>, Option<UtcDateTime>), ProxyLogServiceError> {
        let max_days = if project_scoped {
            temps_core::time_window::MAX_WINDOW_DAYS_SCOPED
        } else {
            temps_core::time_window::MAX_WINDOW_DAYS
        };
        let window = temps_core::time_window::resolve_with_max(
            start_date,
            end_date,
            chrono::Duration::hours(temps_core::time_window::DEFAULT_LOOKBACK_HOURS),
            chrono::Duration::days(max_days),
        )
        .map_err(|e| ProxyLogServiceError::InvalidFilter(e.to_string()))?;
        Ok((Some(window.start), window.end))
    }

    /// Reject a range wider than the applicable cap (see [`Self::resolve_window`]
    /// for how `project_scoped` is chosen).
    ///
    /// The stats endpoints take a REQUIRED range, so there is nothing to
    /// default — only the width needs enforcing. These are GROUP BY scans
    /// rather than sorted pages, so they are cheaper per row, but an unscoped
    /// one still reads every row in the window and a month-wide request is
    /// seconds of work on a 150M-row table.
    fn enforce_window_span(
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        project_scoped: bool,
    ) -> Result<(), ProxyLogServiceError> {
        Self::resolve_window(Some(start_time), Some(end_time), project_scoped).map(|_| ())
    }

    /// Reject a `bucket_interval` that would emit more than
    /// [`temps_core::time_window::MAX_SERIES_POINTS`] buckets over `[start, end)`.
    ///
    /// Window-width caps alone are not enough: `1 minute` over 7 days is a
    /// legal interval string and a legal window, but ~10k `time_bucket_gapfill`
    /// buckets. The UI already coarsens with window size; this is the API
    /// backstop for a crafted query.
    fn enforce_bucket_count(
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        bucket_interval: &str,
    ) -> Result<(), ProxyLogServiceError> {
        if !Self::is_valid_interval(bucket_interval) {
            return Err(ProxyLogServiceError::InvalidFilter(format!(
                "Invalid bucket interval: {}",
                bucket_interval
            )));
        }
        let step_secs = Self::interval_to_seconds(bucket_interval).ok_or_else(|| {
            ProxyLogServiceError::InvalidFilter(format!(
                "Invalid bucket interval: {}",
                bucket_interval
            ))
        })?;
        let span_secs = (end_time - start_time).num_seconds().max(1);
        let buckets = temps_core::time_window::bucket_count(span_secs, step_secs);
        let max = temps_core::time_window::MAX_SERIES_POINTS;
        if buckets > max {
            let min_step_secs = temps_core::time_window::min_step_secs(span_secs);
            return Err(ProxyLogServiceError::InvalidFilter(format!(
                "bucket_interval '{bucket_interval}' would produce {buckets} buckets over this window, which exceeds the {max}-point maximum. Use an interval of at least {min_step_secs} seconds."
            )));
        }
        Ok(())
    }

    /// Convert a validated `"N unit"` interval into seconds for the bucket-count
    /// cap. Sub-second units collapse to 1-second buckets (same floor as the
    /// ClickHouse path). Months/years are approximated; charts never request them.
    pub(crate) fn interval_to_seconds(interval: &str) -> Option<i64> {
        let parts: Vec<&str> = interval.split_whitespace().collect();
        if parts.len() != 2 {
            return None;
        }
        let n: i64 = parts[0].parse().ok()?;
        let unit_secs: i64 = match parts[1] {
            "microsecond" | "microseconds" | "millisecond" | "milliseconds" | "second"
            | "seconds" => 1,
            "minute" | "minutes" => 60,
            "hour" | "hours" => 3_600,
            "day" | "days" => 86_400,
            "week" | "weeks" => 604_800,
            "month" | "months" => 2_592_000,
            "year" | "years" => 31_536_000,
            _ => return None,
        };
        Some(n.saturating_mul(unit_secs).max(1))
    }

    pub async fn list_with_filters(
        &self,
        start_date: Option<UtcDateTime>,
        end_date: Option<UtcDateTime>,
        filters: crate::handler::proxy_logs::ProxyLogsQuery,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<proxy_logs::Model>, u64), ProxyLogServiceError> {
        // Bound the window before dispatching so BOTH storage backends get the
        // same treatment — the TimescaleDB hypertable needs chunk exclusion for
        // the same reason ClickHouse needs partition pruning.
        let (start_date, end_date) =
            Self::resolve_window(start_date, end_date, filters.project_id.is_some())?;

        if let Some(storage) = &self.storage {
            return storage
                .list_with_filters(start_date, end_date, filters, page, page_size)
                .await;
        }

        let (query, has_filters) = Self::build_list_query(start_date, end_date, filters);

        let paginator = query.paginate(self.db.as_ref(), page_size);
        let (total, _) = temps_database::count_for_pagination(
            self.db.as_ref(),
            "proxy_logs",
            has_filters,
            || async { paginator.num_items().await },
        )
        .await?;
        let items = paginator
            .fetch_page(temps_core::config::page_index(page))
            .await?;

        Ok((items, total))
    }

    /// Newest-first page of proxy logs WITHOUT the pagination total.
    ///
    /// [`Self::list_with_filters`] always computes the total (an exact
    /// `COUNT(*)` over the filtered hypertable range when any predicate
    /// narrows the set; a merge-on-read `count() FINAL` on ClickHouse).
    /// Feed-style callers — the unified Observe stream — render a page and
    /// discard the total, so this path skips the aggregate entirely and does
    /// a single LIMIT'd, index-friendly select.
    pub async fn list_page(
        &self,
        start_date: Option<UtcDateTime>,
        end_date: Option<UtcDateTime>,
        filters: crate::handler::proxy_logs::ProxyLogsQuery,
        limit: u64,
    ) -> Result<Vec<proxy_logs::Model>, ProxyLogServiceError> {
        // Same bounding as list_with_filters — this is the count-free variant
        // the Observe feed uses, not a laxer one. The Observe feed always sets
        // `project_id`, so its requests get the scoped cap here too.
        let (start_date, end_date) =
            Self::resolve_window(start_date, end_date, filters.project_id.is_some())?;

        if let Some(storage) = &self.storage {
            return storage
                .list_page(start_date, end_date, filters, limit)
                .await;
        }
        let (query, _has_filters) = Self::build_list_query(start_date, end_date, filters);
        Ok(query.limit(limit).all(self.db.as_ref()).await?)
    }

    /// Legacy method - kept for backward compatibility
    #[allow(clippy::too_many_arguments)]
    pub async fn list(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        routing_status: Option<String>,
        status_code: Option<i16>,
        request_source: Option<String>,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<(Vec<proxy_logs::Model>, u64), ProxyLogServiceError> {
        let filters = crate::handler::proxy_logs::ProxyLogsQuery {
            project_id,
            environment_id,
            deployment_id: None,
            session_id: None,
            visitor_id: None,
            start_date: None,
            end_date: None,
            method: None,
            host: None,
            path: None,
            path_exact: None,
            client_ip: None,
            exclude_synthetic: None,
            status_code,
            response_time_min: None,
            response_time_max: None,
            routing_status,
            request_source,
            is_system_request: None,
            user_agent: None,
            browser: None,
            operating_system: None,
            device_type: None,
            is_bot: None,
            exclude_bots: None,
            bot_name: None,
            ai_provider: None,
            ai_agent: None,
            is_ai_agent: None,
            request_size_min: None,
            request_size_max: None,
            response_size_min: None,
            response_size_max: None,
            cache_status: None,
            container_id: None,
            upstream_host: None,
            has_error: None,
            page,
            page_size,
            sort_by: None,
            sort_order: None,
        };

        self.list_with_filters(
            None,
            None,
            filters,
            page.unwrap_or(1),
            temps_core::pagination::clamp_page_size(page_size),
        )
        .await
    }

    /// Get a single proxy log by ID.
    ///
    /// `proxy_logs` is a TimescaleDB hypertable partitioned by `timestamp`
    /// (1-day chunks, compressed after 24 hours by default), so a bare
    /// `WHERE id = $1`
    /// cannot exclude any chunk and must decompress every compressed chunk —
    /// observed as multi-second lookups. When the caller knows the row's event
    /// time (the list endpoint returns it), a ±1-day bound reduces the lookup
    /// to the couple of chunks that can contain the row. Without a timestamp,
    /// the recent uncompressed window is probed first and the unbounded scan
    /// only runs as a last resort so bare deep-links keep resolving.
    pub async fn get_by_id(
        &self,
        id: i32,
        timestamp: Option<UtcDateTime>,
    ) -> Result<Option<proxy_logs::Model>, ProxyLogServiceError> {
        if let Some(storage) = &self.storage {
            return storage.get_by_id(id, timestamp).await;
        }

        if let Some(ts) = timestamp {
            let (lo, hi) = day_window(ts);
            let log = proxy_logs::Entity::find()
                .filter(proxy_logs::Column::Id.eq(id))
                .filter(proxy_logs::Column::Timestamp.gte(lo))
                .filter(proxy_logs::Column::Timestamp.lte(hi))
                .one(self.db.as_ref())
                .await?;
            return Ok(log);
        }

        // Compression defaults to chunks older than 24 hours; probing that
        // uncompressed window first keeps the common case (recent log, no
        // timestamp supplied) off the decompression path.
        let recent_cutoff = Utc::now() - chrono::Duration::hours(24);
        let log = proxy_logs::Entity::find()
            .filter(proxy_logs::Column::Id.eq(id))
            .filter(proxy_logs::Column::Timestamp.gte(recent_cutoff))
            .one(self.db.as_ref())
            .await?;
        if log.is_some() {
            return Ok(log);
        }

        let log = proxy_logs::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?;
        Ok(log)
    }

    /// Get proxy logs by request ID (for tracing).
    ///
    /// Same hypertable caveat as [`Self::get_by_id`]: a bare
    /// `WHERE request_id = $1` cannot exclude any chunk. When the caller knows
    /// the row's event time (the list endpoint returns it per row), a ±1-day
    /// bound reduces the lookup to the couple of chunks that can contain the
    /// row; otherwise the recent uncompressed window is probed first and the
    /// unbounded scan only runs as a last resort so bare deep-links keep
    /// resolving.
    pub async fn get_by_request_id(
        &self,
        request_id: &str,
        timestamp: Option<UtcDateTime>,
    ) -> Result<Option<proxy_logs::Model>, ProxyLogServiceError> {
        if let Some(storage) = &self.storage {
            return storage.get_by_request_id(request_id, timestamp).await;
        }

        // request_id has no unique index (a hypertable can't enforce uniqueness
        // without the partitioning column), so on the off chance of a collision
        // pick the newest row — matching the ClickHouse backend's
        // `ORDER BY timestamp DESC LIMIT 1`.
        if let Some(ts) = timestamp {
            let (lo, hi) = day_window(ts);
            let log = proxy_logs::Entity::find()
                .filter(proxy_logs::Column::RequestId.eq(request_id))
                .filter(proxy_logs::Column::Timestamp.gte(lo))
                .filter(proxy_logs::Column::Timestamp.lte(hi))
                .order_by_desc(proxy_logs::Column::Timestamp)
                .one(self.db.as_ref())
                .await?;
            return Ok(log);
        }

        let recent_cutoff = Utc::now() - chrono::Duration::hours(24);
        let log = proxy_logs::Entity::find()
            .filter(proxy_logs::Column::RequestId.eq(request_id))
            .filter(proxy_logs::Column::Timestamp.gte(recent_cutoff))
            .order_by_desc(proxy_logs::Column::Timestamp)
            .one(self.db.as_ref())
            .await?;
        if log.is_some() {
            return Ok(log);
        }

        let log = proxy_logs::Entity::find()
            .filter(proxy_logs::Column::RequestId.eq(request_id))
            .order_by_desc(proxy_logs::Column::Timestamp)
            .one(self.db.as_ref())
            .await?;
        Ok(log)
    }

    /// Get today's request count
    pub async fn get_today_count(
        &self,
        filters: Option<StatsFilters>,
    ) -> Result<i64, ProxyLogServiceError> {
        if let Some(storage) = &self.storage {
            return storage.get_today_count(filters).await;
        }
        let today_start = Utc::now().date_naive().and_time(chrono::NaiveTime::MIN);
        let today_start = chrono::DateTime::<Utc>::from_naive_utc_and_offset(today_start, Utc);

        let mut query = proxy_logs::Entity::find();
        query = query.filter(proxy_logs::Column::Timestamp.gte(today_start));

        // Apply filters
        if let Some(filters) = filters {
            query = Self::apply_stats_filters(query, filters);
        }

        let count = query.count(self.db.as_ref()).await?;
        Ok(count as i64)
    }

    /// Get time-bucketed statistics
    pub async fn get_time_bucket_stats(
        &self,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        bucket_interval: String, // e.g., "1 hour", "1 day", "5 minutes"
        filters: Option<StatsFilters>,
    ) -> Result<Vec<TimeBucketStats>, ProxyLogServiceError> {
        let project_scoped = filters.as_ref().is_some_and(|f| f.project_id.is_some());
        Self::enforce_window_span(start_time, end_time, project_scoped)?;
        Self::enforce_bucket_count(start_time, end_time, &bucket_interval)?;

        if let Some(storage) = &self.storage {
            return storage
                .get_time_bucket_stats(start_time, end_time, bucket_interval, filters)
                .await;
        }
        // Interval already checked by enforce_bucket_count.

        // Serve from the 1-minute continuous aggregate when it can answer
        // this query: every set filter is a grouping column of the aggregate
        // and the interval is a whole multiple of its 1-minute buckets. That
        // reads O(minutes × series) pre-aggregated rows instead of every raw
        // request in the window.
        if Self::cagg_serves_filters(filters.as_ref())
            && Self::is_minute_multiple_interval(&bucket_interval)
            && self.stats_cagg_exists().await
        {
            let mut stats = self
                .get_time_bucket_stats_from_cagg(
                    start_time,
                    end_time,
                    bucket_interval.clone(),
                    filters.clone(),
                )
                .await?;
            self.attach_response_time_percentiles(
                &mut stats,
                start_time,
                end_time,
                &bucket_interval,
                filters.as_ref(),
            )
            .await?;
            return Ok(stats);
        }

        // Build the base WHERE clause for filters
        let mut where_clauses = vec!["timestamp >= $1".to_string(), "timestamp < $2".to_string()];
        let mut param_index = 3;

        if let Some(ref f) = filters {
            Self::build_filter_sql(f, &mut param_index, &mut where_clauses);
        }

        let where_clause = if where_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_clauses.join(" AND "))
        };

        // Pass bucket_interval as a parameterized value to prevent SQL injection
        let bucket_param_index = param_index;

        let sql = format!(
            r#"
            SELECT
                bucket::timestamptz as bucket,
                COALESCE(count, 0) as request_count,
                COALESCE(latency_count, 0)::bigint as latency_count,
                COALESCE(avg_response_time, 0)::float8 as avg_response_time_ms,
                COALESCE(error_count, 0) as error_count,
                COALESCE(total_request_bytes, 0)::bigint as total_request_bytes,
                COALESCE(total_response_bytes, 0)::bigint as total_response_bytes
            FROM (
                SELECT
                    time_bucket_gapfill(${}::interval, timestamp) AS bucket,
                    COUNT(*) as count,
                    COUNT(response_time_ms) as latency_count,
                    AVG(response_time_ms) as avg_response_time,
                    SUM(CASE WHEN status_code >= 400 THEN 1 ELSE 0 END) as error_count,
                    SUM(request_size_bytes) as total_request_bytes,
                    SUM(response_size_bytes) as total_response_bytes
                FROM proxy_logs
                {}
                GROUP BY bucket
            ) sub
            ORDER BY bucket ASC
            "#,
            bucket_param_index, where_clause
        );

        // Execute raw SQL query
        let db_backend = sea_orm::DatabaseBackend::Postgres;

        // Build values vec for parameterized query
        let mut values: Vec<sea_orm::Value> = vec![start_time.into(), end_time.into()];

        // Add filter values
        if let Some(ref f) = filters {
            Self::add_filter_values(&mut values, f);
        }

        // Add bucket_interval as parameterized value
        values.push(bucket_interval.clone().into());

        let stmt = sea_orm::Statement::from_sql_and_values(db_backend, &sql, values);

        let results = self.db.query_all(stmt).await?;

        let mut stats = Self::rows_to_time_bucket_stats(&results, start_time);
        self.attach_response_time_percentiles(
            &mut stats,
            start_time,
            end_time,
            &bucket_interval,
            filters.as_ref(),
        )
        .await?;
        Ok(stats)
    }

    /// [`Self::get_time_bucket_stats`] served from the `proxy_logs_stats_1m`
    /// continuous aggregate. Only called when the filter set is representable
    /// on the aggregate (see [`Self::cagg_serves_filters`]) — under that
    /// precondition [`Self::build_filter_sql`] emits only `project_id` /
    /// `environment_id` / `is_bot` / `project_id IS [NOT] NULL` clauses, all
    /// of which are grouping columns of the aggregate, so the raw-table
    /// filter helpers are reused unchanged.
    async fn get_time_bucket_stats_from_cagg(
        &self,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        bucket_interval: String,
        filters: Option<StatsFilters>,
    ) -> Result<Vec<TimeBucketStats>, ProxyLogServiceError> {
        let mut where_clauses = vec!["bucket >= $1".to_string(), "bucket < $2".to_string()];
        let mut param_index = 3;

        if let Some(ref f) = filters {
            Self::build_filter_sql(f, &mut param_index, &mut where_clauses);
        }

        let where_clause = format!("WHERE {}", where_clauses.join(" AND "));
        let bucket_param_index = param_index;

        // `GROUP BY 1` instead of `GROUP BY bucket`: the aggregate has a real
        // `bucket` column, which Postgres prefers over the gapfill output
        // alias — naming it would silently group at 1-minute resolution
        // regardless of the requested interval.
        let sql = format!(
            r#"
            SELECT
                bucket::timestamptz as bucket,
                COALESCE(count, 0)::bigint as request_count,
                COALESCE(latency_count, 0)::bigint as latency_count,
                COALESCE(avg_response_time, 0)::float8 as avg_response_time_ms,
                COALESCE(error_count, 0)::bigint as error_count,
                COALESCE(total_request_bytes, 0)::bigint as total_request_bytes,
                COALESCE(total_response_bytes, 0)::bigint as total_response_bytes
            FROM (
                SELECT
                    time_bucket_gapfill(${}::interval, bucket) AS bucket,
                    SUM(request_count) as count,
                    SUM(response_time_count) as latency_count,
                    SUM(sum_response_time_ms)::float8
                        / NULLIF(SUM(response_time_count), 0)::float8 as avg_response_time,
                    SUM(error_4xx_plus_count) as error_count,
                    SUM(sum_request_bytes) as total_request_bytes,
                    SUM(sum_response_bytes) as total_response_bytes
                FROM proxy_logs_stats_1m
                {}
                GROUP BY 1
            ) sub
            ORDER BY bucket ASC
            "#,
            bucket_param_index, where_clause
        );

        let mut values: Vec<sea_orm::Value> = vec![start_time.into(), end_time.into()];
        if let Some(ref f) = filters {
            Self::add_filter_values(&mut values, f);
        }
        values.push(bucket_interval.into());

        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            &sql,
            values,
        );
        let results = self.db.query_all(stmt).await?;

        Ok(Self::rows_to_time_bucket_stats(&results, start_time))
    }

    /// Map raw query rows (shared column shape of the raw-table and
    /// aggregate time-bucket queries) into [`TimeBucketStats`].
    fn rows_to_time_bucket_stats(
        results: &[sea_orm::QueryResult],
        fallback_bucket: UtcDateTime,
    ) -> Vec<TimeBucketStats> {
        results
            .iter()
            .map(|row| {
                let bucket: chrono::DateTime<Utc> =
                    row.try_get("", "bucket").unwrap_or(fallback_bucket);
                let request_count: i64 = row.try_get("", "request_count").unwrap_or(0);
                let latency_count: i64 = row.try_get("", "latency_count").unwrap_or(0);
                let avg_response_time_ms: f64 =
                    row.try_get("", "avg_response_time_ms").unwrap_or(0.0);
                let error_count: i64 = row.try_get("", "error_count").unwrap_or(0);
                let total_request_bytes: i64 = row.try_get("", "total_request_bytes").unwrap_or(0);
                let total_response_bytes: i64 =
                    row.try_get("", "total_response_bytes").unwrap_or(0);

                TimeBucketStats {
                    bucket: bucket.to_rfc3339(),
                    request_count,
                    latency_count,
                    avg_response_time_ms,
                    p50_response_time_ms: 0.0,
                    p95_response_time_ms: 0.0,
                    p99_response_time_ms: 0.0,
                    error_count,
                    total_request_bytes,
                    total_response_bytes,
                }
            })
            .collect()
    }

    /// Overlay p50/p95/p99 from the raw `proxy_logs` table onto already-bucketed
    /// count/avg/byte stats.
    ///
    /// Counts come from the continuous aggregate when it can answer (sums roll
    /// up losslessly). Percentiles cannot be reconstructed from those sums, so
    /// this is a second, project-scoped scan of `response_time_ms` — the same
    /// index the dashboard already uses, and only the timing column.
    async fn attach_response_time_percentiles(
        &self,
        stats: &mut [TimeBucketStats],
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        bucket_interval: &str,
        filters: Option<&StatsFilters>,
    ) -> Result<(), ProxyLogServiceError> {
        if stats.is_empty() {
            return Ok(());
        }

        let mut where_clauses = vec!["timestamp >= $1".to_string(), "timestamp < $2".to_string()];
        let mut param_index = 3;
        if let Some(f) = filters {
            Self::build_filter_sql(f, &mut param_index, &mut where_clauses);
        }
        let where_clause = format!("WHERE {}", where_clauses.join(" AND "));
        let bucket_param_index = param_index;

        let sql = format!(
            r#"
            SELECT
                bucket::timestamptz as bucket,
                COALESCE(p50, 0)::float8 as p50_response_time_ms,
                COALESCE(p95, 0)::float8 as p95_response_time_ms,
                COALESCE(p99, 0)::float8 as p99_response_time_ms
            FROM (
                SELECT
                    time_bucket(${}::interval, timestamp) AS bucket,
                    percentile_cont(0.50) WITHIN GROUP (ORDER BY response_time_ms) as p50,
                    percentile_cont(0.95) WITHIN GROUP (ORDER BY response_time_ms) as p95,
                    percentile_cont(0.99) WITHIN GROUP (ORDER BY response_time_ms) as p99
                FROM proxy_logs
                {}
                GROUP BY bucket
            ) sub
            "#,
            bucket_param_index, where_clause
        );

        let mut values: Vec<sea_orm::Value> = vec![start_time.into(), end_time.into()];
        if let Some(f) = filters {
            Self::add_filter_values(&mut values, f);
        }
        values.push(bucket_interval.to_string().into());

        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            &sql,
            values,
        );
        let rows = self.db.query_all(stmt).await?;

        let mut by_epoch: HashMap<i64, (f64, f64, f64)> = HashMap::with_capacity(rows.len());
        for row in rows {
            let bucket: DateTime<Utc> = row.try_get("", "bucket").unwrap_or(start_time);
            let p50: f64 = row.try_get("", "p50_response_time_ms").unwrap_or(0.0);
            let p95: f64 = row.try_get("", "p95_response_time_ms").unwrap_or(0.0);
            let p99: f64 = row.try_get("", "p99_response_time_ms").unwrap_or(0.0);
            by_epoch.insert(bucket.timestamp(), (p50, p95, p99));
        }

        for bucket in stats.iter_mut() {
            let Some(ts) = DateTime::parse_from_rfc3339(&bucket.bucket)
                .ok()
                .map(|d| d.timestamp())
            else {
                continue;
            };
            if let Some((p50, p95, p99)) = by_epoch.get(&ts) {
                bucket.p50_response_time_ms = *p50;
                bucket.p95_response_time_ms = *p95;
                bucket.p99_response_time_ms = *p99;
            }
        }

        Ok(())
    }

    /// Get health summaries for multiple projects in a single query
    pub async fn get_projects_health_summary(
        &self,
        project_ids: &[i32],
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        is_bot: Option<bool>,
    ) -> Result<Vec<ProjectHealthSummary>, ProxyLogServiceError> {
        // The handler validates `project_ids` non-empty (and caps it at 100),
        // so this is always scoped to an explicit project list, never "every
        // project" — the scoped cap applies.
        Self::enforce_window_span(start_time, end_time, !project_ids.is_empty())?;

        if let Some(storage) = &self.storage {
            return storage
                .get_projects_health_summary(project_ids, start_time, end_time, is_bot)
                .await;
        }
        if project_ids.is_empty() {
            return Ok(vec![]);
        }

        // Build placeholders for project IDs ($3, $4, $5, ...)
        let placeholders: Vec<String> = project_ids
            .iter()
            .enumerate()
            .map(|(i, _)| format!("${}", i + 3))
            .collect();
        let placeholders_str = placeholders.join(", ");

        let (bot_clause, bot_value) = match is_bot {
            Some(flag) => (
                format!(" AND is_bot = ${}", project_ids.len() + 3),
                Some(flag),
            ),
            None => (String::new(), None),
        };

        // Prefer the pre-aggregated 1-minute continuous aggregate: it reads
        // O(minutes × projects) rows instead of every raw request in the
        // window, which on high-traffic installs (millions of rows per hour)
        // is the difference between milliseconds and a 20s+ scan. Both
        // queries take the identical parameter list, so only the SQL differs.
        let sql = if self.stats_cagg_exists().await {
            format!(
                r#"
                SELECT
                    project_id,
                    date_trunc('hour', bucket) AS hour,
                    COALESCE(SUM(request_count), 0)::bigint as request_count,
                    COALESCE(SUM(error_5xx_plus_count), 0)::bigint as error_count,
                    COALESCE(SUM(response_time_count), 0)::bigint as latency_count,
                    COALESCE(
                        SUM(sum_response_time_ms)::float8
                            / NULLIF(SUM(response_time_count), 0)::float8,
                        0
                    ) as avg_response_time_ms
                FROM proxy_logs_stats_1m
                WHERE bucket >= $1
                  AND bucket < $2
                  AND is_system_request = FALSE
                  AND project_id IN ({}){}
                GROUP BY project_id, date_trunc('hour', bucket)
                ORDER BY project_id, hour
                "#,
                placeholders_str, bot_clause
            )
        } else {
            format!(
                r#"
                SELECT
                    project_id,
                    date_trunc('hour', timestamp) AS hour,
                    COALESCE(COUNT(*), 0) as request_count,
                    COALESCE(SUM(CASE WHEN status_code >= 500 THEN 1 ELSE 0 END), 0) as error_count,
                    COUNT(response_time_ms) as latency_count,
                    COALESCE(AVG(response_time_ms)::float8, 0) as avg_response_time_ms
                FROM proxy_logs
                WHERE timestamp >= $1
                  AND timestamp < $2
                  AND is_system_request = FALSE
                  AND project_id IN ({}){}
                GROUP BY project_id, date_trunc('hour', timestamp)
                ORDER BY project_id, hour
                "#,
                placeholders_str, bot_clause
            )
        };

        let db_backend = sea_orm::DatabaseBackend::Postgres;
        let mut values: Vec<sea_orm::Value> = vec![start_time.into(), end_time.into()];
        for &id in project_ids {
            values.push(id.into());
        }
        if let Some(flag) = bot_value {
            values.push(flag.into());
        }

        let stmt = sea_orm::Statement::from_sql_and_values(db_backend, &sql, values);
        let results = self.db.query_all(stmt).await?;

        // Build each summary and its hourly request-count series from the same
        // grouped query. This keeps the dashboard batch endpoint at one
        // telemetry query regardless of the number of projects requested.
        let mut summaries: std::collections::HashMap<i32, ProjectHealthSummary> =
            std::collections::HashMap::new();

        for row in results {
            let project_id: i32 = row.try_get("", "project_id").map_err(|error| {
                ProxyLogServiceError::DatabaseError(DbErr::Custom(format!(
                    "Failed to decode project_id in projects health query: {error}"
                )))
            })?;
            let hour: DateTime<Utc> = row.try_get("", "hour").map_err(|error| {
                ProxyLogServiceError::DatabaseError(DbErr::Custom(format!(
                    "Failed to decode hourly bucket for project {project_id}: {error}"
                )))
            })?;
            let request_count: i64 = row.try_get("", "request_count").map_err(|error| {
                ProxyLogServiceError::DatabaseError(DbErr::Custom(format!(
                    "Failed to decode request count for project {project_id}: {error}"
                )))
            })?;
            let error_count: i64 = row.try_get("", "error_count").map_err(|error| {
                ProxyLogServiceError::DatabaseError(DbErr::Custom(format!(
                    "Failed to decode error count for project {project_id}: {error}"
                )))
            })?;
            let latency_count: i64 = row.try_get("", "latency_count").map_err(|error| {
                ProxyLogServiceError::DatabaseError(DbErr::Custom(format!(
                    "Failed to decode latency count for project {project_id}: {error}"
                )))
            })?;
            let bucket_avg_response_time_ms: f64 =
                row.try_get("", "avg_response_time_ms").map_err(|error| {
                    ProxyLogServiceError::DatabaseError(DbErr::Custom(format!(
                        "Failed to decode average response time for project {project_id}: {error}"
                    )))
                })?;

            let summary = summaries
                .entry(project_id)
                .or_insert_with(|| ProjectHealthSummary::empty(project_id));
            summary.total_requests += request_count;
            summary.total_errors += error_count;
            summary.latency_count += latency_count;
            summary.weighted_response_time_ms += bucket_avg_response_time_ms * latency_count as f64;
            summary.hourly_requests.push(ProjectHourlyRequestCount {
                bucket: hour.to_rfc3339(),
                request_count,
            });
        }

        // Include projects with no data as "unknown"
        let result: Vec<ProjectHealthSummary> = project_ids
            .iter()
            .map(|&id| {
                let mut summary = summaries
                    .remove(&id)
                    .unwrap_or_else(|| ProjectHealthSummary::empty(id));
                summary.finish_aggregation(start_time, end_time);
                summary
            })
            .collect();

        Ok(result)
    }

    // Helper methods for filtering
    fn apply_stats_filters(
        mut query: Select<proxy_logs::Entity>,
        filters: StatsFilters,
    ) -> Select<proxy_logs::Entity> {
        if let Some(method) = filters.method {
            query = query.filter(proxy_logs::Column::Method.eq(method));
        }
        if let Some(ip) = filters.client_ip {
            query = query.filter(proxy_logs::Column::ClientIp.eq(ip));
        }
        if let Some(project_id) = filters.project_id {
            query = query.filter(proxy_logs::Column::ProjectId.eq(project_id));
        }
        if let Some(environment_id) = filters.environment_id {
            query = query.filter(proxy_logs::Column::EnvironmentId.eq(environment_id));
        }
        if let Some(deployment_id) = filters.deployment_id {
            query = query.filter(proxy_logs::Column::DeploymentId.eq(deployment_id));
        }
        if let Some(host) = filters.host {
            query = query.filter(proxy_logs::Column::Host.eq(host));
        }
        if let Some(status_code) = filters.status_code {
            query = query.filter(proxy_logs::Column::StatusCode.eq(status_code));
        }
        if let Some(ref class) = filters.status_code_class {
            if let Some((min, max)) = Self::status_class_range(class) {
                query = query.filter(proxy_logs::Column::StatusCode.gte(min));
                query = query.filter(proxy_logs::Column::StatusCode.lt(max));
            }
        }
        if let Some(routing_status) = filters.routing_status {
            query = query.filter(proxy_logs::Column::RoutingStatus.eq(routing_status));
        }
        if let Some(request_source) = filters.request_source {
            query = query.filter(proxy_logs::Column::RequestSource.eq(request_source));
        }
        if let Some(is_bot) = filters.is_bot {
            query = query.filter(proxy_logs::Column::IsBot.eq(is_bot));
        }
        if let Some(device_type) = filters.device_type {
            query = query.filter(proxy_logs::Column::DeviceType.eq(device_type));
        }
        if filters.exclude_synthetic {
            query = query.filter(proxy_logs::Column::RequestSource.ne("temps_monitor"));
            query = query.filter(
                Condition::any()
                    .add(proxy_logs::Column::UserAgent.is_null())
                    .add(proxy_logs::Column::UserAgent.not_like("Temps-Status-Monitor/%")),
            );
        }
        query
    }

    fn build_filter_sql(
        filters: &StatsFilters,
        param_index: &mut i32,
        where_clauses: &mut Vec<String>,
    ) -> String {
        if filters.method.is_some() {
            where_clauses.push(format!("method = ${}", param_index));
            *param_index += 1;
        }
        if filters.client_ip.is_some() {
            where_clauses.push(format!("client_ip = ${}", param_index));
            *param_index += 1;
        }
        if filters.project_id.is_some() {
            where_clauses.push(format!("project_id = ${}", param_index));
            *param_index += 1;
        }
        if filters.environment_id.is_some() {
            where_clauses.push(format!("environment_id = ${}", param_index));
            *param_index += 1;
        }
        if filters.deployment_id.is_some() {
            where_clauses.push(format!("deployment_id = ${}", param_index));
            *param_index += 1;
        }
        if filters.host.is_some() {
            where_clauses.push(format!("host = ${}", param_index));
            *param_index += 1;
        }
        if filters.status_code.is_some() {
            where_clauses.push(format!("status_code = ${}", param_index));
            *param_index += 1;
        }
        if let Some(ref class) = filters.status_code_class {
            if let Some((min, max)) = Self::status_class_range(class) {
                where_clauses.push(format!(
                    "status_code >= ${} AND status_code < ${}",
                    param_index,
                    *param_index + 1
                ));
                *param_index += 2;
                let _ = (min, max); // used via add_filter_values
            }
        }
        if filters.routing_status.is_some() {
            where_clauses.push(format!("routing_status = ${}", param_index));
            *param_index += 1;
        }
        if filters.request_source.is_some() {
            where_clauses.push(format!("request_source = ${}", param_index));
            *param_index += 1;
        }
        if filters.is_bot.is_some() {
            where_clauses.push(format!("is_bot = ${}", param_index));
            *param_index += 1;
        }
        if filters.device_type.is_some() {
            where_clauses.push(format!("device_type = ${}", param_index));
            *param_index += 1;
        }
        if let Some(has_project) = filters.has_project {
            where_clauses.push(if has_project {
                "project_id IS NOT NULL".to_string()
            } else {
                "project_id IS NULL".to_string()
            });
            // no parameterized value — the predicate is fully in SQL
        }
        if filters.exclude_synthetic {
            where_clauses.push("request_source <> 'temps_monitor'".to_string());
            where_clauses
                .push("COALESCE(user_agent, '') NOT LIKE 'Temps-Status-Monitor/%'".to_string());
        }
        String::new()
    }

    fn add_filter_values(values: &mut Vec<sea_orm::Value>, filters: &StatsFilters) {
        if let Some(ref method) = filters.method {
            values.push(method.clone().into());
        }
        if let Some(ref ip) = filters.client_ip {
            values.push(ip.clone().into());
        }
        if let Some(project_id) = filters.project_id {
            values.push(project_id.into());
        }
        if let Some(environment_id) = filters.environment_id {
            values.push(environment_id.into());
        }
        if let Some(deployment_id) = filters.deployment_id {
            values.push(deployment_id.into());
        }
        if let Some(ref host) = filters.host {
            values.push(host.clone().into());
        }
        if let Some(status_code) = filters.status_code {
            values.push(status_code.into());
        }
        if let Some(ref class) = filters.status_code_class {
            if let Some((min, max)) = Self::status_class_range(class) {
                values.push(min.into());
                values.push(max.into());
            }
        }
        if let Some(ref routing_status) = filters.routing_status {
            values.push(routing_status.clone().into());
        }
        if let Some(ref request_source) = filters.request_source {
            values.push(request_source.clone().into());
        }
        if let Some(is_bot) = filters.is_bot {
            values.push(is_bot.into());
        }
        if let Some(ref device_type) = filters.device_type {
            values.push(device_type.clone().into());
        }
    }

    pub(crate) fn is_valid_interval(interval: &str) -> bool {
        // Valid PostgreSQL interval formats
        let valid_units = [
            "microseconds",
            "milliseconds",
            "seconds",
            "minutes",
            "hours",
            "days",
            "weeks",
            "months",
            "years",
            "microsecond",
            "millisecond",
            "second",
            "minute",
            "hour",
            "day",
            "week",
            "month",
            "year",
        ];

        // Split interval into parts (e.g., "1 hour" -> ["1", "hour"])
        let parts: Vec<&str> = interval.split_whitespace().collect();
        if parts.len() != 2 {
            return false;
        }

        // Verify first part is a number
        if parts[0].parse::<u32>().is_err() {
            return false;
        }

        // Verify second part is a valid unit
        valid_units.contains(&parts[1])
    }

    /// True when the `proxy_logs_stats_1m` continuous aggregate exists.
    ///
    /// Checked per call (one cheap catalog lookup, dwarfed by the stats query
    /// it guards) so behaviour is correct both before the creating migration
    /// has run and immediately after, without process-lifetime caching. On
    /// lookup failure the caller falls back to the raw-table path.
    async fn stats_cagg_exists(&self) -> bool {
        let stmt = sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('proxy_logs_stats_1m') IS NOT NULL as cagg_exists".to_string(),
        );
        match self.db.query_one(stmt).await {
            Ok(Some(row)) => row.try_get::<bool>("", "cagg_exists").unwrap_or(false),
            Ok(None) => false,
            Err(e) => {
                tracing::debug!(
                    "proxy_logs_stats_1m existence check failed ({e}); using raw proxy_logs path"
                );
                false
            }
        }
    }

    /// True when every set filter dimension is a grouping column of
    /// `proxy_logs_stats_1m` (`project_id`, `environment_id`, `is_bot`,
    /// `is_system_request`, `has_project`). Any other filter forces the
    /// raw-table path.
    fn cagg_serves_filters(filters: Option<&StatsFilters>) -> bool {
        let Some(f) = filters else { return true };
        f.method.is_none()
            && f.client_ip.is_none()
            && f.deployment_id.is_none()
            && f.host.is_none()
            && f.status_code.is_none()
            && f.status_code_class.is_none()
            && f.routing_status.is_none()
            && f.request_source.is_none()
            && f.device_type.is_none()
            && !f.exclude_synthetic
    }

    /// True for intervals that are whole multiples of the aggregate's
    /// 1-minute buckets ("5 minutes", "1 hour", …). Calendar units (month,
    /// year) qualify too: minute-truncated buckets never straddle a calendar
    /// boundary. Sub-minute units ("30 seconds") do not align and take the
    /// raw-table path. Assumes [`Self::is_valid_interval`] already passed.
    fn is_minute_multiple_interval(interval: &str) -> bool {
        let parts: Vec<&str> = interval.split_whitespace().collect();
        let Some(unit) = parts.get(1) else {
            return false;
        };
        matches!(
            *unit,
            "minute"
                | "minutes"
                | "hour"
                | "hours"
                | "day"
                | "days"
                | "week"
                | "weeks"
                | "month"
                | "months"
                | "year"
                | "years"
        )
    }

    /// Aggregate AI-agent traffic for a project over a time window.
    ///
    /// `bot_name` is the canonical agent name written at ingest time by
    /// [`crate::ai_agent_detector::detect`], so this is a cheap `GROUP BY`
    /// scoped to rows the detector already classified. Each row is mapped back
    /// to its provider in Rust so the response carries the logo-ready
    /// `(provider, agent, count)` triple the UI needs.
    pub async fn get_ai_agent_breakdown(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        path: Option<String>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        limit: u64,
    ) -> Result<Vec<AiAgentBreakdownRow>, ProxyLogServiceError> {
        Self::enforce_window_span(start_time, end_time, project_id.is_some())?;

        if let Some(storage) = &self.storage {
            return storage
                .get_ai_agent_breakdown(
                    project_id,
                    environment_id,
                    path,
                    start_time,
                    end_time,
                    limit,
                )
                .await;
        }
        let known: Vec<&str> = crate::ai_agent_detector::known_agents()
            .iter()
            .map(|(_, m)| m.agent)
            .collect();

        if known.is_empty() {
            return Ok(vec![]);
        }

        // Pre-filter with `is_bot = true AND bot_name IN (...)` so the planner
        // can use the existing (timestamp DESC) index on the hypertable instead
        // of scanning everything.
        let mut where_clauses: Vec<String> = vec![
            "timestamp >= $1".to_string(),
            "timestamp < $2".to_string(),
            "is_bot = true".to_string(),
            "bot_name IS NOT NULL".to_string(),
        ];
        let mut values: Vec<sea_orm::Value> = vec![start_time.into(), end_time.into()];
        let mut next_idx = 3i32;

        if let Some(pid) = project_id {
            where_clauses.push(format!("project_id = ${}", next_idx));
            values.push(pid.into());
            next_idx += 1;
        }
        if let Some(eid) = environment_id {
            where_clauses.push(format!("environment_id = ${}", next_idx));
            values.push(eid.into());
            next_idx += 1;
        }
        // Exact-path filter so the UI can drill a single page row down into the
        // per-agent counts that crawled THAT page.
        if let Some(ref p) = path {
            where_clauses.push(format!("path = ${}", next_idx));
            values.push(p.clone().into());
            next_idx += 1;
        }

        // Bind known agent names as an `ANY($N::text[])` so the SQL is stable
        // even as we grow the taxonomy. The list comes from
        // `ai_agent_detector::known_agents`, so it cannot contain anything
        // user-supplied.
        where_clauses.push(format!("bot_name = ANY(${}::text[])", next_idx));
        let agents_owned: Vec<String> = known.iter().map(|s| (*s).to_owned()).collect();
        values.push(agents_owned.into());

        let sql = format!(
            r#"
            SELECT bot_name,
                   COUNT(*)::bigint AS request_count,
                   COUNT(DISTINCT client_ip)::bigint AS unique_ips,
                   MAX(timestamp)::timestamptz AS last_seen
            FROM proxy_logs
            WHERE {where}
            GROUP BY bot_name
            ORDER BY request_count DESC
            LIMIT {limit}
            "#,
            where = where_clauses.join(" AND "),
            limit = std::cmp::min(limit, 100),
        );

        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            &sql,
            values,
        );
        let results = self.db.query_all(stmt).await?;

        // Map agent name -> (provider, purpose) once so we don't walk the
        // taxonomy for every row.
        let agent_index: std::collections::HashMap<
            &'static str,
            &'static crate::ai_agent_detector::AiAgentMatch,
        > = crate::ai_agent_detector::known_agents()
            .iter()
            .map(|(_, m)| (m.agent, m))
            .collect();

        let rows = results
            .into_iter()
            .filter_map(|row| {
                let agent: String = row.try_get("", "bot_name").ok()?;
                let meta = agent_index.get(agent.as_str())?;
                Some(AiAgentBreakdownRow {
                    provider: meta.provider.to_string(),
                    agent: meta.agent.to_string(),
                    purpose: meta.purpose.as_str().to_string(),
                    request_count: row.try_get("", "request_count").unwrap_or(0),
                    unique_ips: row.try_get("", "unique_ips").unwrap_or(0),
                    last_seen: row
                        .try_get::<chrono::DateTime<Utc>>("", "last_seen")
                        .ok()
                        .map(|d| d.to_rfc3339()),
                })
            })
            .collect();

        Ok(rows)
    }

    /// Aggregate which pages AI agents crawled most over a time window.
    ///
    /// Same pre-filter as [`Self::get_ai_agent_breakdown`] (`is_bot = true AND
    /// bot_name IN (known)`), but grouped by `path`. Each row carries the total
    /// request count, the number of *distinct* AI agents that hit the page, and
    /// the last time any agent touched it — so the UI can answer "what content
    /// are the bots most interested in, and how broadly?".
    pub async fn get_ai_page_breakdown(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        path: Option<String>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        limit: u64,
    ) -> Result<Vec<AiPageBreakdownRow>, ProxyLogServiceError> {
        Self::enforce_window_span(start_time, end_time, project_id.is_some())?;

        if let Some(storage) = &self.storage {
            return storage
                .get_ai_page_breakdown(
                    project_id,
                    environment_id,
                    path,
                    start_time,
                    end_time,
                    limit,
                )
                .await;
        }
        let known: Vec<&str> = crate::ai_agent_detector::known_agents()
            .iter()
            .map(|(_, m)| m.agent)
            .collect();

        if known.is_empty() {
            return Ok(vec![]);
        }

        let mut where_clauses: Vec<String> = vec![
            "timestamp >= $1".to_string(),
            "timestamp < $2".to_string(),
            "is_bot = true".to_string(),
            "bot_name IS NOT NULL".to_string(),
        ];
        let mut values: Vec<sea_orm::Value> = vec![start_time.into(), end_time.into()];
        let mut next_idx = 3i32;

        if let Some(pid) = project_id {
            where_clauses.push(format!("project_id = ${}", next_idx));
            values.push(pid.into());
            next_idx += 1;
        }
        if let Some(eid) = environment_id {
            where_clauses.push(format!("environment_id = ${}", next_idx));
            values.push(eid.into());
            next_idx += 1;
        }
        // Exact-path filter so callers can ask "how many AI agents hit THIS
        // page?" and get a single precise row regardless of `limit`.
        if let Some(ref p) = path {
            where_clauses.push(format!("path = ${}", next_idx));
            values.push(p.clone().into());
            next_idx += 1;
        }

        where_clauses.push(format!("bot_name = ANY(${}::text[])", next_idx));
        let agents_owned: Vec<String> = known.iter().map(|s| (*s).to_owned()).collect();
        values.push(agents_owned.into());

        let sql = format!(
            r#"
            SELECT path,
                   COUNT(*)::bigint AS request_count,
                   COUNT(DISTINCT bot_name)::bigint AS agent_count,
                   MAX(timestamp)::timestamptz AS last_seen
            FROM proxy_logs
            WHERE {where}
            GROUP BY path
            ORDER BY request_count DESC
            LIMIT {limit}
            "#,
            where = where_clauses.join(" AND "),
            limit = std::cmp::min(limit, 100),
        );

        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            &sql,
            values,
        );
        let results = self.db.query_all(stmt).await?;

        let rows = results
            .into_iter()
            .map(|row| AiPageBreakdownRow {
                path: row.try_get("", "path").unwrap_or_default(),
                request_count: row.try_get("", "request_count").unwrap_or(0),
                agent_count: row.try_get("", "agent_count").unwrap_or(0),
                last_seen: row
                    .try_get::<chrono::DateTime<Utc>>("", "last_seen")
                    .ok()
                    .map(|d| d.to_rfc3339()),
            })
            .collect();

        Ok(rows)
    }

    /// Pages breakdown for a *single* AI agent over a time window.
    ///
    /// Groups `proxy_logs` by `path` but pre-filters to one canonical
    /// `bot_name` (e.g. `"ChatGPT-User"`), so the caller can answer "which
    /// pages did ChatGPT users visit, and how many times?". The agent name is
    /// validated against `ai_agent_detector::known_agents` so unknown strings
    /// return an empty result rather than a table scan.
    pub async fn get_ai_agent_pages(
        &self,
        agent: &str,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        limit: u64,
    ) -> Result<Vec<AiAgentPageRow>, ProxyLogServiceError> {
        Self::enforce_window_span(start_time, end_time, project_id.is_some())?;

        let known = crate::ai_agent_detector::known_agents();
        if !known.iter().any(|(_, m)| m.agent == agent) {
            return Ok(vec![]);
        }

        let mut where_clauses: Vec<String> = vec![
            "timestamp >= $1".to_string(),
            "timestamp < $2".to_string(),
            "is_bot = true".to_string(),
            "bot_name = $3".to_string(),
        ];
        let mut values: Vec<sea_orm::Value> =
            vec![start_time.into(), end_time.into(), agent.to_owned().into()];
        let mut next_idx = 4i32;

        if let Some(pid) = project_id {
            where_clauses.push(format!("project_id = ${}", next_idx));
            values.push(pid.into());
            next_idx += 1;
        }
        if let Some(eid) = environment_id {
            where_clauses.push(format!("environment_id = ${}", next_idx));
            values.push(eid.into());
            next_idx += 1;
        }
        let _ = next_idx;

        let sql = format!(
            r#"
            SELECT path,
                   COUNT(*)::bigint AS request_count,
                   COUNT(DISTINCT client_ip)::bigint AS unique_ips,
                   MAX(timestamp)::timestamptz AS last_seen
            FROM proxy_logs
            WHERE {where}
            GROUP BY path
            ORDER BY request_count DESC
            LIMIT {limit}
            "#,
            where = where_clauses.join(" AND "),
            limit = std::cmp::min(limit, 100),
        );

        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            &sql,
            values,
        );
        let results = self.db.query_all(stmt).await?;

        let rows = results
            .into_iter()
            .map(|row| AiAgentPageRow {
                path: row.try_get("", "path").unwrap_or_default(),
                request_count: row.try_get("", "request_count").unwrap_or(0),
                unique_ips: row.try_get("", "unique_ips").unwrap_or(0),
                last_seen: row
                    .try_get::<chrono::DateTime<Utc>>("", "last_seen")
                    .ok()
                    .map(|d| d.to_rfc3339()),
            })
            .collect();

        Ok(rows)
    }

    /// Time-bucketed AI-agent request counts, split by provider or by agent.
    ///
    /// Same pre-filter as [`Self::get_ai_agent_breakdown`] (`is_bot = true AND
    /// bot_name IN (known)`) so the planner uses the `(timestamp DESC)` index,
    /// but the result is grouped by `time_bucket(interval, timestamp)` and the
    /// raw `bot_name`. The caller passes the bucket interval (validated against
    /// the same allowlist as [`Self::get_time_bucket_stats`]) and chooses the
    /// grouping dimension via `group_by` (`"provider"` or `"agent"`); provider
    /// roll-up is done in Rust off the agent taxonomy so the SQL stays a single
    /// stable shape. Each row is `(bucket, key, count)` — the UI pivots these
    /// into one stacked series per key, mirroring the traffic time-series chart.
    pub async fn get_ai_agent_timeline(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        bucket_interval: String,
        group_by: AiTimelineGroupBy,
    ) -> Result<Vec<AiAgentTimelineRow>, ProxyLogServiceError> {
        Self::enforce_window_span(start_time, end_time, project_id.is_some())?;
        Self::enforce_bucket_count(start_time, end_time, &bucket_interval)?;

        if let Some(storage) = &self.storage {
            return storage
                .get_ai_agent_timeline(
                    project_id,
                    environment_id,
                    start_time,
                    end_time,
                    bucket_interval,
                    group_by,
                )
                .await;
        }

        let known: Vec<&str> = crate::ai_agent_detector::known_agents()
            .iter()
            .map(|(_, m)| m.agent)
            .collect();

        if known.is_empty() {
            return Ok(vec![]);
        }

        let mut where_clauses: Vec<String> = vec![
            "timestamp >= $1".to_string(),
            "timestamp < $2".to_string(),
            "is_bot = true".to_string(),
            "bot_name IS NOT NULL".to_string(),
        ];
        let mut values: Vec<sea_orm::Value> = vec![start_time.into(), end_time.into()];
        let mut next_idx = 3i32;

        if let Some(pid) = project_id {
            where_clauses.push(format!("project_id = ${}", next_idx));
            values.push(pid.into());
            next_idx += 1;
        }
        if let Some(eid) = environment_id {
            where_clauses.push(format!("environment_id = ${}", next_idx));
            values.push(eid.into());
            next_idx += 1;
        }

        let agents_param_idx = next_idx;
        where_clauses.push(format!("bot_name = ANY(${}::text[])", agents_param_idx));
        let agents_owned: Vec<String> = known.iter().map(|s| (*s).to_owned()).collect();
        values.push(agents_owned.into());
        next_idx += 1;

        // The bucket interval is bound next, then the window bounds.
        // We build the full bucket spine with `generate_series` and LEFT JOIN
        // the real per-agent counts onto it (the same approach the analytics
        // hourly-visits query uses). We deliberately do NOT use
        // `time_bucket_gapfill` here: it fails to fill gaps when the data spans
        // only a single bucket, which is exactly the edge case we hit. The
        // `generate_series` spine guarantees EVERY bucket in the window is
        // present regardless. The spine yields one row per
        // (bucket, agent-with-data); empty buckets appear once with a NULL agent
        // and zero count, which the frontend uses purely to keep the x-axis
        // continuous. Payload stays lean: it's (buckets-with-data × agents) +
        // (empty buckets × 1), not buckets × all known agents.
        let bucket_param_idx = next_idx;
        values.push(bucket_interval.into());
        next_idx += 1;
        let gap_start_idx = next_idx;
        values.push(start_time.into());
        next_idx += 1;
        let gap_end_idx = next_idx;
        values.push(end_time.into());

        let sql = format!(
            r#"
            WITH spine AS (
                SELECT generate_series(
                    time_bucket(${bucket}::interval, ${gstart}::timestamptz),
                    time_bucket(${bucket}::interval, ${gend}::timestamptz),
                    ${bucket}::interval
                ) AS bucket
            ),
            data AS (
                SELECT
                    time_bucket(${bucket}::interval, timestamp) AS bucket,
                    bot_name AS agent,
                    COUNT(*)::bigint AS request_count
                FROM proxy_logs
                WHERE {where}
                GROUP BY bucket, bot_name
            )
            SELECT
                s.bucket AS bucket,
                d.agent AS agent,
                COALESCE(d.request_count, 0)::bigint AS request_count
            FROM spine s
            LEFT JOIN data d ON d.bucket = s.bucket
            ORDER BY s.bucket ASC
            "#,
            bucket = bucket_param_idx,
            gstart = gap_start_idx,
            gend = gap_end_idx,
            where = where_clauses.join(" AND "),
        );

        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            &sql,
            values,
        );
        let results = self.db.query_all(stmt).await?;

        // Map agent -> provider once so provider roll-up doesn't re-walk the
        // taxonomy per row.
        let agent_index: std::collections::HashMap<
            &'static str,
            &'static crate::ai_agent_detector::AiAgentMatch,
        > = crate::ai_agent_detector::known_agents()
            .iter()
            .map(|(_, m)| (m.agent, m))
            .collect();

        // Aggregate into (bucket, key) buckets. When grouping by provider we sum
        // every agent that maps to the same provider within a bucket. We also
        // record every spine bucket — including the LEFT-JOIN empty ones whose
        // agent is NULL — so the result carries the full x-axis and the chart
        // doesn't collapse gaps.
        let mut acc: std::collections::HashMap<(String, String), i64> =
            std::collections::HashMap::new();
        let mut all_buckets: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for row in results {
            let bucket: chrono::DateTime<Utc> = match row.try_get("", "bucket") {
                Ok(b) => b,
                Err(_) => continue,
            };
            let bucket_iso = bucket.to_rfc3339();
            all_buckets.insert(bucket_iso.clone());

            // Empty spine buckets have a NULL agent — they contribute to the
            // x-axis but carry no series count.
            let agent: String = match row.try_get::<Option<String>>("", "agent") {
                Ok(Some(a)) => a,
                _ => continue,
            };
            let count: i64 = row.try_get("", "request_count").unwrap_or(0);

            let key = match group_by {
                AiTimelineGroupBy::Agent => agent.clone(),
                AiTimelineGroupBy::Provider => agent_index
                    .get(agent.as_str())
                    .map(|m| m.provider.to_string())
                    .unwrap_or_else(|| agent.clone()),
            };

            *acc.entry((bucket_iso, key)).or_insert(0) += count;
        }

        let mut rows: Vec<AiAgentTimelineRow> = acc
            .into_iter()
            .map(|((bucket, key), count)| AiAgentTimelineRow {
                bucket,
                key,
                request_count: count,
            })
            .collect();

        // Emit a zero-count marker for every bucket that had no AI traffic so the
        // frontend sees the complete time axis. `key` is empty for these; the UI
        // treats an empty key purely as an x-axis placeholder.
        let buckets_with_data: std::collections::HashSet<&str> =
            rows.iter().map(|r| r.bucket.as_str()).collect();
        let empty_markers: Vec<AiAgentTimelineRow> = all_buckets
            .iter()
            .filter(|b| !buckets_with_data.contains(b.as_str()))
            .map(|b| AiAgentTimelineRow {
                bucket: b.clone(),
                key: String::new(),
                request_count: 0,
            })
            .collect();
        rows.extend(empty_markers);

        // Stable ordering: bucket ASC, then key, so the frontend pivot is
        // deterministic and series colours stay put across refreshes.
        rows.sort_by(|a, b| a.bucket.cmp(&b.bucket).then_with(|| a.key.cmp(&b.key)));

        Ok(rows)
    }

    /// HTTP status-class breakdown for AI-agent traffic.
    ///
    /// Same pre-filter as the AI agent breakdown (`is_bot = true AND bot_name IN
    /// (known)`), grouped by status class (`1xx`, `2xx`, `3xx`, `4xx`, `5xx`, `other`).
    /// Surfaces whether crawlers are getting served (`2xx`) or hitting broken /
    /// blocked pages (`4xx`/`5xx`) — a content-health signal the request tables
    /// don't make obvious.
    pub async fn get_ai_status_breakdown(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
    ) -> Result<Vec<AiStatusBreakdownRow>, ProxyLogServiceError> {
        Self::enforce_window_span(start_time, end_time, project_id.is_some())?;

        if let Some(storage) = &self.storage {
            return storage
                .get_ai_status_breakdown(project_id, environment_id, start_time, end_time)
                .await;
        }
        let known: Vec<&str> = crate::ai_agent_detector::known_agents()
            .iter()
            .map(|(_, m)| m.agent)
            .collect();

        if known.is_empty() {
            return Ok(vec![]);
        }

        let mut where_clauses: Vec<String> = vec![
            "timestamp >= $1".to_string(),
            "timestamp < $2".to_string(),
            "is_bot = true".to_string(),
            "bot_name IS NOT NULL".to_string(),
        ];
        let mut values: Vec<sea_orm::Value> = vec![start_time.into(), end_time.into()];
        let mut next_idx = 3i32;

        if let Some(pid) = project_id {
            where_clauses.push(format!("project_id = ${}", next_idx));
            values.push(pid.into());
            next_idx += 1;
        }
        if let Some(eid) = environment_id {
            where_clauses.push(format!("environment_id = ${}", next_idx));
            values.push(eid.into());
            next_idx += 1;
        }

        where_clauses.push(format!("bot_name = ANY(${}::text[])", next_idx));
        let agents_owned: Vec<String> = known.iter().map(|s| (*s).to_owned()).collect();
        values.push(agents_owned.into());

        // Bucket the raw status into a class label in SQL so the result is a
        // small fixed set of rows regardless of how many distinct codes appear.
        let sql = format!(
            r#"
            SELECT
                CASE
                    WHEN status_code >= 100 AND status_code < 200 THEN '1xx'
                    WHEN status_code >= 200 AND status_code < 300 THEN '2xx'
                    WHEN status_code >= 300 AND status_code < 400 THEN '3xx'
                    WHEN status_code >= 400 AND status_code < 500 THEN '4xx'
                    WHEN status_code >= 500 AND status_code < 600 THEN '5xx'
                    ELSE 'other'
                END AS status_class,
                COUNT(*)::bigint AS request_count
            FROM proxy_logs
            WHERE {where}
            GROUP BY status_class
            ORDER BY request_count DESC
            "#,
            where = where_clauses.join(" AND "),
        );

        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            &sql,
            values,
        );
        let results = self.db.query_all(stmt).await?;

        let rows = results
            .into_iter()
            .map(|row| AiStatusBreakdownRow {
                status_class: row.try_get("", "status_class").unwrap_or_default(),
                request_count: row.try_get("", "request_count").unwrap_or(0),
            })
            .collect();

        Ok(rows)
    }

    /// Convert a status code class like "2xx", "3xx", "4xx", "5xx" to a (min, max) range.
    /// Returns None if the class is not recognized.
    fn status_class_range(class: &str) -> Option<(i16, i16)> {
        match class {
            "1xx" => Some((100, 200)),
            "2xx" => Some((200, 300)),
            "3xx" => Some((300, 400)),
            "4xx" => Some((400, 500)),
            "5xx" => Some((500, 600)),
            _ => None,
        }
    }
}

/// Keep what kind of failure it was, so a busy backend reads as "retry" (429)
/// and a too-large query as "ask for less" (400) instead of every failure
/// becoming the same opaque 500.
fn analytics_storage_error(
    operation: &'static str,
    error: ProxyLogServiceError,
) -> temps_analytics::types::analytics::AnalyticsError {
    use temps_analytics::types::analytics::AnalyticsError;
    match error {
        ProxyLogServiceError::TrafficAggregationRateLimited { reason } => {
            AnalyticsError::TrafficBusy { operation, reason }
        }
        ProxyLogServiceError::TrafficAggregationTimeout { timeout_seconds } => {
            AnalyticsError::TrafficTimeout {
                operation,
                timeout_seconds,
            }
        }
        error @ (ProxyLogServiceError::InvalidFilter(_)
        | ProxyLogServiceError::TrafficAggregationTooManyGroups { .. }) => {
            AnalyticsError::TrafficInvalidQuery {
                operation,
                detail: error.to_string(),
            }
        }
        error @ (ProxyLogServiceError::DatabaseError(_)
        | ProxyLogServiceError::ClickHouse { .. }) => AnalyticsError::TrafficStorage {
            operation,
            detail: error.to_string(),
        },
    }
}

/// Wait up to `wait` for one of the server's aggregation slots.
///
/// A page opening several API traffic views starts that many aggregations at
/// once; refusing the moment all slots are taken turned an ordinary page load
/// into failures. Waiting briefly is bounded backpressure: the queue cannot
/// outlive `wait`, and each running aggregation is itself bounded by
/// [`TRAFFIC_AGGREGATION_TIMEOUT`].
async fn acquire_aggregate_slot(
    slots: &tokio::sync::Semaphore,
    wait: Duration,
) -> Result<tokio::sync::SemaphorePermit<'_>, ProxyLogServiceError> {
    let busy = || ProxyLogServiceError::TrafficAggregationRateLimited {
        reason: "server aggregation capacity exhausted",
    };
    match tokio::time::timeout(wait, slots.acquire()).await {
        Ok(Ok(permit)) => Ok(permit),
        // A closed semaphore never happens (it lives as long as the service),
        // and reads as busy if it ever did.
        Ok(Err(_)) | Err(_) => Err(busy()),
    }
}

async fn aggregate_traffic_offset(
    service: &ProxyLogService,
    project_id: i32,
    mut request: TrafficAggregationRequest,
    limit: u64,
    offset: u64,
) -> Result<TrafficAggregationResponse, ProxyLogServiceError> {
    const STORAGE_PAGE_SIZE: u64 = MAX_TRAFFIC_PAGE_SIZE;
    request.page_size = STORAGE_PAGE_SIZE;
    request.page = offset / STORAGE_PAGE_SIZE + 1;

    let first = service
        .aggregate_traffic(project_id, request.clone())
        .await?;
    let total_groups = first.total_groups;
    let total_pages = total_groups.div_ceil(limit);
    let mut rows = first
        .rows
        .into_iter()
        .skip((offset % STORAGE_PAGE_SIZE) as usize)
        .take(limit as usize)
        .collect::<Vec<_>>();

    if rows.len() < limit as usize && request.page < first.total_pages {
        request.page += 1;
        let remaining = limit as usize - rows.len();
        let next = service
            .aggregate_traffic(project_id, request.clone())
            .await?;
        rows.extend(next.rows.into_iter().take(remaining));
    }

    Ok(TrafficAggregationResponse {
        rows,
        total_groups,
        page: offset / limit + 1,
        page_size: limit,
        total_pages,
        dimensions: request.dimensions,
        metrics: request.metrics,
        synthetic_excluded: !request.include_synthetic,
    })
}

#[async_trait::async_trait]
impl temps_analytics::api_traffic::ApiTrafficDataSource for ProxyLogService {
    async fn get_timeseries(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        bucket_interval: String,
    ) -> Result<
        temps_analytics::types::api_traffic::ApiTimeseriesResponse,
        temps_analytics::types::analytics::AnalyticsError,
    > {
        use temps_analytics::types::api_traffic::{ApiTimeseriesPoint, ApiTimeseriesResponse};

        let stats_filters = StatsFilters {
            project_id: Some(project_id),
            environment_id,
            exclude_synthetic: true,
            ..Default::default()
        };
        let rollup_request = TrafficAggregationRequest {
            start_time: start_date,
            end_time: end_date,
            environment_id,
            dimensions: Vec::new(),
            metrics: vec![
                crate::traffic_aggregation::TrafficMetric::Requests,
                crate::traffic_aggregation::TrafficMetric::Errors,
                crate::traffic_aggregation::TrafficMetric::ErrorRate,
                crate::traffic_aggregation::TrafficMetric::LatencyAvg,
            ],
            filters: Vec::new(),
            order_by: Vec::new(),
            include_synthetic: false,
            page: 1,
            page_size: 1,
        };
        let (buckets, rollup) = tokio::try_join!(
            self.get_time_bucket_stats(
                start_date,
                end_date,
                bucket_interval.clone(),
                Some(stats_filters),
            ),
            self.aggregate_traffic(project_id, rollup_request),
        )
        .map_err(|error| analytics_storage_error("timeseries query", error))?;

        let points = buckets
            .into_iter()
            .map(|bucket| {
                let timestamp = DateTime::parse_from_rfc3339(&bucket.bucket)
                    .map(|value| value.with_timezone(&Utc))
                    .map_err(|error| {
                        temps_analytics::types::analytics::AnalyticsError::Other(format!(
                            "API traffic backend returned invalid bucket timestamp '{}': {error}",
                            bucket.bucket
                        ))
                    })?;
                let error_rate = if bucket.request_count > 0 {
                    bucket.error_count as f64 / bucket.request_count as f64
                } else {
                    0.0
                };
                Ok(ApiTimeseriesPoint {
                    timestamp,
                    request_count: bucket.request_count,
                    error_count: bucket.error_count,
                    error_rate,
                    avg_latency_ms: (bucket.latency_count > 0)
                        .then_some(bucket.avg_response_time_ms),
                    p95_latency_ms: (bucket.latency_count > 0)
                        .then_some(bucket.p95_response_time_ms),
                    p99_latency_ms: (bucket.latency_count > 0)
                        .then_some(bucket.p99_response_time_ms),
                })
            })
            .collect::<Result<Vec<_>, temps_analytics::types::analytics::AnalyticsError>>()?;
        let metrics = rollup.rows.first().map(|row| &row.metrics);
        let total_requests = metrics.and_then(|value| value.requests).unwrap_or(0);
        let total_errors = metrics.and_then(|value| value.errors).unwrap_or(0);

        Ok(ApiTimeseriesResponse {
            points,
            total_requests,
            total_errors,
            overall_error_rate: metrics.and_then(|value| value.error_rate).unwrap_or(0.0),
            overall_avg_latency_ms: metrics.and_then(|value| value.latency_avg_ms),
            bucket_interval,
        })
    }

    async fn get_top_routes(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        limit: i64,
        offset: i64,
    ) -> Result<
        temps_analytics::types::api_traffic::ApiRoutesResponse,
        temps_analytics::types::analytics::AnalyticsError,
    > {
        use crate::traffic_aggregation::{
            TrafficDimension, TrafficMetric, TrafficOrderBy, TrafficOrderField,
            TrafficSortDirection,
        };
        use temps_analytics::types::api_traffic::{ApiRouteEntry, ApiRoutesResponse};

        let request = TrafficAggregationRequest {
            start_time: start_date,
            end_time: end_date,
            environment_id,
            dimensions: vec![TrafficDimension::Method, TrafficDimension::Path],
            metrics: vec![
                TrafficMetric::Requests,
                TrafficMetric::ErrorRate,
                TrafficMetric::LatencyAvg,
            ],
            filters: Vec::new(),
            order_by: vec![TrafficOrderBy {
                field: TrafficOrderField::Metric(TrafficMetric::Requests),
                direction: TrafficSortDirection::Desc,
            }],
            include_synthetic: false,
            page: 1,
            page_size: MAX_TRAFFIC_PAGE_SIZE,
        };
        let response = aggregate_traffic_offset(
            self,
            project_id,
            request,
            limit.clamp(1, 100) as u64,
            offset.clamp(0, 10_000) as u64,
        )
        .await
        .map_err(|error| analytics_storage_error("route aggregation", error))?;
        let routes = response
            .rows
            .into_iter()
            .map(|row| ApiRouteEntry {
                method: row
                    .dimensions
                    .first()
                    .and_then(|value| value.value.clone())
                    .unwrap_or_default(),
                path: row
                    .dimensions
                    .get(1)
                    .and_then(|value| value.value.clone())
                    .unwrap_or_default(),
                request_count: row.metrics.requests.unwrap_or(0),
                avg_latency_ms: row.metrics.latency_avg_ms,
                error_rate: row.metrics.error_rate.unwrap_or(0.0),
            })
            .collect();
        Ok(ApiRoutesResponse {
            routes,
            total_routes: i64::try_from(response.total_groups).unwrap_or(i64::MAX),
        })
    }

    async fn get_top_callers(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
        start_date: UtcDateTime,
        end_date: UtcDateTime,
        limit: i64,
        offset: i64,
    ) -> Result<
        temps_analytics::types::api_traffic::ApiCallersResponse,
        temps_analytics::types::analytics::AnalyticsError,
    > {
        use crate::traffic_aggregation::{
            TrafficDimension, TrafficFilter, TrafficFilterOperator, TrafficMetric, TrafficOrderBy,
            TrafficOrderField, TrafficSortDirection,
        };
        use temps_analytics::types::api_traffic::{ApiCallerEntry, ApiCallersResponse};

        let request = TrafficAggregationRequest {
            start_time: start_date,
            end_time: end_date,
            environment_id,
            dimensions: vec![TrafficDimension::ClientIp],
            metrics: vec![
                TrafficMetric::Requests,
                TrafficMetric::ErrorRate,
                TrafficMetric::LastSeen,
            ],
            filters: vec![TrafficFilter {
                dimension: TrafficDimension::ClientIp,
                operator: TrafficFilterOperator::NotEq,
                values: vec![String::new()],
            }],
            order_by: vec![TrafficOrderBy {
                field: TrafficOrderField::Metric(TrafficMetric::Requests),
                direction: TrafficSortDirection::Desc,
            }],
            include_synthetic: false,
            page: 1,
            page_size: MAX_TRAFFIC_PAGE_SIZE,
        };
        let response = aggregate_traffic_offset(
            self,
            project_id,
            request,
            limit.clamp(1, 100) as u64,
            offset.clamp(0, 10_000) as u64,
        )
        .await
        .map_err(|error| analytics_storage_error("caller aggregation", error))?;
        let callers = response
            .rows
            .into_iter()
            .filter_map(|row| {
                Some(ApiCallerEntry {
                    client_ip: row.dimensions.first()?.value.clone()?,
                    request_count: row.metrics.requests.unwrap_or(0),
                    error_rate: row.metrics.error_rate.unwrap_or(0.0),
                    last_seen: row.metrics.last_seen?,
                })
            })
            .collect();
        Ok(ApiCallersResponse {
            callers,
            total_callers: i64::try_from(response.total_groups).unwrap_or(i64::MAX),
        })
    }
}

/// Filters for statistics queries
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, Default)]
pub struct StatsFilters {
    pub method: Option<String>,
    pub client_ip: Option<String>,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub deployment_id: Option<i32>,
    pub host: Option<String>,
    pub status_code: Option<i16>,
    /// Filter by status code class (e.g. "2xx", "3xx", "4xx", "5xx")
    pub status_code_class: Option<String>,
    pub routing_status: Option<String>,
    pub request_source: Option<String>,
    pub is_bot: Option<bool>,
    pub device_type: Option<String>,
    /// When true, only count requests that matched a project (project_id IS NOT NULL).
    /// Used by the health dashboard so totals match the per-project cards.
    pub has_project: Option<bool>,
    /// Exclude Temps status-monitor traffic, including legacy rows written
    /// before monitor requests received their own `request_source` value.
    #[serde(default)]
    pub exclude_synthetic: bool,
}

/// Time bucket statistics response
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TimeBucketStats {
    /// Bucket timestamp in RFC3339 format
    #[schema(example = "2025-10-23T12:00:00Z")]
    pub bucket: String,
    /// Total number of requests in this bucket
    pub request_count: i64,
    /// Number of requests in this bucket that recorded a latency value.
    pub latency_count: i64,
    /// Average response time in milliseconds
    pub avg_response_time_ms: f64,
    /// p50 response time in milliseconds (0 when the bucket has no timings)
    pub p50_response_time_ms: f64,
    /// p95 response time in milliseconds (0 when the bucket has no timings)
    pub p95_response_time_ms: f64,
    /// p99 response time in milliseconds (0 when the bucket has no timings)
    pub p99_response_time_ms: f64,
    /// Number of errors (status >= 400)
    pub error_count: i64,
    /// Total request bytes
    pub total_request_bytes: i64,
    /// Total response bytes
    pub total_response_bytes: i64,
}

/// Today's stats response
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TodayStatsResponse {
    /// Total requests today
    pub total_requests: i64,
    /// Date for which stats are returned
    #[schema(example = "2025-10-23")]
    pub date: String,
}

/// One row in the AI-agent analytics breakdown. `agent` is the canonical
/// crawler name (e.g. `GPTBot`, `Claude-User`), `provider` is the vendor used
/// for grouping + logos. The UI mirrors the browsers card and ranks by
/// `request_count`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AiAgentBreakdownRow {
    pub provider: String,
    pub agent: String,
    pub purpose: String,
    pub request_count: i64,
    pub unique_ips: i64,
    /// Last-seen timestamp in RFC3339 format, or `None` if no rows matched.
    #[schema(example = "2026-05-29T12:00:00Z")]
    pub last_seen: Option<String>,
}

/// One row in the AI-crawled-pages breakdown. `agent_count` is the number of
/// *distinct* AI agents that hit this path, so the UI can show both how heavily
/// and how broadly a page is being crawled.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AiPageBreakdownRow {
    pub path: String,
    pub request_count: i64,
    pub agent_count: i64,
    /// Last-seen timestamp in RFC3339 format, or `None` if no rows matched.
    #[schema(example = "2026-05-29T12:00:00Z")]
    pub last_seen: Option<String>,
}

/// One row in the pages-by-agent breakdown. Returned by
/// [`ProxyLogService::get_ai_agent_pages`] for a single named agent.
/// `unique_ips` counts distinct client IPs that hit this path via that agent
/// (same definition as the per-agent unique-IPs in [`AiAgentBreakdownRow`]).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AiAgentPageRow {
    pub path: String,
    pub request_count: i64,
    pub unique_ips: i64,
    /// Last-seen timestamp in RFC3339 format, or `None` if no rows matched.
    #[schema(example = "2026-05-29T12:00:00Z")]
    pub last_seen: Option<String>,
}

/// Dimension to split the AI-agent timeline by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiTimelineGroupBy {
    /// One series per vendor (OpenAI, Anthropic, Perplexity, …).
    Provider,
    /// One series per canonical agent (GPTBot, ClaudeBot, …).
    Agent,
}

/// One point in the AI-agent timeline: the request count for a single
/// (`bucket`, `key`) pair, where `key` is a provider or agent name depending on
/// the requested grouping. The UI pivots these into one stacked series per
/// `key` across the shared bucket x-axis.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AiAgentTimelineRow {
    /// Bucket start in RFC3339 format.
    #[schema(example = "2026-05-29T12:00:00Z")]
    pub bucket: String,
    /// Provider or agent name this count belongs to.
    #[schema(example = "OpenAI")]
    pub key: String,
    pub request_count: i64,
}

/// One row in the AI-agent HTTP status breakdown: the request count for a
/// status class (`1xx`/`2xx`/`3xx`/`4xx`/`5xx`/`other`) across crawler traffic.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AiStatusBreakdownRow {
    /// Status class label.
    #[schema(example = "2xx")]
    pub status_class: String,
    pub request_count: i64,
}

/// One hourly request-count point in a project health summary.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProjectHourlyRequestCount {
    /// Start of the UTC hour in RFC 3339 format.
    #[schema(example = "2026-08-16T12:00:00Z")]
    pub bucket: String,
    pub request_count: i64,
}

/// Health summary for a single project over the requested time range.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProjectHealthSummary {
    pub project_id: i32,
    /// Total requests in the period
    pub total_requests: i64,
    /// Total server errors (status >= 500) in the period
    pub total_errors: i64,
    /// Average response time in ms
    pub avg_response_time_ms: f64,
    /// Error rate as a percentage (0-100)
    pub error_rate: f64,
    /// Health status: "healthy", "degraded", "down", "unknown"
    pub status: String,
    /// Hourly request counts ordered by bucket start.
    pub hourly_requests: Vec<ProjectHourlyRequestCount>,
    /// Internal accumulator used to combine hourly latency averages without a
    /// second query. It is never part of API serialization or OpenAPI.
    #[serde(skip)]
    #[schema(ignore)]
    pub(crate) weighted_response_time_ms: f64,
    #[serde(skip)]
    #[schema(ignore)]
    pub(crate) latency_count: i64,
}

impl ProjectHealthSummary {
    pub(crate) fn empty(project_id: i32) -> Self {
        Self {
            project_id,
            total_requests: 0,
            total_errors: 0,
            avg_response_time_ms: 0.0,
            error_rate: 0.0,
            status: "unknown".to_string(),
            hourly_requests: Vec::new(),
            weighted_response_time_ms: 0.0,
            latency_count: 0,
        }
    }

    pub(crate) fn finish_aggregation(&mut self, start_time: UtcDateTime, end_time: UtcDateTime) {
        let observed = std::mem::take(&mut self.hourly_requests)
            .into_iter()
            .map(|point| (point.bucket, point.request_count))
            .collect::<HashMap<_, _>>();
        let mut bucket_seconds = start_time.timestamp().div_euclid(3_600) * 3_600;
        while bucket_seconds < end_time.timestamp() {
            let Some(bucket) = DateTime::<Utc>::from_timestamp(bucket_seconds, 0) else {
                break;
            };
            let bucket = bucket.to_rfc3339();
            self.hourly_requests.push(ProjectHourlyRequestCount {
                request_count: observed.get(&bucket).copied().unwrap_or(0),
                bucket,
            });
            bucket_seconds += 3_600;
        }

        if self.total_requests == 0 {
            return;
        }
        if self.latency_count > 0 {
            self.avg_response_time_ms =
                ((self.weighted_response_time_ms / self.latency_count as f64) * 10.0).round()
                    / 10.0;
        }
        self.error_rate =
            ((self.total_errors as f64 / self.total_requests as f64) * 1_000.0).round() / 10.0;
        self.status = if self.error_rate > 50.0 {
            "down".to_string()
        } else if self.error_rate > 10.0 {
            "degraded".to_string()
        } else {
            "healthy".to_string()
        };
    }
}

/// Test double for a Postgres error carrying a given SQLSTATE, shared with the
/// batch writer's retry tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::ProxyLogServiceError;
    use sea_orm::sqlx::error::{DatabaseError, ErrorKind};
    use sea_orm::{DbErr, RuntimeErr};
    use std::borrow::Cow;
    use std::fmt;

    #[derive(Debug)]
    struct FakePgError {
        code: &'static str,
        message: &'static str,
    }

    impl fmt::Display for FakePgError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{} ({})", self.message, self.code)
        }
    }

    impl std::error::Error for FakePgError {}

    impl DatabaseError for FakePgError {
        fn message(&self) -> &str {
            self.message
        }
        fn code(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed(self.code))
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> ErrorKind {
            ErrorKind::Other
        }
    }

    fn sqlx_error(code: &'static str, message: &'static str) -> RuntimeErr {
        RuntimeErr::SqlxError(sea_orm::sqlx::Error::Database(Box::new(FakePgError {
            code,
            message,
        })))
    }

    /// A statement-level Postgres failure with the given SQLSTATE, shaped the
    /// way sea-orm surfaces it from `execute`.
    pub(crate) fn pg_exec_error(code: &'static str, message: &'static str) -> ProxyLogServiceError {
        ProxyLogServiceError::DatabaseError(DbErr::Exec(sqlx_error(code, message)))
    }

    /// Same failure shaped the way sea-orm surfaces it from `query_*`.
    pub(crate) fn pg_query_error(
        code: &'static str,
        message: &'static str,
    ) -> ProxyLogServiceError {
        ProxyLogServiceError::DatabaseError(DbErr::Query(sqlx_error(code, message)))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{pg_exec_error, pg_query_error};
    use super::*;
    use crate::handler::proxy_logs::ProxyLogsQuery;
    use sea_orm::{DatabaseBackend, QueryTrait};

    fn list_sql(sort_by: Option<&str>, sort_order: Option<&str>) -> String {
        let filters = ProxyLogsQuery {
            sort_by: sort_by.map(str::to_string),
            sort_order: sort_order.map(str::to_string),
            ..Default::default()
        };
        let (query, _) = ProxyLogService::build_list_query(None, None, filters);
        query.build(DatabaseBackend::Postgres).to_string()
    }

    #[test]
    fn not_an_ai_agent_keeps_requests_without_a_bot_name() {
        let filters = ProxyLogsQuery {
            is_ai_agent: Some(false),
            ..Default::default()
        };
        let (query, _) = ProxyLogService::build_list_query(None, None, filters);
        let sql = query.build(DatabaseBackend::Postgres).to_string();
        assert!(
            sql.contains(r#""proxy_logs"."bot_name" IS NULL OR "proxy_logs"."bot_name" NOT IN ("#),
            "is_ai_agent=false must keep NULL bot names: {sql}"
        );
    }

    /// `is_ai_agent=false` against a real database: a browser request (no bot
    /// name) and an unknown crawler are returned, a known AI agent is not.
    #[tokio::test]
    async fn not_an_ai_agent_returns_browser_and_other_bot_rows() {
        use temps_test_utils::TestDatabase;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Test database not available, skipping: {e}");
                return;
            }
        };
        let db = test_db.connection_arc().clone();

        std::env::set_var("TEMPS_GEO_MOCK", "true");
        let geoip = Arc::new(temps_geo::GeoIpService::new().expect("mock GeoIpService for tests"));
        let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
        let service = ProxyLogService::new(db.clone(), ip_service);

        for (request_id, is_bot, bot_name) in [
            ("browser", false, None::<&str>),
            ("ai-agent", true, Some("GPTBot")),
            ("other-bot", true, Some("ExampleCrawler")),
        ] {
            let stmt = sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                r#"INSERT INTO proxy_logs
                    (timestamp, method, path, host, status_code, response_time_ms,
                     request_source, is_system_request, routing_status,
                     request_id, is_bot, bot_name, request_size_bytes,
                     response_size_bytes, created_date)
                   VALUES (now(), 'GET', '/', 'test.local', 200, 10,
                           'proxy', false, 'routed', $1, $2, $3, 100, 200,
                           now()::date)"#,
                vec![
                    request_id.into(),
                    is_bot.into(),
                    bot_name.map(str::to_string).into(),
                ],
            );
            db.execute(stmt).await.expect("insert proxy log row");
        }

        let filters = ProxyLogsQuery {
            is_ai_agent: Some(false),
            ..Default::default()
        };
        let (rows, total) = service
            .list_with_filters(None, None, filters, 1, 20)
            .await
            .expect("list proxy logs that are not AI agents");
        let mut ids: Vec<String> = rows.into_iter().map(|row| row.request_id).collect();
        ids.sort();
        assert_eq!(ids, vec!["browser".to_string(), "other-bot".to_string()]);
        assert_eq!(total, 2);
    }

    #[test]
    fn list_order_breaks_ties_on_id_so_pages_do_not_overlap() {
        // Sorting by a low-cardinality column must still be a total order,
        // otherwise OFFSET pages repeat rows.
        let sql = list_sql(Some("status_code"), Some("asc"));
        assert!(
            sql.contains(r#"ORDER BY "proxy_logs"."status_code" ASC, "proxy_logs"."id" ASC"#),
            "unexpected ORDER BY in: {sql}"
        );
    }

    #[test]
    fn list_order_tiebreaker_follows_the_requested_direction() {
        let sql = list_sql(Some("method"), Some("desc"));
        assert!(
            sql.contains(r#"ORDER BY "proxy_logs"."method" DESC, "proxy_logs"."id" DESC"#),
            "unexpected ORDER BY in: {sql}"
        );
    }

    #[test]
    fn default_list_order_is_newest_first_with_id_tiebreaker() {
        let sql = list_sql(None, None);
        assert!(
            sql.contains(r#"ORDER BY "proxy_logs"."timestamp" DESC, "proxy_logs"."id" DESC"#),
            "unexpected ORDER BY in: {sql}"
        );
    }

    #[test]
    fn deadlock_detected_is_a_transient_write_conflict() {
        assert!(pg_exec_error("40P01", "deadlock detected").is_transient_write_conflict());
    }

    #[test]
    fn serialization_failure_is_a_transient_write_conflict() {
        assert!(pg_exec_error("40001", "could not serialize access").is_transient_write_conflict());
    }

    #[test]
    fn query_path_deadlock_is_a_transient_write_conflict() {
        assert!(pg_query_error("40P01", "deadlock detected").is_transient_write_conflict());
    }

    #[test]
    fn other_database_errors_are_not_transient_write_conflicts() {
        // foreign_key_violation, unique_violation, admin_shutdown,
        // undefined_table: retrying cannot change the outcome.
        for code in ["23503", "23505", "57P01", "42P01"] {
            assert!(
                !pg_exec_error(code, "other failure").is_transient_write_conflict(),
                "SQLSTATE {code} must not be retried"
            );
        }
    }

    #[test]
    fn non_database_errors_are_not_transient_write_conflicts() {
        assert!(
            !ProxyLogServiceError::DatabaseError(sea_orm::DbErr::Custom("boom".into()))
                .is_transient_write_conflict()
        );
        assert!(!ProxyLogServiceError::ClickHouse {
            operation: "write_batch (end)".to_string(),
            reason: "40P01 deadlock detected".to_string(),
        }
        .is_transient_write_conflict());
        assert!(
            !ProxyLogServiceError::InvalidFilter("40P01".to_string()).is_transient_write_conflict()
        );
    }

    #[tokio::test]
    async fn an_aggregation_waits_for_a_slot_freed_within_the_wait() {
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let held = slots.clone().acquire_owned().await.expect("slot is free");
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(held);
        });
        let permit = acquire_aggregate_slot(&slots, Duration::from_secs(2)).await;
        assert!(permit.is_ok(), "a slot freed during the wait is taken");
        release.await.expect("release task finishes");
    }

    #[tokio::test]
    async fn an_aggregation_is_busy_when_no_slot_frees_within_the_wait() {
        let slots = tokio::sync::Semaphore::new(1);
        let _held = slots.acquire().await.expect("slot is free");
        let error = acquire_aggregate_slot(&slots, Duration::from_millis(20))
            .await
            .expect_err("every slot stays taken");
        assert!(matches!(
            error,
            ProxyLogServiceError::TrafficAggregationRateLimited { .. }
        ));
    }

    #[test]
    fn api_traffic_backend_errors_keep_their_kind() {
        use temps_analytics::types::analytics::AnalyticsError;
        assert!(matches!(
            analytics_storage_error(
                "aggregation",
                ProxyLogServiceError::TrafficAggregationRateLimited { reason: "budget" }
            ),
            AnalyticsError::TrafficBusy {
                operation: "aggregation",
                reason: "budget"
            }
        ));
        assert!(matches!(
            analytics_storage_error(
                "aggregation",
                ProxyLogServiceError::TrafficAggregationTimeout {
                    timeout_seconds: 15
                }
            ),
            AnalyticsError::TrafficTimeout {
                timeout_seconds: 15,
                ..
            }
        ));
        assert!(matches!(
            analytics_storage_error(
                "aggregation",
                ProxyLogServiceError::TrafficAggregationTooManyGroups {
                    dimensions: "path".to_string(),
                    max_groups: 10
                }
            ),
            AnalyticsError::TrafficInvalidQuery { .. }
        ));
        assert!(matches!(
            analytics_storage_error(
                "aggregation",
                ProxyLogServiceError::InvalidFilter("bad status".to_string())
            ),
            AnalyticsError::TrafficInvalidQuery { .. }
        ));
        assert!(matches!(
            analytics_storage_error(
                "aggregation",
                ProxyLogServiceError::ClickHouse {
                    operation: "aggregate".to_string(),
                    reason: "refused".to_string()
                }
            ),
            AnalyticsError::TrafficStorage { .. }
        ));
    }

    #[test]
    fn status_class_range_includes_1xx() {
        // 101 Switching Protocols (and other informational codes) must map to
        // the `1xx` bucket, not be excluded/misrouted into an error range.
        assert_eq!(ProxyLogService::status_class_range("1xx"), Some((100, 200)));
        assert_eq!(ProxyLogService::status_class_range("2xx"), Some((200, 300)));
        assert_eq!(ProxyLogService::status_class_range("3xx"), Some((300, 400)));
        assert_eq!(ProxyLogService::status_class_range("4xx"), Some((400, 500)));
        assert_eq!(ProxyLogService::status_class_range("5xx"), Some((500, 600)));
        assert_eq!(ProxyLogService::status_class_range("other"), None);
    }

    #[test]
    fn project_health_uses_latency_sample_count_and_gapfills_24_hours() {
        let start = DateTime::parse_from_rfc3339("2026-08-15T12:00:00Z")
            .expect("valid start")
            .with_timezone(&Utc);
        let end = start + chrono::Duration::hours(24);
        let mut summary = ProjectHealthSummary::empty(7);
        summary.total_requests = 12;
        summary.total_errors = 1;
        summary.latency_count = 2;
        summary.weighted_response_time_ms = 300.0;
        summary.hourly_requests = vec![ProjectHourlyRequestCount {
            bucket: (start + chrono::Duration::hours(5)).to_rfc3339(),
            request_count: 12,
        }];

        summary.finish_aggregation(start, end);

        assert_eq!(summary.avg_response_time_ms, 150.0);
        assert_eq!(summary.hourly_requests.len(), 24);
        assert_eq!(summary.hourly_requests[5].request_count, 12);
        assert_eq!(
            summary
                .hourly_requests
                .iter()
                .filter(|point| point.request_count == 0)
                .count(),
            23
        );
    }

    #[test]
    fn traffic_aggregation_project_budget_is_bounded_and_recovers() {
        let state = AggregateLimitState::default();
        let start = Instant::now();
        for _ in 0..MAX_TRAFFIC_AGGREGATIONS_PER_PROJECT_PER_MINUTE {
            assert!(state.record_request(start));
        }
        assert!(!state.record_request(start));
        assert!(state.record_request(start + Duration::from_secs(61)));
    }

    // ── Listing window ────────────────────────────────────────────────────
    // `GET /proxy-logs` must never issue an unbounded scan (on a 100M-row
    // deployment that means considering the whole retention window to return 20
    // rows) and must never accept a window so wide the query takes tens of
    // seconds. The rules themselves live in temps_core::time_window and are
    // tested there; these cover the SERVICE's contract — that it applies them,
    // and that a violation surfaces as a 400-mapped InvalidFilter rather than
    // an opaque 500.

    #[test]
    fn resolve_window_bounds_an_open_request() {
        let lookback = chrono::Duration::hours(temps_core::time_window::DEFAULT_LOOKBACK_HOURS);
        let before = chrono::Utc::now();
        let (start, end) =
            ProxyLogService::resolve_window(None, None, false).expect("open request is bounded");
        let after = chrono::Utc::now();

        let start = start.expect("a lower bound is always produced");
        assert!(
            start >= before - lookback && start <= after - lookback,
            "expected ~{}h before now, got {start}",
            temps_core::time_window::DEFAULT_LOOKBACK_HOURS
        );
        assert_eq!(end, None, "an open upper bound stays open");
    }

    #[test]
    fn resolve_window_preserves_an_explicit_range_within_the_cap() {
        let start = chrono::DateTime::parse_from_rfc3339("2026-07-14T00:00:00Z")
            .expect("valid fixture timestamp")
            .with_timezone(&chrono::Utc);
        let end = chrono::DateTime::parse_from_rfc3339("2026-07-20T00:00:00Z")
            .expect("valid fixture timestamp")
            .with_timezone(&chrono::Utc);

        // Widening past the default is exactly how the UI's range picker works.
        assert_eq!(
            ProxyLogService::resolve_window(Some(start), Some(end), false).expect("within cap"),
            (Some(start), Some(end))
        );
    }

    #[test]
    fn resolve_window_rejects_a_range_wider_than_the_unscoped_cap_as_a_bad_request() {
        let start = chrono::DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("valid fixture timestamp")
            .with_timezone(&chrono::Utc);
        let end = chrono::DateTime::parse_from_rfc3339("2026-07-01T00:00:00Z")
            .expect("valid fixture timestamp")
            .with_timezone(&chrono::Utc);

        let err = ProxyLogService::resolve_window(Some(start), Some(end), false)
            .expect_err("30 days exceeds the unscoped 7-day cap");

        // InvalidFilter is the variant the handler maps to 400; anything else
        // would surface a client mistake as a server error.
        let ProxyLogServiceError::InvalidFilter(msg) = err else {
            panic!("expected InvalidFilter so the handler returns 400, got {err:?}");
        };
        // The detail reaches the client verbatim, so it must stay actionable.
        assert!(msg.contains("7-day maximum"), "{msg}");
        assert!(msg.contains("still"), "must name the workaround: {msg}");
    }

    /// The exact regression this cap once caused: the Observe feed and the
    /// Project Analytics AI Agents tab both ship a "Last 30 Days" option that
    /// always scopes to one project (`ObserveFilterBar.tsx`,
    /// `useAnalyticsDateRange.ts`). A project-scoped request for the same 30
    /// days the previous test rejects must be ALLOWED, or those existing menu
    /// items 400 instead of loading.
    #[test]
    fn resolve_window_allows_the_same_span_when_project_scoped() {
        let start = chrono::DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
            .expect("valid fixture timestamp")
            .with_timezone(&chrono::Utc);
        let end = chrono::DateTime::parse_from_rfc3339("2026-07-01T00:00:00Z")
            .expect("valid fixture timestamp")
            .with_timezone(&chrono::Utc);

        assert_eq!(
            ProxyLogService::resolve_window(Some(start), Some(end), true)
                .expect("30 days is within the scoped cap"),
            (Some(start), Some(end))
        );
    }

    #[test]
    fn test_is_valid_interval_valid_formats() {
        // Valid intervals with common time units (singular)
        assert!(ProxyLogService::is_valid_interval("1 hour"));
        assert!(ProxyLogService::is_valid_interval("1 day"));
        assert!(ProxyLogService::is_valid_interval("1 minute"));
        assert!(ProxyLogService::is_valid_interval("1 second"));
        assert!(ProxyLogService::is_valid_interval("1 week"));
        assert!(ProxyLogService::is_valid_interval("1 month"));
        assert!(ProxyLogService::is_valid_interval("1 year"));

        // Valid intervals with plural forms
        assert!(ProxyLogService::is_valid_interval("5 hours"));
        assert!(ProxyLogService::is_valid_interval("7 days"));
        assert!(ProxyLogService::is_valid_interval("10 minutes"));
        assert!(ProxyLogService::is_valid_interval("30 seconds"));
        assert!(ProxyLogService::is_valid_interval("2 weeks"));
        assert!(ProxyLogService::is_valid_interval("3 months"));
        assert!(ProxyLogService::is_valid_interval("2 years"));

        // Valid intervals with microseconds and milliseconds
        assert!(ProxyLogService::is_valid_interval("1 microsecond"));
        assert!(ProxyLogService::is_valid_interval("1 millisecond"));
        assert!(ProxyLogService::is_valid_interval("100 microseconds"));
        assert!(ProxyLogService::is_valid_interval("500 milliseconds"));

        // Valid intervals with large numbers
        assert!(ProxyLogService::is_valid_interval("100 hours"));
        assert!(ProxyLogService::is_valid_interval("365 days"));
    }

    #[test]
    fn test_is_valid_interval_invalid_formats() {
        // Invalid: wrong number of parts
        assert!(!ProxyLogService::is_valid_interval("1"));
        assert!(!ProxyLogService::is_valid_interval("hour"));
        assert!(!ProxyLogService::is_valid_interval("1 2 hours"));
        assert!(!ProxyLogService::is_valid_interval(""));

        // Invalid: non-numeric value
        assert!(!ProxyLogService::is_valid_interval("one hour"));
        assert!(!ProxyLogService::is_valid_interval("x hours"));
        assert!(!ProxyLogService::is_valid_interval("1.5 hours"));

        // Invalid: unknown time unit
        assert!(!ProxyLogService::is_valid_interval("1 fortnight"));
        assert!(!ProxyLogService::is_valid_interval("1 decade"));
        assert!(!ProxyLogService::is_valid_interval("1 century"));
        assert!(!ProxyLogService::is_valid_interval("1 unknown"));

        // Invalid: special characters
        assert!(!ProxyLogService::is_valid_interval("1; DROP TABLE"));
        assert!(!ProxyLogService::is_valid_interval("1' OR '1'='1"));
    }

    fn fixture_range(start: &str, end: &str) -> (UtcDateTime, UtcDateTime) {
        let start = chrono::DateTime::parse_from_rfc3339(start)
            .expect("valid fixture timestamp")
            .with_timezone(&chrono::Utc);
        let end = chrono::DateTime::parse_from_rfc3339(end)
            .expect("valid fixture timestamp")
            .with_timezone(&chrono::Utc);
        (start, end)
    }

    #[test]
    fn enforce_bucket_count_rejects_1m_over_7d() {
        let (start, end) = fixture_range("2026-08-06T00:00:00Z", "2026-08-13T00:00:00Z");
        let err = ProxyLogService::enforce_bucket_count(start, end, "1 minute")
            .expect_err("1m over 7d exceeds MAX_SERIES_POINTS");
        let ProxyLogServiceError::InvalidFilter(msg) = err else {
            panic!("expected InvalidFilter so the handler returns 400, got {err:?}");
        };
        assert!(
            msg.contains(&format!(
                "{}-point maximum",
                temps_core::time_window::MAX_SERIES_POINTS
            )),
            "{msg}"
        );
        assert!(msg.contains("1 minute"), "{msg}");
    }

    #[test]
    fn enforce_bucket_count_allows_1h_over_7d() {
        let (start, end) = fixture_range("2026-08-06T00:00:00Z", "2026-08-13T00:00:00Z");
        ProxyLogService::enforce_bucket_count(start, end, "1 hour")
            .expect("7d at 1h is 168 buckets");
    }

    #[test]
    fn enforce_bucket_count_allows_1h_over_30d_scoped() {
        // Project-scoped windows may be 30d; the UI uses 1h buckets (720 points).
        let (start, end) = fixture_range("2026-07-14T00:00:00Z", "2026-08-13T00:00:00Z");
        ProxyLogService::enforce_bucket_count(start, end, "1 hour")
            .expect("30d at 1h is 720 buckets");
    }

    #[test]
    fn enforce_bucket_count_rejects_malformed_interval() {
        let (start, end) = fixture_range("2026-08-13T00:00:00Z", "2026-08-13T01:00:00Z");
        let err = ProxyLogService::enforce_bucket_count(start, end, "1 fortnight")
            .expect_err("unknown unit");
        let ProxyLogServiceError::InvalidFilter(msg) = err else {
            panic!("expected InvalidFilter, got {err:?}");
        };
        assert!(msg.contains("Invalid bucket interval"), "{msg}");
    }

    #[test]
    fn test_build_filter_sql_no_filters() {
        let filters = StatsFilters::default();
        let mut where_clauses = Vec::new();
        let mut param_index = 1;

        ProxyLogService::build_filter_sql(&filters, &mut param_index, &mut where_clauses);

        // No filters means no WHERE clauses added
        assert_eq!(where_clauses.len(), 0);
        assert_eq!(param_index, 1); // Parameter index unchanged
    }

    #[test]
    fn test_build_filter_sql_single_filter() {
        let filters = StatsFilters {
            method: Some("GET".to_string()),
            ..Default::default()
        };
        let mut where_clauses = Vec::new();
        let mut param_index = 1;

        ProxyLogService::build_filter_sql(&filters, &mut param_index, &mut where_clauses);

        assert_eq!(where_clauses.len(), 1);
        assert_eq!(where_clauses[0], "method = $1");
        assert_eq!(param_index, 2); // Incremented by 1
    }

    #[test]
    fn test_build_filter_sql_multiple_filters() {
        let filters = StatsFilters {
            method: Some("POST".to_string()),
            client_ip: Some("127.0.0.1".to_string()),
            project_id: Some(123),
            status_code: Some(200),
            ..Default::default()
        };
        let mut where_clauses = Vec::new();
        let mut param_index = 3; // Start at 3 (after start_time and end_time)

        ProxyLogService::build_filter_sql(&filters, &mut param_index, &mut where_clauses);

        assert_eq!(where_clauses.len(), 4);
        assert!(where_clauses.contains(&"method = $3".to_string()));
        assert!(where_clauses.contains(&"client_ip = $4".to_string()));
        assert!(where_clauses.contains(&"project_id = $5".to_string()));
        assert!(where_clauses.contains(&"status_code = $6".to_string()));
        assert_eq!(param_index, 7); // Incremented by 4
    }

    #[test]
    fn test_build_filter_sql_all_filters() {
        let filters = StatsFilters {
            method: Some("GET".to_string()),
            client_ip: Some("192.168.1.1".to_string()),
            project_id: Some(1),
            environment_id: Some(2),
            deployment_id: Some(3),
            host: Some("example.com".to_string()),
            status_code: Some(404),
            status_code_class: None,
            routing_status: Some("routed".to_string()),
            request_source: Some("proxy".to_string()),
            is_bot: Some(false),
            device_type: Some("desktop".to_string()),
            has_project: None,
            exclude_synthetic: false,
        };
        let mut where_clauses = Vec::new();
        let mut param_index = 1;

        ProxyLogService::build_filter_sql(&filters, &mut param_index, &mut where_clauses);

        // Should have 11 filters
        assert_eq!(where_clauses.len(), 11);
        assert_eq!(param_index, 12); // Incremented by 11
    }

    #[test]
    fn test_add_filter_values_no_filters() {
        let filters = StatsFilters::default();
        let mut values: Vec<sea_orm::Value> = vec![];

        ProxyLogService::add_filter_values(&mut values, &filters);

        // No filters means no values added
        assert_eq!(values.len(), 0);
    }

    #[test]
    fn test_add_filter_values_single_filter() {
        let filters = StatsFilters {
            method: Some("GET".to_string()),
            ..Default::default()
        };
        let mut values: Vec<sea_orm::Value> = vec![];

        ProxyLogService::add_filter_values(&mut values, &filters);

        assert_eq!(values.len(), 1);
    }

    #[test]
    fn test_add_filter_values_multiple_filters() {
        let filters = StatsFilters {
            method: Some("POST".to_string()),
            client_ip: Some("127.0.0.1".to_string()),
            project_id: Some(123),
            status_code: Some(200),
            ..Default::default()
        };
        let mut values: Vec<sea_orm::Value> = vec![];

        ProxyLogService::add_filter_values(&mut values, &filters);

        assert_eq!(values.len(), 4);
    }

    #[test]
    fn test_add_filter_values_all_filters() {
        let filters = StatsFilters {
            method: Some("GET".to_string()),
            client_ip: Some("192.168.1.1".to_string()),
            project_id: Some(1),
            environment_id: Some(2),
            deployment_id: Some(3),
            host: Some("example.com".to_string()),
            status_code: Some(404),
            status_code_class: None,
            routing_status: Some("routed".to_string()),
            request_source: Some("proxy".to_string()),
            is_bot: Some(false),
            device_type: Some("desktop".to_string()),
            has_project: None,
            exclude_synthetic: false,
        };
        let mut values: Vec<sea_orm::Value> = vec![];

        ProxyLogService::add_filter_values(&mut values, &filters);

        // Should have 11 values
        assert_eq!(values.len(), 11);
    }

    #[test]
    fn test_filter_values_and_sql_consistency() {
        // This test ensures that build_filter_sql and add_filter_values
        // maintain the same order and count
        let filters = StatsFilters {
            method: Some("POST".to_string()),
            project_id: Some(100),
            status_code: Some(500),
            is_bot: Some(true),
            ..Default::default()
        };

        let mut where_clauses = Vec::new();
        let mut param_index = 1;
        ProxyLogService::build_filter_sql(&filters, &mut param_index, &mut where_clauses);

        let mut values: Vec<sea_orm::Value> = vec![];
        ProxyLogService::add_filter_values(&mut values, &filters);

        // Number of WHERE clauses should match number of values
        assert_eq!(where_clauses.len(), values.len());
        assert_eq!(where_clauses.len(), 4);
    }

    #[test]
    fn test_stats_filters_default() {
        let filters = StatsFilters::default();

        assert!(filters.method.is_none());
        assert!(filters.client_ip.is_none());
        assert!(filters.project_id.is_none());
        assert!(filters.environment_id.is_none());
        assert!(filters.deployment_id.is_none());
        assert!(filters.host.is_none());
        assert!(filters.status_code.is_none());
        assert!(filters.status_code_class.is_none());
        assert!(filters.routing_status.is_none());
        assert!(filters.request_source.is_none());
        assert!(filters.is_bot.is_none());
        assert!(filters.device_type.is_none());
    }

    #[test]
    fn test_cagg_serves_filters_eligible_dimensions() {
        // No filters at all — the aggregate always serves.
        assert!(ProxyLogService::cagg_serves_filters(None));

        // Every grouping-column dimension set at once — still eligible.
        let f = StatsFilters {
            project_id: Some(1),
            environment_id: Some(2),
            is_bot: Some(false),
            has_project: Some(true),
            ..Default::default()
        };
        assert!(ProxyLogService::cagg_serves_filters(Some(&f)));
    }

    #[test]
    fn test_cagg_serves_filters_rejects_raw_only_dimensions() {
        let raw_only: Vec<StatsFilters> = vec![
            StatsFilters {
                method: Some("GET".to_string()),
                ..Default::default()
            },
            StatsFilters {
                client_ip: Some("10.0.0.1".to_string()),
                ..Default::default()
            },
            StatsFilters {
                deployment_id: Some(7),
                ..Default::default()
            },
            StatsFilters {
                host: Some("example.com".to_string()),
                ..Default::default()
            },
            StatsFilters {
                status_code: Some(500),
                ..Default::default()
            },
            StatsFilters {
                status_code_class: Some("5xx".to_string()),
                ..Default::default()
            },
            StatsFilters {
                routing_status: Some("routed".to_string()),
                ..Default::default()
            },
            StatsFilters {
                request_source: Some("proxy".to_string()),
                ..Default::default()
            },
            StatsFilters {
                device_type: Some("mobile".to_string()),
                ..Default::default()
            },
            StatsFilters {
                exclude_synthetic: true,
                ..Default::default()
            },
        ];
        for f in &raw_only {
            assert!(
                !ProxyLogService::cagg_serves_filters(Some(f)),
                "filter should force the raw path: {f:?}"
            );
        }
    }

    #[test]
    fn test_is_minute_multiple_interval() {
        assert!(ProxyLogService::is_minute_multiple_interval("1 minute"));
        assert!(ProxyLogService::is_minute_multiple_interval("5 minutes"));
        assert!(ProxyLogService::is_minute_multiple_interval("1 hour"));
        assert!(ProxyLogService::is_minute_multiple_interval("15 minutes"));
        assert!(ProxyLogService::is_minute_multiple_interval("1 day"));
        assert!(ProxyLogService::is_minute_multiple_interval("2 weeks"));
        assert!(ProxyLogService::is_minute_multiple_interval("1 month"));
        assert!(ProxyLogService::is_minute_multiple_interval("1 year"));

        assert!(!ProxyLogService::is_minute_multiple_interval("30 seconds"));
        assert!(!ProxyLogService::is_minute_multiple_interval(
            "500 milliseconds"
        ));
        assert!(!ProxyLogService::is_minute_multiple_interval(
            "1 microsecond"
        ));
        assert!(!ProxyLogService::is_minute_multiple_interval(""));
        assert!(!ProxyLogService::is_minute_multiple_interval("garbage"));
    }

    /// Full pipeline against a real TimescaleDB: raw rows → the
    /// `proxy_logs_stats_1m` continuous aggregate (via real-time
    /// aggregation, no manual refresh) → the health-summary and
    /// time-bucket queries. Cross-checks the aggregate-served result
    /// against the raw-table path. Skips gracefully when no test
    /// Postgres is available, per the repo's Docker-test convention.
    #[tokio::test]
    async fn test_stats_served_from_cagg_match_raw_path() {
        use temps_test_utils::TestDatabase;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Test database not available, skipping: {e}");
                return;
            }
        };
        let db = test_db.connection_arc().clone();

        std::env::set_var("TEMPS_GEO_MOCK", "true");
        let geoip = Arc::new(temps_geo::GeoIpService::new().expect("mock GeoIpService for tests"));
        let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
        let service = ProxyLogService::new(db.clone(), ip_service);

        // The migration must have created the aggregate.
        assert!(
            service.stats_cagg_exists().await,
            "proxy_logs_stats_1m must exist after migrations"
        );

        // Parent rows for proxy_logs' project FK.
        for (id, name) in [(1, "cagg-p1"), (2, "cagg-p2"), (3, "cagg-p3")] {
            let stmt = sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO projects (id, name, repo_name, repo_owner, directory, \
                 main_branch, preset, created_at, updated_at, slug) \
                 VALUES ($1, $2, 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), $2)",
                vec![id.into(), name.into()],
            );
            db.execute(stmt).await.expect("insert project row");
        }

        async fn insert_log(
            db: &DatabaseConnection,
            ts: chrono::DateTime<Utc>,
            project_id: i32,
            status: i16,
            rt_ms: i32,
            is_bot: bool,
            is_system_request: bool,
        ) {
            let request_source = if is_system_request {
                "temps_monitor"
            } else {
                "proxy"
            };
            let stmt = sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                r#"INSERT INTO proxy_logs
                    (timestamp, method, path, host, status_code, response_time_ms,
                     request_source, is_system_request, routing_status, project_id,
                     request_id, is_bot, request_size_bytes, response_size_bytes,
                     created_date)
                   VALUES ($1, 'GET', '/', 'test.local', $2, $3, $7, $8,
                           'routed', $4, $5, $6, 100, 200, $9)"#,
                vec![
                    ts.into(),
                    status.into(),
                    rt_ms.into(),
                    project_id.into(),
                    format!("cagg-test-{project_id}-{status}-{rt_ms}-{is_bot}-{is_system_request}")
                        .into(),
                    is_bot.into(),
                    request_source.into(),
                    is_system_request.into(),
                    ts.date_naive().into(),
                ],
            );
            db.execute(stmt).await.expect("insert proxy_logs row");
        }

        // All rows a few minutes in the past: inside the window, and served
        // by real-time aggregation (the refresh policy hasn't materialized
        // them yet — exactly the state right after deploy).
        let ts = Utc::now() - chrono::Duration::minutes(5);
        insert_log(&db, ts, 1, 200, 100, false, false).await;
        insert_log(&db, ts, 1, 404, 50, false, false).await;
        insert_log(&db, ts, 1, 500, 30, false, false).await;
        insert_log(&db, ts, 1, 200, 20, true, false).await; // bot row
        insert_log(&db, ts, 2, 200, 10, false, false).await;
        insert_log(&db, ts, 1, 500, 900, false, true).await; // Temps monitor

        let start = Utc::now() - chrono::Duration::hours(1);
        let end = Utc::now() + chrono::Duration::minutes(1);

        // ── Health summary (aggregate path) ───────────────────────────────
        let health = service
            .get_projects_health_summary(&[1, 2, 3], start, end, None)
            .await
            .expect("health summary");
        assert_eq!(health.len(), 3);

        let p1 = health.iter().find(|h| h.project_id == 1).expect("p1");
        // The dashboard summary excludes Temps' own status checks while still
        // retaining ordinary crawler traffic unless is_bot is requested.
        assert_eq!(p1.total_requests, 4);
        assert_eq!(p1.total_errors, 1); // only the 500 counts (>= 500)
        assert!((p1.avg_response_time_ms - 50.0).abs() < 1e-9); // (100+50+30+20)/4
        assert_eq!(p1.status, "degraded"); // 25% error rate

        let p2 = health.iter().find(|h| h.project_id == 2).expect("p2");
        assert_eq!(p2.total_requests, 1);
        assert_eq!(p2.total_errors, 0);
        assert_eq!(p2.status, "healthy");

        let p3 = health.iter().find(|h| h.project_id == 3).expect("p3");
        assert_eq!(p3.total_requests, 0);
        assert_eq!(p3.status, "unknown");

        // is_bot filter narrows to human traffic.
        let health_human = service
            .get_projects_health_summary(&[1], start, end, Some(false))
            .await
            .expect("health summary human-only");
        assert_eq!(health_human[0].total_requests, 3);
        assert!((health_human[0].avg_response_time_ms - 60.0).abs() < 1e-9);

        // ── Time buckets: aggregate path vs raw path must agree ───────────
        let cagg_filters = StatsFilters {
            project_id: Some(1),
            ..Default::default()
        };
        assert!(ProxyLogService::cagg_serves_filters(Some(&cagg_filters)));
        let via_cagg = service
            .get_time_bucket_stats(start, end, "1 hour".to_string(), Some(cagg_filters))
            .await
            .expect("time buckets via aggregate");

        // Adding `method` makes the filter unrepresentable on the aggregate,
        // forcing the raw path; every inserted row is a GET, so the numbers
        // must be identical.
        let raw_filters = StatsFilters {
            project_id: Some(1),
            method: Some("GET".to_string()),
            ..Default::default()
        };
        assert!(!ProxyLogService::cagg_serves_filters(Some(&raw_filters)));
        let via_raw = service
            .get_time_bucket_stats(start, end, "1 hour".to_string(), Some(raw_filters))
            .await
            .expect("time buckets via raw table");

        let sum = |stats: &[TimeBucketStats]| {
            stats.iter().fold((0i64, 0i64, 0i64, 0i64), |acc, b| {
                (
                    acc.0 + b.request_count,
                    acc.1 + b.error_count,
                    acc.2 + b.total_request_bytes,
                    acc.3 + b.total_response_bytes,
                )
            })
        };
        let (cagg_reqs, cagg_errs, cagg_req_bytes, cagg_resp_bytes) = sum(&via_cagg);
        // Generic time-bucket queries include system traffic unless callers
        // explicitly request synthetic exclusion. This keeps the aggregate
        // and raw backends equivalent; project health summaries above apply
        // their own trusted-system exclusion.
        assert_eq!(cagg_reqs, 5);
        assert_eq!(cagg_errs, 3); // 404 + both 500s
        assert_eq!(cagg_req_bytes, 500);
        assert_eq!(cagg_resp_bytes, 1000);
        assert_eq!(
            sum(&via_raw),
            (cagg_reqs, cagg_errs, cagg_req_bytes, cagg_resp_bytes)
        );

        // The populated bucket carries the same average on both paths.
        let cagg_busy = via_cagg
            .iter()
            .find(|b| b.request_count > 0)
            .expect("populated aggregate bucket");
        let raw_busy = via_raw
            .iter()
            .find(|b| b.request_count > 0)
            .expect("populated raw bucket");
        assert!((cagg_busy.avg_response_time_ms - 220.0).abs() < 1e-9);
        assert!((cagg_busy.avg_response_time_ms - raw_busy.avg_response_time_ms).abs() < 1e-9);

        // Percentiles are computed from raw response_time_ms on both paths
        // ([20, 30, 50, 100, 900] → p50=50, p95=740, p99=868 via percentile_cont).
        assert!((cagg_busy.p50_response_time_ms - 50.0).abs() < 1e-9);
        assert!((cagg_busy.p95_response_time_ms - 740.0).abs() < 1e-9);
        assert!((cagg_busy.p99_response_time_ms - 868.0).abs() < 1e-9);
        assert!((cagg_busy.p50_response_time_ms - raw_busy.p50_response_time_ms).abs() < 1e-9);
        assert!((cagg_busy.p95_response_time_ms - raw_busy.p95_response_time_ms).abs() < 1e-9);
        assert!((cagg_busy.p99_response_time_ms - raw_busy.p99_response_time_ms).abs() < 1e-9);
    }

    /// A `101 Switching Protocols` response (e.g. a WebSocket/SSE upgrade) must
    /// be bucketed as `1xx`, not silently dropped into the `other` catch-all
    /// which the frontend renders identically to an unrecognized/broken
    /// status. Regression test for the AI status-breakdown SQL CASE
    /// statement missing a `1xx` branch. Skips gracefully when no test
    /// Postgres is available, per the repo's Docker-test convention.
    #[tokio::test]
    async fn test_get_ai_status_breakdown_classifies_101_as_1xx() {
        use temps_test_utils::TestDatabase;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(e) => {
                println!("Test database not available, skipping: {e}");
                return;
            }
        };
        let db = test_db.connection_arc().clone();

        std::env::set_var("TEMPS_GEO_MOCK", "true");
        let geoip = Arc::new(temps_geo::GeoIpService::new().expect("mock GeoIpService for tests"));
        let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
        let service = ProxyLogService::new(db.clone(), ip_service);

        let stmt = sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects (id, name, repo_name, repo_owner, directory, \
             main_branch, preset, created_at, updated_at, slug) \
             VALUES (1, 'ai-status-p1', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'ai-status-p1')",
            vec![],
        );
        db.execute(stmt).await.expect("insert project row");

        async fn insert_ai_log(db: &DatabaseConnection, status: i16, request_id: &str) {
            let stmt = sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                r#"INSERT INTO proxy_logs
                    (timestamp, method, path, host, status_code, response_time_ms,
                     request_source, is_system_request, routing_status, project_id,
                     request_id, is_bot, bot_name, request_size_bytes,
                     response_size_bytes, created_date)
                   VALUES (now(), 'GET', '/', 'test.local', $1, 10,
                           'proxy', false, 'routed', 1, $2, true, 'GPTBot', 100, 200,
                           now()::date)"#,
                vec![status.into(), request_id.into()],
            );
            db.execute(stmt).await.expect("insert proxy_logs row");
        }

        insert_ai_log(&db, 101, "ai-status-101").await;
        insert_ai_log(&db, 200, "ai-status-200").await;

        let start = Utc::now() - chrono::Duration::hours(1);
        let end = Utc::now() + chrono::Duration::minutes(1);

        let breakdown = service
            .get_ai_status_breakdown(Some(1), None, start, end)
            .await
            .expect("ai status breakdown");

        let class_1xx = breakdown
            .iter()
            .find(|r| r.status_class == "1xx")
            .expect("101 response must be classified as 1xx, not folded into 'other'");
        assert_eq!(class_1xx.request_count, 1);

        assert!(
            breakdown.iter().all(|r| r.status_class != "other"),
            "no row should fall into the 'other' catch-all: {breakdown:?}"
        );
    }

    #[test]
    fn log_responses_apply_current_header_redaction_to_legacy_rows() {
        use crate::redaction::REDACTED;

        let mut model = sample_proxy_log_model("request-legacy");
        model.request_headers = Some(serde_json::json!({
            "Authorization": "private",
            "X-Api-Key": ["old", "format"],
            "cookie": REDACTED,
            "Accept": "text/html",
        }));
        model.response_headers = Some(serde_json::json!({
            "Set-Cookie": "private",
            "Location": "/callback?code=private&page=2",
            "Content-Type": "text/plain",
        }));
        let response = ProxyLogResponse::from(model);
        let request = response.request_headers.expect("captured request");
        assert_eq!(request["Authorization"], REDACTED);
        assert_eq!(request["X-Api-Key"], REDACTED);
        assert_eq!(request["cookie"], REDACTED);
        assert_eq!(request["Accept"], "text/html");
        let reply = response.response_headers.expect("captured response");
        assert_eq!(reply["Set-Cookie"], REDACTED);
        assert_eq!(reply["Location"], "/callback?code=[REDACTED]&page=2");
        assert_eq!(reply["Content-Type"], "text/plain");
    }

    #[test]
    fn stored_header_conversion_preserves_absent_and_empty_maps() {
        assert_eq!(headers_from_json(None), None);
        assert_eq!(headers_from_json(Some(serde_json::json!([]))), None);
        assert_eq!(
            headers_from_json(Some(serde_json::json!({}))),
            Some(BTreeMap::new())
        );
    }

    fn sample_proxy_log_model(request_id: &str) -> proxy_logs::Model {
        let timestamp = Utc::now();
        proxy_logs::Model {
            id: 1,
            timestamp,
            method: "GET".to_string(),
            path: "/".to_string(),
            query_string: None,
            host: "example.test".to_string(),
            status_code: 200,
            response_time_ms: Some(5),
            request_source: "proxy".to_string(),
            is_system_request: false,
            routing_status: "routed".to_string(),
            project_id: Some(1),
            environment_id: None,
            deployment_id: None,
            container_id: None,
            upstream_host: None,
            error_message: None,
            client_ip: None,
            user_agent: None,
            referrer: None,
            request_id: request_id.to_string(),
            ip_geolocation_id: None,
            browser: None,
            browser_version: None,
            operating_system: None,
            device_type: None,
            is_bot: None,
            bot_name: None,
            request_size_bytes: None,
            response_size_bytes: None,
            cache_status: None,
            request_headers: None,
            response_headers: None,
            created_date: timestamp.date_naive(),
            session_id: None,
            visitor_id: None,
            trace_id: None,
            error_group_id: None,
            shield_verdict: None,
            shield_reasons: None,
            ja4: None,
            ja4_source: None,
        }
    }

    fn service_with_mock_db(db: sea_orm::DatabaseConnection) -> ProxyLogService {
        std::env::set_var("TEMPS_GEO_MOCK", "true");
        let db = Arc::new(db);
        let geoip = Arc::new(temps_geo::GeoIpService::new().expect("mock geoip"));
        let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
        ProxyLogService::new(db, ip_service)
    }

    /// Happy-path smoke test: with a timestamp supplied the lookup takes the
    /// single-query bounded branch and maps the row back. (MockDatabase returns
    /// queued rows regardless of the WHERE clause, so it can't assert the ±1-day
    /// bounds themselves; the bounding is covered structurally by the code and
    /// the overflow test below.)
    #[tokio::test]
    async fn get_by_request_id_with_timestamp_maps_row() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results(vec![vec![sample_proxy_log_model("req-abc")]])
            .into_connection();
        let service = service_with_mock_db(db);

        let found = service
            .get_by_request_id("req-abc", Some(Utc::now()))
            .await
            .expect("lookup succeeds")
            .expect("row found");
        assert_eq!(found.request_id, "req-abc");
    }

    /// A hostile/absurd timestamp (near chrono's max) must not panic on the
    /// `ts + 1 day` overflow — the window saturates instead.
    #[tokio::test]
    async fn get_by_request_id_extreme_timestamp_does_not_panic() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<proxy_logs::Model>::new()])
            .into_connection();
        let service = service_with_mock_db(db);

        let result = service
            .get_by_request_id("req-x", Some(chrono::DateTime::<Utc>::MAX_UTC))
            .await
            .expect("saturating window, no overflow panic");
        assert!(result.is_none());
    }

    /// Without a timestamp the recent uncompressed window is probed first;
    /// only when that misses does the unbounded scan run, so a bare deep-link
    /// still resolves an old row.
    #[tokio::test]
    async fn get_by_request_id_without_timestamp_falls_back_to_unbounded_scan() {
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<proxy_logs::Model>::new(),
                vec![sample_proxy_log_model("req-old")],
            ])
            .into_connection();
        let service = service_with_mock_db(db);

        let found = service
            .get_by_request_id("req-old", None)
            .await
            .expect("lookup succeeds")
            .expect("row found via fallback scan");
        assert_eq!(found.request_id, "req-old");
    }
}
