// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! TimescaleDB (PostgreSQL) implementation of [`ProxyLogStorage`].
//!
//! This is the DEFAULT backend and preserves the exact prior behaviour: every
//! read method delegates to the existing [`ProxyLogService`] query logic, and
//! the write path inserts batches into the `proxy_logs` hypertable as one
//! `jsonb` row array per statement ([`JsonRowsInsert`]), so the SQL text is
//! the same for every batch size.

use std::sync::Arc;
use temps_core::escape::escape_like;

use async_trait::async_trait;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, QueryResult, Statement, TransactionTrait,
    Value,
};
use serde::Serialize;
use std::sync::LazyLock;
use temps_core::UtcDateTime;
use temps_database::{JsonRowsInsert, JsonRowsInsertError};
use temps_entities::proxy_logs;
use tracing::debug;

use super::ProxyLogStorage;
use crate::handler::proxy_logs::ProxyLogsQuery;
use crate::service::proxy_log_service::{
    AiAgentBreakdownRow, AiAgentTimelineRow, AiPageBreakdownRow, AiStatusBreakdownRow,
    AiTimelineGroupBy, CreateProxyLogRequest, ProjectHealthSummary, ProxyLogService,
    ProxyLogServiceError, StatsFilters, TimeBucketStats,
};
use crate::traffic_aggregation::{
    TrafficAggregationRequest, TrafficAggregationResponse, TrafficAggregationRow, TrafficDimension,
    TrafficDimensionValue, TrafficFilter, TrafficFilterOperator, TrafficMetric,
    TrafficMetricValues, TrafficOrderField, TrafficSortDirection,
};

/// Rows per INSERT statement. Every statement binds the same three
/// parameters whatever its size; this bounds how large one message to the
/// database (and the JSON document built for it) can get.
const TIMESCALE_ROWS_PER_INSERT: usize = 1_000;

/// Run inside each access-log batch transaction: see `write_batch`.
const ACCESS_LOG_ASYNC_COMMIT: &str = "SET LOCAL synchronous_commit = off";

/// The exact column list (and order) used by the prior `batch_insert`. Kept
/// verbatim so the INSERT is byte-for-byte identical to the original hard-coded
/// path. NOTE: `trace_id` and `error_group_id` are intentionally omitted here to
/// match the original behaviour (they exist on the entity but were never written
/// by the batch path).
const INSERT_COLUMNS: [&str; 39] = [
    "timestamp",
    "method",
    "path",
    "query_string",
    "host",
    "status_code",
    "response_time_ms",
    "request_source",
    "is_system_request",
    "routing_status",
    "project_id",
    "environment_id",
    "deployment_id",
    "session_id",
    "visitor_id",
    "container_id",
    "upstream_host",
    "error_message",
    "client_ip",
    "user_agent",
    "referrer",
    "request_id",
    "ip_geolocation_id",
    "browser",
    "browser_version",
    "operating_system",
    "device_type",
    "is_bot",
    "bot_name",
    "request_size_bytes",
    "response_size_bytes",
    "cache_status",
    "request_headers",
    "response_headers",
    "created_date",
    "shield_verdict",
    "shield_reasons",
    "ja4",
    "ja4_source",
];

/// Columns set once per statement rather than per row.
const SHARED_COLUMNS: [&str; 2] = ["timestamp", "created_date"];

/// The batch INSERT: one SQL text for every batch size, so each pooled
/// connection prepares and caches it once (see [`JsonRowsInsert`]). Every
/// column in [`INSERT_COLUMNS`] is written, the shared ones as parameters and
/// the rest from [`ProxyLogRow`] objects.
static PROXY_LOG_INSERT: LazyLock<Result<JsonRowsInsert, JsonRowsInsertError>> =
    LazyLock::new(|| {
        let row_columns: Vec<&str> = INSERT_COLUMNS
            .iter()
            .copied()
            .filter(|column| !SHARED_COLUMNS.contains(column))
            .collect();
        JsonRowsInsert::new("proxy_logs", &SHARED_COLUMNS, &row_columns)
    });

/// One `proxy_logs` row as sent to the database, keyed by column name. Its
/// fields are exactly [`INSERT_COLUMNS`] minus [`SHARED_COLUMNS`]
/// (`row_fields_are_the_insert_columns` keeps them in step).
#[derive(Serialize)]
struct ProxyLogRow<'a> {
    method: &'a str,
    path: &'a str,
    query_string: Option<&'a str>,
    host: &'a str,
    status_code: i16,
    response_time_ms: Option<i32>,
    request_source: &'a str,
    is_system_request: bool,
    routing_status: &'a str,
    project_id: Option<i32>,
    environment_id: Option<i32>,
    deployment_id: Option<i32>,
    session_id: Option<i32>,
    visitor_id: Option<i32>,
    container_id: Option<&'a str>,
    upstream_host: Option<&'a str>,
    error_message: Option<&'a str>,
    client_ip: Option<&'a str>,
    user_agent: Option<&'a str>,
    referrer: Option<&'a str>,
    request_id: &'a str,
    ip_geolocation_id: Option<i32>,
    browser: Option<&'a str>,
    browser_version: Option<&'a str>,
    operating_system: Option<&'a str>,
    device_type: Option<&'a str>,
    is_bot: Option<bool>,
    bot_name: Option<&'a str>,
    request_size_bytes: Option<i64>,
    response_size_bytes: Option<i64>,
    cache_status: Option<&'a str>,
    request_headers: Option<&'a serde_json::Value>,
    response_headers: Option<&'a serde_json::Value>,
    shield_verdict: Option<&'a str>,
    shield_reasons: Option<serde_json::Value>,
    ja4: Option<&'a str>,
    ja4_source: Option<&'a str>,
}

impl<'a> From<&'a CreateProxyLogRequest> for ProxyLogRow<'a> {
    fn from(entry: &'a CreateProxyLogRequest) -> Self {
        Self {
            method: &entry.method,
            path: &entry.path,
            query_string: entry.query_string.as_deref(),
            host: &entry.host,
            status_code: entry.status_code,
            response_time_ms: entry.response_time_ms,
            request_source: &entry.request_source,
            is_system_request: entry.is_system_request,
            routing_status: &entry.routing_status,
            project_id: entry.project_id,
            environment_id: entry.environment_id,
            deployment_id: entry.deployment_id,
            session_id: entry.session_id,
            visitor_id: entry.visitor_id,
            container_id: entry.container_id.as_deref(),
            upstream_host: entry.upstream_host.as_deref(),
            error_message: entry.error_message.as_deref(),
            client_ip: entry.client_ip.as_deref(),
            user_agent: entry.user_agent.as_deref(),
            referrer: entry.referrer.as_deref(),
            request_id: &entry.request_id,
            ip_geolocation_id: entry.ip_geolocation_id,
            browser: entry.browser.as_deref(),
            browser_version: entry.browser_version.as_deref(),
            operating_system: entry.operating_system.as_deref(),
            device_type: entry.device_type.as_deref(),
            is_bot: entry.is_bot,
            bot_name: entry.bot_name.as_deref(),
            request_size_bytes: entry.request_size_bytes,
            response_size_bytes: entry.response_size_bytes,
            cache_status: entry.cache_status.as_deref(),
            request_headers: entry.request_headers.as_ref(),
            response_headers: entry.response_headers.as_ref(),
            shield_verdict: entry.shield_verdict.as_deref(),
            shield_reasons: crate::service::proxy_log_service::shield_reasons_to_json(
                &entry.shield_reasons,
            ),
            ja4: entry.ja4.as_deref(),
            ja4_source: entry.ja4_source.as_deref(),
        }
    }
}

/// Foreign-key parents a row of `proxy_logs` pins with `FOR KEY SHARE` while
/// the INSERT runs, in the order they are compared: project, environment,
/// deployment, then the per-visitor rows. `None` sorts first, consistently.
type ParentKey = (
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
);

fn parent_key(entry: &CreateProxyLogRequest) -> ParentKey {
    (
        entry.project_id,
        entry.environment_id,
        entry.deployment_id,
        entry.session_id,
        entry.visitor_id,
        entry.ip_geolocation_id,
    )
}

/// Indices of `entries` in the order their rows must be inserted.
///
/// Each inserted row makes Postgres run one `SELECT 1 FROM <parent> WHERE id =
/// $n FOR KEY SHARE` per foreign key, in row order, and hold every lock until
/// the statement ends. Those keys are `request_sessions`, `visitor` and
/// `ip_geolocations`; the project, environment and deployment ones were
/// dropped so a project delete no longer cascades into the log, and an edit
/// of those rows no longer contends with log writes at all. A batch in
/// request-arrival order therefore pins sessions, visitors and addresses in
/// an arbitrary, per-batch order. Any transaction that takes a stronger lock
/// on two of those rows in a different order can then close a lock cycle with
/// the batch: Postgres aborts the batch with `40P01 deadlock detected` and
/// the whole batch was lost (issue #1425).
///
/// Sorting by the parent key gives every batch -- from this process, another
/// proxy node, or the next flush -- one consistent lock order for any given
/// set of parents, which removes most of the batch-against-batch cycles. The
/// leading project/environment/deployment components no longer take locks;
/// they only group rows, so session ids are not globally ascending across
/// rows and the sort narrows the window rather than closing it. The sort is
/// stable, so rows that share all parents keep their arrival order. What
/// remains, including an unrelated transaction taking its own locks in the
/// opposite order, cannot be fixed from here and is covered by the bounded
/// retry in `ProxyLogBatchWriter`.
pub(crate) fn fk_lock_order(entries: &[CreateProxyLogRequest]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&index| parent_key(&entries[index]));
    order
}

/// TimescaleDB-backed proxy log storage.
///
/// Holds the same primitives the prior code used (`db` + `ip_service`) and an
/// internal [`ProxyLogService`] used purely to relay read queries — that struct
/// is a thin wrapper over the same two `Arc`s, so this introduces no extra
/// connections or state. Writes are performed directly here via the original
/// multi-row INSERT.
pub struct TimescaleDbProxyLogStore {
    db: Arc<DatabaseConnection>,
    /// Internal relay used to dispatch read queries to the unchanged
    /// `ProxyLogService` implementation. Cheap to hold (two `Arc` clones).
    reader: ProxyLogService,
}

impl TimescaleDbProxyLogStore {
    pub fn new(db: Arc<DatabaseConnection>, ip_service: Arc<temps_geo::IpAddressService>) -> Self {
        let reader = ProxyLogService::new(db.clone(), ip_service);
        Self { db, reader }
    }

    #[cfg(test)]
    /// Multi-row batch INSERT, identical to the original
    /// `ProxyLogBatchWriter::batch_insert` except that rows are inserted in
    /// [`fk_lock_order`] rather than arrival order. Entries are expected to be
    /// already enriched by the caller.
    async fn batch_insert(&self, entries: &[CreateProxyLogRequest]) -> Result<(), sea_orm::DbErr> {
        self.insert_in_order(entries, fk_lock_order(entries)).await
    }

    #[cfg(test)]
    /// Insert `entries` as one statement, rows in the order given by `order`
    /// (indices into `entries`). One statement means one implicit transaction:
    /// the batch lands whole or not at all, which is what makes re-running it
    /// after a deadlock safe.
    pub(crate) async fn insert_in_order(
        &self,
        entries: &[CreateProxyLogRequest],
        order: Vec<usize>,
    ) -> Result<(), sea_orm::DbErr> {
        insert_rows(self.db.as_ref(), entries, &order).await
    }
}

/// One `INSERT` of `entries[order[..]]`, rows in that order, on `conn` (the
/// pool, or a transaction that groups several of these).
async fn insert_rows<C: ConnectionTrait>(
    conn: &C,
    entries: &[CreateProxyLogRequest],
    order: &[usize],
) -> Result<(), sea_orm::DbErr> {
    if order.is_empty() {
        return Ok(());
    }
    let insert = PROXY_LOG_INSERT.as_ref().map_err(|error| {
        sea_orm::DbErr::Custom(format!("proxy log INSERT could not be built: {error}"))
    })?;
    let rows: Vec<ProxyLogRow<'_>> = order
        .iter()
        .map(|&index| ProxyLogRow::from(&entries[index]))
        .collect();
    let now = chrono::Utc::now();
    let statement = insert
        .statement(vec![now.into(), now.date_naive().into()], &rows)
        .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?;
    conn.execute(statement).await?;

    debug!("Batch inserted {} proxy log entries", order.len());
    Ok(())
}

#[async_trait]
impl ProxyLogStorage for TimescaleDbProxyLogStore {
    async fn write_batch(
        &self,
        entries: &[CreateProxyLogRequest],
    ) -> Result<(), ProxyLogServiceError> {
        if entries.is_empty() {
            return Ok(());
        }
        // Postgres caps a statement at 65 535 bind parameters, so a large
        // batch takes several INSERT statements. They share one transaction: the
        // writer retries the *whole* batch after a deadlock, and a chunk
        // committed before a later one failed would be inserted twice. The
        // lock order is computed over the whole batch so every chunk keeps
        // taking parent locks in the same global order.
        let order = fk_lock_order(entries);
        let transaction = self.db.begin().await?;
        // Access-log rows are telemetry, written in bulk. Waiting for each
        // commit's WAL flush made the inserts wait on the disk (WalSync)
        // rather than on Postgres, and capped how many requests per second
        // reach the log. With this off, a crash of the database host can lose
        // the last fraction of a second of access-log rows (never a partial
        // batch, never another table's data); every other write keeps the
        // server's setting, because SET LOCAL ends with this transaction.
        transaction
            .execute_unprepared(ACCESS_LOG_ASYNC_COMMIT)
            .await?;
        for chunk in order.chunks(TIMESCALE_ROWS_PER_INSERT) {
            insert_rows(&transaction, entries, chunk).await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    async fn aggregate_traffic(
        &self,
        project_id: i32,
        request: TrafficAggregationRequest,
    ) -> Result<TrafficAggregationResponse, ProxyLogServiceError> {
        request.validate()?;
        let (sql, values, count_sql) = build_traffic_query(project_id, &request)?;
        let count_values = values.clone();
        let transaction = self.db.begin().await?;
        transaction
            .execute(Statement::from_string(
                DatabaseBackend::Postgres,
                "SET LOCAL statement_timeout = '15s'".to_string(),
            ))
            .await?;
        let rows = transaction
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                values,
            ))
            .await?;
        let empty_page_total = if rows.is_empty() {
            let row = transaction
                .query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    count_sql,
                    count_values,
                ))
                .await?;
            row.map(|row| row.try_get::<i64>("", "total_groups"))
                .transpose()?
                .map(|value| value.max(0) as u64)
        } else {
            None
        };
        transaction.commit().await?;
        let mut response = traffic_response_from_rows(&request, rows)?;
        if let Some(total_groups) = empty_page_total {
            response.total_groups = total_groups;
            response.total_pages = total_groups.div_ceil(request.page_size);
        }
        Ok(response)
    }

    async fn list_with_filters(
        &self,
        start_date: Option<UtcDateTime>,
        end_date: Option<UtcDateTime>,
        filters: ProxyLogsQuery,
        page: u64,
        page_size: u64,
    ) -> Result<(Vec<proxy_logs::Model>, u64), ProxyLogServiceError> {
        self.reader
            .list_with_filters(start_date, end_date, filters, page, page_size)
            .await
    }

    async fn list_page(
        &self,
        start_date: Option<UtcDateTime>,
        end_date: Option<UtcDateTime>,
        filters: ProxyLogsQuery,
        limit: u64,
    ) -> Result<Vec<proxy_logs::Model>, ProxyLogServiceError> {
        self.reader
            .list_page(start_date, end_date, filters, limit)
            .await
    }

    async fn get_by_id(
        &self,
        id: i32,
        timestamp: Option<UtcDateTime>,
    ) -> Result<Option<proxy_logs::Model>, ProxyLogServiceError> {
        self.reader.get_by_id(id, timestamp).await
    }

    async fn get_by_request_id(
        &self,
        request_id: &str,
        timestamp: Option<UtcDateTime>,
    ) -> Result<Option<proxy_logs::Model>, ProxyLogServiceError> {
        self.reader.get_by_request_id(request_id, timestamp).await
    }

    async fn get_today_count(
        &self,
        filters: Option<StatsFilters>,
    ) -> Result<i64, ProxyLogServiceError> {
        self.reader.get_today_count(filters).await
    }

    async fn get_time_bucket_stats(
        &self,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        bucket_interval: String,
        filters: Option<StatsFilters>,
    ) -> Result<Vec<TimeBucketStats>, ProxyLogServiceError> {
        self.reader
            .get_time_bucket_stats(start_time, end_time, bucket_interval, filters)
            .await
    }

    async fn get_projects_health_summary(
        &self,
        project_ids: &[i32],
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        is_bot: Option<bool>,
    ) -> Result<Vec<ProjectHealthSummary>, ProxyLogServiceError> {
        self.reader
            .get_projects_health_summary(project_ids, start_time, end_time, is_bot)
            .await
    }

    async fn get_ai_agent_breakdown(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        path: Option<String>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        limit: u64,
    ) -> Result<Vec<AiAgentBreakdownRow>, ProxyLogServiceError> {
        self.reader
            .get_ai_agent_breakdown(
                project_id,
                environment_id,
                path,
                start_time,
                end_time,
                limit,
            )
            .await
    }

    async fn get_ai_page_breakdown(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        path: Option<String>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        limit: u64,
    ) -> Result<Vec<AiPageBreakdownRow>, ProxyLogServiceError> {
        self.reader
            .get_ai_page_breakdown(
                project_id,
                environment_id,
                path,
                start_time,
                end_time,
                limit,
            )
            .await
    }

    async fn get_ai_agent_timeline(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
        bucket_interval: String,
        group_by: AiTimelineGroupBy,
    ) -> Result<Vec<AiAgentTimelineRow>, ProxyLogServiceError> {
        self.reader
            .get_ai_agent_timeline(
                project_id,
                environment_id,
                start_time,
                end_time,
                bucket_interval,
                group_by,
            )
            .await
    }

    async fn get_ai_status_breakdown(
        &self,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        start_time: UtcDateTime,
        end_time: UtcDateTime,
    ) -> Result<Vec<AiStatusBreakdownRow>, ProxyLogServiceError> {
        self.reader
            .get_ai_status_breakdown(project_id, environment_id, start_time, end_time)
            .await
    }
}

fn pg_dimension_expression(dimension: TrafficDimension) -> &'static str {
    match dimension {
        TrafficDimension::ClientIp => "NULLIF(client_ip, '')",
        TrafficDimension::Method => "method",
        TrafficDimension::Path => "path",
        TrafficDimension::Host => "host",
        TrafficDimension::StatusCode => "status_code",
        TrafficDimension::StatusClass => {
            "CASE WHEN status_code BETWEEN 100 AND 599 THEN (status_code / 100)::text || 'xx' ELSE 'other' END"
        }
        TrafficDimension::EnvironmentId => "environment_id",
        TrafficDimension::DeploymentId => "deployment_id",
        TrafficDimension::RequestSource => "request_source",
        TrafficDimension::IsBot => "is_bot",
        TrafficDimension::Browser => "NULLIF(browser, '')",
        TrafficDimension::OperatingSystem => "NULLIF(operating_system, '')",
        TrafficDimension::DeviceType => "NULLIF(device_type, '')",
        TrafficDimension::CacheStatus => "NULLIF(cache_status, '')",
        TrafficDimension::Referrer => "NULLIF(referrer, '')",
    }
}

fn metric_alias(metric: TrafficMetric) -> &'static str {
    match metric {
        TrafficMetric::Requests => "requests",
        TrafficMetric::Errors => "errors",
        TrafficMetric::ErrorRate => "error_rate",
        TrafficMetric::LatencyAvg => "latency_avg_ms",
        TrafficMetric::LatencyMin => "latency_min_ms",
        TrafficMetric::LatencyMax => "latency_max_ms",
        TrafficMetric::LatencyP50 => "latency_p50_ms",
        TrafficMetric::LatencyP95 => "latency_p95_ms",
        TrafficMetric::LatencyP99 => "latency_p99_ms",
        TrafficMetric::UniqueIps => "unique_ips",
        TrafficMetric::UniquePaths => "unique_paths",
        TrafficMetric::BotRequests => "bot_requests",
        TrafficMetric::RobotsTxtRequests => "robots_txt_requests",
        TrafficMetric::LastSeen => "last_seen",
    }
}

fn pg_metric_expression(metric: TrafficMetric) -> &'static str {
    match metric {
        TrafficMetric::Requests => "COUNT(*)::bigint",
        TrafficMetric::Errors => "COUNT(*) FILTER (WHERE status_code >= 400)::bigint",
        TrafficMetric::ErrorRate => {
            "COUNT(*) FILTER (WHERE status_code >= 400)::double precision / NULLIF(COUNT(*), 0)::double precision"
        }
        TrafficMetric::LatencyAvg => "AVG(response_time_ms::double precision)",
        TrafficMetric::LatencyMin => "MIN(response_time_ms)::double precision",
        TrafficMetric::LatencyMax => "MAX(response_time_ms)::double precision",
        TrafficMetric::LatencyP50 => {
            "PERCENTILE_CONT(0.50) WITHIN GROUP (ORDER BY response_time_ms) FILTER (WHERE response_time_ms IS NOT NULL)"
        }
        TrafficMetric::LatencyP95 => {
            "PERCENTILE_CONT(0.95) WITHIN GROUP (ORDER BY response_time_ms) FILTER (WHERE response_time_ms IS NOT NULL)"
        }
        TrafficMetric::LatencyP99 => {
            "PERCENTILE_CONT(0.99) WITHIN GROUP (ORDER BY response_time_ms) FILTER (WHERE response_time_ms IS NOT NULL)"
        }
        TrafficMetric::UniqueIps => "COUNT(DISTINCT NULLIF(client_ip, ''))::bigint",
        TrafficMetric::UniquePaths => "COUNT(DISTINCT path)::bigint",
        TrafficMetric::BotRequests => "COUNT(*) FILTER (WHERE is_bot IS TRUE)::bigint",
        TrafficMetric::RobotsTxtRequests => {
            "COUNT(*) FILTER (WHERE path = '/robots.txt')::bigint"
        }
        TrafficMetric::LastSeen => "MAX(timestamp)",
    }
}

fn null_metric_expression(metric: TrafficMetric) -> &'static str {
    match metric {
        TrafficMetric::Requests
        | TrafficMetric::Errors
        | TrafficMetric::UniqueIps
        | TrafficMetric::UniquePaths
        | TrafficMetric::BotRequests
        | TrafficMetric::RobotsTxtRequests => "NULL::bigint",
        TrafficMetric::LastSeen => "NULL::timestamptz",
        _ => "NULL::double precision",
    }
}

fn bind_filter_value(
    dimension: TrafficDimension,
    raw: &str,
) -> Result<Value, ProxyLogServiceError> {
    match dimension {
        TrafficDimension::StatusCode => raw.parse::<i16>().map(Value::from).map_err(|_| {
            ProxyLogServiceError::InvalidFilter(format!(
                "status_code filter value '{raw}' is not a valid HTTP status"
            ))
        }),
        TrafficDimension::EnvironmentId | TrafficDimension::DeploymentId => {
            raw.parse::<i32>().map(Value::from).map_err(|_| {
                ProxyLogServiceError::InvalidFilter(format!(
                    "{} filter value '{raw}' is not a valid integer",
                    dimension.api_name()
                ))
            })
        }
        TrafficDimension::IsBot => raw.parse::<bool>().map(Value::from).map_err(|_| {
            ProxyLogServiceError::InvalidFilter(format!(
                "is_bot filter value '{raw}' must be true or false"
            ))
        }),
        _ => Ok(raw.to_owned().into()),
    }
}

fn append_pg_filter(
    filter: &TrafficFilter,
    conditions: &mut Vec<String>,
    values: &mut Vec<Value>,
) -> Result<(), ProxyLogServiceError> {
    let expression = pg_dimension_expression(filter.dimension);
    let mut push_value = |raw: &str| -> Result<String, ProxyLogServiceError> {
        values.push(bind_filter_value(filter.dimension, raw)?);
        Ok(format!("${}", values.len()))
    };

    let condition = match filter.operator {
        TrafficFilterOperator::Eq | TrafficFilterOperator::NotEq => {
            let placeholder = push_value(&filter.values[0])?;
            let operator = if filter.operator == TrafficFilterOperator::Eq {
                "="
            } else {
                "<>"
            };
            format!("{expression} {operator} {placeholder}")
        }
        TrafficFilterOperator::Contains | TrafficFilterOperator::StartsWith => {
            let escaped = escape_like(&filter.values[0]);
            let pattern = if filter.operator == TrafficFilterOperator::Contains {
                format!("%{escaped}%")
            } else {
                format!("{escaped}%")
            };
            let placeholder = push_value(&pattern)?;
            format!("CAST({expression} AS TEXT) ILIKE {placeholder} ESCAPE '\\'")
        }
        TrafficFilterOperator::In => {
            let placeholders = filter
                .values
                .iter()
                .map(|raw| push_value(raw))
                .collect::<Result<Vec<_>, _>>()?;
            format!("{expression} IN ({})", placeholders.join(", "))
        }
    };
    conditions.push(condition);
    Ok(())
}

fn build_traffic_query(
    project_id: i32,
    request: &TrafficAggregationRequest,
) -> Result<(String, Vec<Value>, String), ProxyLogServiceError> {
    let mut values = vec![
        project_id.into(),
        request.start_time.into(),
        request.end_time.into(),
    ];
    let mut conditions = vec![
        "project_id = $1".to_string(),
        "timestamp >= $2".to_string(),
        "timestamp < $3".to_string(),
    ];
    if let Some(environment_id) = request.environment_id {
        values.push(environment_id.into());
        conditions.push(format!("environment_id = ${}", values.len()));
    }
    if !request.include_synthetic {
        conditions.push("request_source <> 'temps_monitor'".to_string());
        // Covers rows written before monitor traffic was classified at ingest.
        conditions.push("COALESCE(user_agent, '') NOT LIKE 'Temps-Status-Monitor/%'".to_string());
    }
    for filter in &request.filters {
        append_pg_filter(filter, &mut conditions, &mut values)?;
    }

    let mut dimension_selects = Vec::with_capacity(4);
    let mut groups = Vec::with_capacity(request.dimensions.len());
    for index in 0..4 {
        if let Some(dimension) = request.dimensions.get(index).copied() {
            let expression = pg_dimension_expression(dimension);
            dimension_selects.push(format!("CAST({expression} AS TEXT) AS d{index}"));
            groups.push(expression);
        } else {
            dimension_selects.push(format!("NULL::text AS d{index}"));
        }
    }

    let all_metrics = [
        TrafficMetric::Requests,
        TrafficMetric::Errors,
        TrafficMetric::ErrorRate,
        TrafficMetric::LatencyAvg,
        TrafficMetric::LatencyMin,
        TrafficMetric::LatencyMax,
        TrafficMetric::LatencyP50,
        TrafficMetric::LatencyP95,
        TrafficMetric::LatencyP99,
        TrafficMetric::UniqueIps,
        TrafficMetric::UniquePaths,
        TrafficMetric::BotRequests,
        TrafficMetric::RobotsTxtRequests,
        TrafficMetric::LastSeen,
    ];
    let metric_selects = all_metrics.map(|metric| {
        let expression = if request.metrics.contains(&metric) {
            pg_metric_expression(metric)
        } else {
            null_metric_expression(metric)
        };
        format!("{expression} AS {}", metric_alias(metric))
    });

    let mut orders = request
        .order_by
        .iter()
        .map(|order| {
            let field = match order.field {
                TrafficOrderField::Dimension(dimension) => {
                    let index = request
                        .dimensions
                        .iter()
                        .position(|candidate| *candidate == dimension)
                        .unwrap_or(0);
                    format!("d{index}")
                }
                TrafficOrderField::Metric(metric) => metric_alias(metric).to_string(),
            };
            let direction = match order.direction {
                TrafficSortDirection::Asc => "ASC",
                TrafficSortDirection::Desc => "DESC",
            };
            format!("{field} {direction} NULLS LAST")
        })
        .collect::<Vec<_>>();
    if orders.is_empty() {
        let metric = request
            .metrics
            .first()
            .copied()
            .unwrap_or(TrafficMetric::Requests);
        orders.push(format!("{} DESC NULLS LAST", metric_alias(metric)));
    }
    for index in 0..request.dimensions.len() {
        let prefix = format!("d{index} ");
        if !orders.iter().any(|order| order.starts_with(&prefix)) {
            orders.push(format!("d{index} ASC NULLS LAST"));
        }
    }
    let order = orders.join(", ");
    let offset = (request.page - 1).saturating_mul(request.page_size);
    let selects = dimension_selects
        .into_iter()
        .chain(metric_selects)
        .collect::<Vec<_>>()
        .join(",\n                ");
    let sql = format!(
        "SELECT {selects}, COUNT(*) OVER()::bigint AS total_groups\n\
         FROM proxy_logs\n\
         WHERE {conditions}\n\
         {group_by}\n\
         ORDER BY {order}\n\
         LIMIT {limit} OFFSET {offset}",
        conditions = conditions.join(" AND "),
        group_by = if groups.is_empty() {
            String::new()
        } else {
            format!("GROUP BY {}", groups.join(", "))
        },
        limit = request.page_size,
    );
    let count_sql = if groups.is_empty() {
        "SELECT 1::bigint AS total_groups".to_string()
    } else {
        format!(
            "SELECT COUNT(*)::bigint AS total_groups FROM (SELECT 1 FROM proxy_logs WHERE {conditions} GROUP BY {groups}) grouped",
            conditions = conditions.join(" AND "),
            groups = groups.join(", "),
        )
    };
    Ok((sql, values, count_sql))
}

fn traffic_response_from_rows(
    request: &TrafficAggregationRequest,
    rows: Vec<QueryResult>,
) -> Result<TrafficAggregationResponse, ProxyLogServiceError> {
    let total_groups = rows
        .first()
        .map(|row| row.try_get::<i64>("", "total_groups"))
        .transpose()?
        .unwrap_or(0)
        .max(0) as u64;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let mut dimensions = Vec::with_capacity(request.dimensions.len());
        for (index, dimension) in request.dimensions.iter().copied().enumerate() {
            dimensions.push(TrafficDimensionValue {
                dimension,
                value: row.try_get("", &format!("d{index}"))?,
            });
        }
        result.push(TrafficAggregationRow {
            dimensions,
            metrics: TrafficMetricValues {
                requests: row.try_get("", "requests")?,
                errors: row.try_get("", "errors")?,
                error_rate: row.try_get("", "error_rate")?,
                latency_avg_ms: row.try_get("", "latency_avg_ms")?,
                latency_min_ms: row.try_get("", "latency_min_ms")?,
                latency_max_ms: row.try_get("", "latency_max_ms")?,
                latency_p50_ms: row.try_get("", "latency_p50_ms")?,
                latency_p95_ms: row.try_get("", "latency_p95_ms")?,
                latency_p99_ms: row.try_get("", "latency_p99_ms")?,
                unique_ips: row.try_get("", "unique_ips")?,
                unique_paths: row.try_get("", "unique_paths")?,
                bot_requests: row.try_get("", "bot_requests")?,
                robots_txt_requests: row.try_get("", "robots_txt_requests")?,
                last_seen: row.try_get("", "last_seen")?,
            },
        });
    }
    let total_pages = total_groups.div_ceil(request.page_size);
    Ok(TrafficAggregationResponse {
        rows: result,
        total_groups,
        page: request.page,
        page_size: request.page_size,
        total_pages,
        dimensions: request.dimensions.clone(),
        metrics: request.metrics.clone(),
        synthetic_excluded: !request.include_synthetic,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traffic_aggregation::TrafficOrderBy;
    use chrono::Utc;

    fn make_store() -> TimescaleDbProxyLogStore {
        unsafe { std::env::set_var("TEMPS_GEO_MOCK", "true") };
        let db = Arc::new(DatabaseConnection::default());
        let geoip =
            Arc::new(temps_geo::GeoIpService::new().expect("Failed to create mock GeoIpService"));
        let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
        TimescaleDbProxyLogStore::new(db, ip_service)
    }

    // The batch commits without waiting for its WAL flush, and only that
    // transaction does: SET LOCAL runs inside it, before the inserts.
    #[tokio::test]
    async fn access_log_batches_commit_without_waiting_for_the_wal_flush() {
        use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
        let exec = || MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_exec_results([exec(), exec()])
                .into_connection(),
        );
        unsafe { std::env::set_var("TEMPS_GEO_MOCK", "true") };
        let geoip =
            Arc::new(temps_geo::GeoIpService::new().expect("Failed to create mock GeoIpService"));
        let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
        let store = TimescaleDbProxyLogStore::new(db.clone(), ip_service.clone());

        store
            .write_batch(&[entry_with_parents("req-1", Some(1), Some(1), Some(1))])
            .await
            .expect("the batch is written");
        drop((store, ip_service));

        let db = Arc::try_unwrap(db).expect("only the test holds the connection");
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 1, "one transaction per batch: {log:?}");
        let statements = format!("{:?}", log[0]);
        let set_local = statements
            .find("SET LOCAL synchronous_commit = off")
            .expect("the transaction turns off its own commit wait");
        let insert = statements
            .find("INSERT INTO")
            .expect("the transaction inserts the batch");
        assert!(
            set_local < insert,
            "SET LOCAL must precede the insert: {statements}"
        );
    }

    #[tokio::test]
    async fn test_batch_insert_empty_is_noop() {
        let store = make_store();
        // Empty batch must short-circuit without touching the (disconnected) db.
        let result = store.batch_insert(&[]).await;
        assert!(result.is_ok());
    }

    fn entry_with_parents(
        request_id: &str,
        project_id: Option<i32>,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
    ) -> CreateProxyLogRequest {
        CreateProxyLogRequest {
            method: "GET".to_string(),
            path: "/".to_string(),
            query_string: None,
            host: "app.example.test".to_string(),
            status_code: 200,
            response_time_ms: Some(1),
            request_source: "proxy".to_string(),
            is_system_request: false,
            routing_status: "routed".to_string(),
            project_id,
            environment_id,
            deployment_id,
            session_id: None,
            visitor_id: None,
            visitor_uuid: None,
            session_uuid: None,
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
            trace_id: None,
            error_group_id: None,
            shield_verdict: None,
            shield_reasons: Vec::new(),
            ja4: None,
            ja4_source: None,
        }
    }

    fn ordered_request_ids(entries: &[CreateProxyLogRequest]) -> Vec<&str> {
        fk_lock_order(entries)
            .into_iter()
            .map(|index| entries[index].request_id.as_str())
            .collect()
    }

    #[test]
    fn fk_lock_order_sorts_by_project_then_environment_then_deployment() {
        let entries = vec![
            entry_with_parents("e2-d9", Some(1), Some(2), Some(9)),
            entry_with_parents("p2", Some(2), Some(1), Some(1)),
            entry_with_parents("e1-d5", Some(1), Some(1), Some(5)),
            entry_with_parents("e2-d3", Some(1), Some(2), Some(3)),
        ];
        assert_eq!(
            ordered_request_ids(&entries),
            vec!["e1-d5", "e2-d3", "e2-d9", "p2"]
        );
    }

    #[test]
    fn fk_lock_order_is_independent_of_arrival_order() {
        // Two batches holding the same rows in opposite arrival order must lock
        // the parents in the same sequence; that is the whole point.
        let forward = vec![
            entry_with_parents("a", Some(1), Some(1), Some(1)),
            entry_with_parents("b", Some(1), Some(2), Some(2)),
            entry_with_parents("c", Some(2), Some(3), Some(3)),
        ];
        let reversed: Vec<CreateProxyLogRequest> = forward.iter().rev().cloned().collect();
        assert_eq!(
            ordered_request_ids(&forward),
            ordered_request_ids(&reversed)
        );
    }

    #[test]
    fn fk_lock_order_puts_unrouted_rows_first_and_keeps_arrival_order_on_ties() {
        let entries = vec![
            entry_with_parents("routed", Some(4), Some(4), Some(4)),
            entry_with_parents("unrouted-1", None, None, None),
            entry_with_parents("project-only", Some(4), None, None),
            entry_with_parents("unrouted-2", None, None, None),
        ];
        assert_eq!(
            ordered_request_ids(&entries),
            vec!["unrouted-1", "unrouted-2", "project-only", "routed"]
        );
    }

    #[test]
    fn fk_lock_order_covers_every_row_exactly_once() {
        let entries: Vec<CreateProxyLogRequest> = (0..50)
            .map(|i| entry_with_parents(&format!("r{i}"), Some(i % 3), Some(i % 7), Some(i % 5)))
            .collect();
        let mut order = fk_lock_order(&entries);
        order.sort_unstable();
        assert_eq!(order, (0..entries.len()).collect::<Vec<_>>());
        assert!(fk_lock_order(&[]).is_empty());
    }

    #[test]
    fn test_insert_columns_are_39() {
        // Regression guard: the prior batch_insert wrote exactly 35 columns;
        // Shield's verdict and reasons and the JA4 and its source (ADR 066)
        // make 39. trace_id / error_group_id are intentionally excluded.
        assert_eq!(INSERT_COLUMNS.len(), 39);
        assert!(!INSERT_COLUMNS.contains(&"trace_id"));
        assert!(!INSERT_COLUMNS.contains(&"error_group_id"));
        assert!(!INSERT_COLUMNS.contains(&"id"));
    }

    /// Every serialized row carries exactly the per-row columns, so the row
    /// struct and the column list cannot drift apart.
    #[test]
    fn row_fields_are_the_insert_columns() {
        let entry = entry_with_parents("cols", Some(1), Some(2), Some(3));
        let row = serde_json::to_value(ProxyLogRow::from(&entry)).unwrap();
        let mut keys: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut expected: Vec<&str> = INSERT_COLUMNS
            .iter()
            .copied()
            .filter(|column| !SHARED_COLUMNS.contains(column))
            .collect();
        expected.sort_unstable();
        assert_eq!(keys, expected);
    }

    /// The statement text is the same for one row and for a full chunk, so a
    /// pooled connection caches a single prepared statement for the writer.
    #[test]
    fn the_insert_sql_does_not_depend_on_the_batch_size() {
        let insert = PROXY_LOG_INSERT.as_ref().expect("proxy log insert builds");
        let sql = insert.sql();
        assert!(sql.starts_with(
            "INSERT INTO \"proxy_logs\" (\"timestamp\", \"created_date\", \"method\""
        ));
        assert!(sql.contains("ORDER BY e.ord"), "rows keep the lock order");
        assert!(
            !sql.contains("$4"),
            "three parameters whatever the size: {sql}"
        );
    }

    #[test]
    fn test_store_constructs() {
        let _store = make_store();
    }

    /// The not-found report (ADR 109 D1) groups 404s by path and by the page
    /// that linked to them. An empty `Referer` must group as null so that
    /// "no referrer" can be filtered out rather than ranked as a source.
    #[test]
    fn traffic_query_groups_by_referrer_with_empty_values_as_null() {
        let request = TrafficAggregationRequest {
            start_time: chrono::Utc::now() - chrono::Duration::days(7),
            end_time: chrono::Utc::now(),
            environment_id: None,
            dimensions: vec![TrafficDimension::Path, TrafficDimension::Referrer],
            metrics: vec![TrafficMetric::Requests],
            filters: vec![
                TrafficFilter {
                    dimension: TrafficDimension::StatusCode,
                    operator: TrafficFilterOperator::Eq,
                    values: vec!["404".to_string()],
                },
                TrafficFilter {
                    dimension: TrafficDimension::Referrer,
                    operator: TrafficFilterOperator::NotEq,
                    values: vec![String::new()],
                },
            ],
            order_by: Vec::new(),
            include_synthetic: false,
            page: 1,
            page_size: 20,
        };
        let (sql, values, count_sql) = build_traffic_query(7, &request).expect("valid query");
        assert!(sql.contains("CAST(NULLIF(referrer, '') AS TEXT) AS d1"));
        assert!(sql.contains("GROUP BY path, NULLIF(referrer, '')"));
        assert!(sql.contains("status_code = $4"));
        assert!(sql.contains("NULLIF(referrer, '') <> $5"));
        assert!(count_sql.contains("GROUP BY path, NULLIF(referrer, '')"));
        assert_eq!(values.len(), 5);
    }

    #[test]
    fn traffic_query_supports_multi_dimension_metrics_and_excludes_monitor() {
        let mut request = TrafficAggregationRequest {
            start_time: chrono::Utc::now() - chrono::Duration::hours(1),
            end_time: chrono::Utc::now(),
            environment_id: Some(3),
            dimensions: vec![TrafficDimension::ClientIp, TrafficDimension::Path],
            metrics: vec![
                TrafficMetric::Requests,
                TrafficMetric::LatencyMin,
                TrafficMetric::LatencyMax,
                TrafficMetric::BotRequests,
                TrafficMetric::RobotsTxtRequests,
                TrafficMetric::ErrorRate,
            ],
            filters: vec![TrafficFilter {
                dimension: TrafficDimension::Path,
                operator: TrafficFilterOperator::Eq,
                values: vec!["/api/health' OR TRUE --".to_string()],
            }],
            order_by: vec![TrafficOrderBy {
                field: TrafficOrderField::Metric(TrafficMetric::ErrorRate),
                direction: TrafficSortDirection::Asc,
            }],
            include_synthetic: false,
            page: 1,
            page_size: 20,
        };
        let (sql, values, _count_sql) = build_traffic_query(7, &request).expect("valid query");
        assert!(sql.contains("CAST(NULLIF(client_ip, '') AS TEXT) AS d0"));
        assert!(sql.contains("CAST(path AS TEXT) AS d1"));
        assert!(sql.contains("MIN(response_time_ms)::double precision"));
        assert!(sql.contains("MAX(response_time_ms)::double precision"));
        assert!(sql.contains("COUNT(*) FILTER (WHERE is_bot IS TRUE)::bigint"));
        assert!(sql.contains("COUNT(*) FILTER (WHERE path = '/robots.txt')::bigint"));
        assert!(sql.contains("request_source <> 'temps_monitor'"));
        assert!(sql.contains("Temps-Status-Monitor/%"));
        assert!(sql
            .contains("ORDER BY error_rate ASC NULLS LAST, d0 ASC NULLS LAST, d1 ASC NULLS LAST"));
        assert!(!sql.contains("OR TRUE"), "filter values must remain bound");
        assert_eq!(values.len(), 5);

        request.order_by[0].direction = TrafficSortDirection::Desc;
        let (sql, _, _) = build_traffic_query(7, &request).expect("valid descending query");
        assert!(sql
            .contains("ORDER BY error_rate DESC NULLS LAST, d0 ASC NULLS LAST, d1 ASC NULLS LAST"));
    }

    /// A batch larger than one INSERT is written in one transaction: when a
    /// later chunk fails, the earlier ones roll back with it, so the writer's
    /// whole-batch retry cannot insert them a second time.
    #[tokio::test]
    async fn a_multi_statement_batch_lands_whole_or_not_at_all() {
        use temps_test_utils::TestDatabase;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Skipping multi-statement batch test: {error}");
                return;
            }
        };
        let db = test_db.connection_arc().clone();
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, \
             preset, created_at, updated_at, slug) VALUES \
             (7002, 'batch-atomicity', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), \
              'batch-atomicity')",
            Vec::<Value>::new(),
        ))
        .await
        .expect("insert batch atomicity project");

        unsafe { std::env::set_var("TEMPS_GEO_MOCK", "true") };
        let geoip = Arc::new(
            temps_geo::GeoIpService::new().expect("create mock GeoIpService for batch test"),
        );
        let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
        let store = TimescaleDbProxyLogStore::new(db.clone(), ip_service);

        let count = |prefix: &'static str| {
            let db = db.clone();
            async move {
                db.query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "SELECT COUNT(*)::bigint AS n FROM proxy_logs WHERE request_id LIKE $1",
                    vec![Value::from(format!("{prefix}%"))],
                ))
                .await
                .expect("count proxy logs")
                .expect("count row")
                .try_get::<i64>("", "n")
                .expect("count value")
            }
        };

        // A full first chunk for the existing project, then -- last in lock
        // order, so in the second statement -- a row whose session does not
        // exist and fails its foreign key. (`proxy_logs` holds no foreign key
        // to `projects`: a deleted project's rows are purged in the
        // background, so an unknown project id no longer fails an insert.)
        let mut entries: Vec<CreateProxyLogRequest> = (0..TIMESCALE_ROWS_PER_INSERT)
            .map(|i| entry_with_parents(&format!("atomic-{i}"), Some(7002), None, None))
            .collect();
        let mut orphan = entry_with_parents("atomic-orphan", Some(7002), None, None);
        orphan.session_id = Some(999_999);
        entries.push(orphan);
        assert!(store.write_batch(&entries).await.is_err());
        assert_eq!(
            count("atomic-").await,
            0,
            "the first chunk must roll back with the failing one"
        );

        // The same size of batch with valid rows lands whole.
        let entries: Vec<CreateProxyLogRequest> = (0..=TIMESCALE_ROWS_PER_INSERT)
            .map(|i| entry_with_parents(&format!("whole-{i}"), Some(7002), None, None))
            .collect();
        store.write_batch(&entries).await.expect("valid batch");
        assert_eq!(count("whole-").await, TIMESCALE_ROWS_PER_INSERT as i64 + 1);
    }

    #[tokio::test]
    async fn timescale_traffic_aggregation_returns_drilldowns_and_excludes_monitor() {
        use temps_test_utils::TestDatabase;

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Skipping Timescale traffic aggregation test: {error}");
                return;
            }
        };
        let db = test_db.connection_arc().clone();
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, \
             preset, created_at, updated_at, slug) VALUES \
             (7001, 'traffic-aggregation', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), \
              'traffic-aggregation')",
            Vec::<Value>::new(),
        ))
        .await
        .expect("insert traffic aggregation project");

        unsafe { std::env::set_var("TEMPS_GEO_MOCK", "true") };
        let geoip = Arc::new(
            temps_geo::GeoIpService::new().expect("create mock GeoIpService for aggregation test"),
        );
        let ip_service = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
        let store = TimescaleDbProxyLogStore::new(db, ip_service);

        let make_entry = |request_id: &str,
                          path: &str,
                          ip: &str,
                          status_code: i16,
                          response_time_ms: i32,
                          request_source: &str,
                          user_agent: &str| CreateProxyLogRequest {
            method: "GET".to_string(),
            path: path.to_string(),
            query_string: None,
            host: "example.test".to_string(),
            status_code,
            response_time_ms: Some(response_time_ms),
            request_source: request_source.to_string(),
            is_system_request: request_source == "temps_monitor",
            routing_status: "routed".to_string(),
            project_id: Some(7001),
            environment_id: None,
            deployment_id: None,
            session_id: None,
            visitor_id: None,
            container_id: None,
            upstream_host: None,
            error_message: None,
            client_ip: Some(ip.to_string()),
            user_agent: Some(user_agent.to_string()),
            referrer: None,
            request_id: request_id.to_string(),
            ip_geolocation_id: None,
            browser: None,
            browser_version: None,
            operating_system: None,
            device_type: None,
            is_bot: Some(user_agent.contains("Bot")),
            bot_name: None,
            request_size_bytes: None,
            response_size_bytes: None,
            cache_status: None,
            request_headers: None,
            response_headers: None,
            trace_id: None,
            error_group_id: None,
            visitor_uuid: None,
            session_uuid: None,
            shield_verdict: None,
            shield_reasons: Vec::new(),
            ja4: None,
            ja4_source: None,
        };
        store
            .write_batch(&[
                make_entry(
                    "traffic-fast",
                    "/api/users",
                    "203.0.113.10",
                    200,
                    10,
                    "proxy",
                    "Mozilla/5.0",
                ),
                make_entry(
                    "traffic-slow-error",
                    "/api/users",
                    "203.0.113.10",
                    500,
                    90,
                    "proxy",
                    "Mozilla/5.0",
                ),
                make_entry(
                    "traffic-monitor",
                    "/api/health",
                    "203.0.113.99",
                    200,
                    5,
                    "temps_monitor",
                    "Temps-Status-Monitor/1.0",
                ),
                make_entry(
                    "traffic-crawler-robots",
                    "/robots.txt",
                    "203.0.113.10",
                    200,
                    6,
                    "proxy",
                    "ExampleBot/1.0",
                ),
            ])
            .await
            .expect("insert Timescale traffic fixtures");

        let list_start = Utc::now() - chrono::Duration::minutes(2);
        let list_end = Utc::now() + chrono::Duration::minutes(2);
        let (_, excluded_total) = store
            .list_with_filters(
                Some(list_start),
                Some(list_end),
                ProxyLogsQuery {
                    project_id: Some(7001),
                    path_exact: Some("/api/health".to_string()),
                    exclude_synthetic: Some(true),
                    ..ProxyLogsQuery::default()
                },
                1,
                20,
            )
            .await
            .expect("list exact path while excluding monitor traffic");
        assert_eq!(excluded_total, 0);

        let (monitor_rows, included_total) = store
            .list_with_filters(
                Some(list_start),
                Some(list_end),
                ProxyLogsQuery {
                    project_id: Some(7001),
                    path_exact: Some("/api/health".to_string()),
                    ..ProxyLogsQuery::default()
                },
                1,
                20,
            )
            .await
            .expect("list exact monitor path without exclusion");
        assert_eq!(included_total, 1);
        assert_eq!(monitor_rows[0].request_source, "temps_monitor");

        let request = TrafficAggregationRequest {
            start_time: Utc::now() - chrono::Duration::minutes(2),
            end_time: Utc::now() + chrono::Duration::minutes(2),
            environment_id: None,
            dimensions: vec![
                TrafficDimension::ClientIp,
                TrafficDimension::Path,
                TrafficDimension::Method,
            ],
            metrics: vec![
                TrafficMetric::Requests,
                TrafficMetric::Errors,
                TrafficMetric::ErrorRate,
                TrafficMetric::LatencyMin,
                TrafficMetric::LatencyAvg,
                TrafficMetric::LatencyMax,
                TrafficMetric::BotRequests,
                TrafficMetric::RobotsTxtRequests,
            ],
            filters: Vec::new(),
            order_by: vec![TrafficOrderBy {
                field: TrafficOrderField::Metric(TrafficMetric::Requests),
                direction: TrafficSortDirection::Desc,
            }],
            include_synthetic: false,
            page: 1,
            page_size: 20,
        };
        let response = store
            .aggregate_traffic(7001, request.clone())
            .await
            .expect("aggregate Timescale traffic");

        assert_eq!(response.total_groups, 2);
        assert!(response.synthetic_excluded);
        let row = response.rows.first().expect("customer traffic row");
        assert_eq!(row.dimensions[0].value.as_deref(), Some("203.0.113.10"));
        assert_eq!(row.dimensions[1].value.as_deref(), Some("/api/users"));
        assert_eq!(row.dimensions[2].value.as_deref(), Some("GET"));
        assert_eq!(row.metrics.requests, Some(2));
        assert_eq!(row.metrics.errors, Some(1));
        assert_eq!(row.metrics.error_rate, Some(0.5));
        assert_eq!(row.metrics.latency_min_ms, Some(10.0));
        assert_eq!(row.metrics.latency_avg_ms, Some(50.0));
        assert_eq!(row.metrics.latency_max_ms, Some(90.0));
        assert_eq!(row.metrics.bot_requests, Some(0));
        assert_eq!(row.metrics.robots_txt_requests, Some(0));

        let crawler = response
            .rows
            .iter()
            .find(|row| row.dimensions[1].value.as_deref() == Some("/robots.txt"))
            .expect("crawler robots.txt traffic row");
        assert_eq!(crawler.metrics.requests, Some(1));
        assert_eq!(crawler.metrics.bot_requests, Some(1));
        assert_eq!(crawler.metrics.robots_txt_requests, Some(1));

        let empty_page = store
            .aggregate_traffic(7001, TrafficAggregationRequest { page: 2, ..request })
            .await
            .expect("aggregate out-of-range Timescale traffic page");
        assert!(empty_page.rows.is_empty());
        assert_eq!(empty_page.total_groups, 2);
        assert_eq!(empty_page.total_pages, 1);
    }
}
