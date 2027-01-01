// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the console's Shield tab reads (ADR 066, D11 and I10): verdict
//! counts from `proxy_logs`, and events from `shield_events`.
//!
//! Like the request-log API, it reads ClickHouse when `TEMPS_CLICKHOUSE_*`
//! is configured and Postgres otherwise ([`build_shield_stats_storage`]).
//! Every query is scoped to one project and environment and a bounded time
//! window, and aggregates in the database: the console never pulls rows to
//! count them.

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, Statement, TransactionTrait,
};
use serde::Deserialize;
use temps_core::UtcDateTime;
use temps_entities::shield_events;

/// Most sources the summary names; the rest are left out, not summed.
pub const MAX_SOURCES: u64 = 20;

#[derive(Debug, thiserror::Error)]
pub enum ShieldStatsError {
    #[error("Shield statistics query failed in Postgres ({operation}): {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: DbErr,
    },
    #[error("Shield statistics query failed in ClickHouse ({operation}): {reason}")]
    ClickHouse {
        operation: &'static str,
        reason: String,
    },
}

/// A count keyed by one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedCount {
    pub key: String,
    pub count: u64,
}

/// Events in a window, by what happened and in which mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventCount {
    pub kind: String,
    pub verdict: String,
    pub mode: String,
    pub count: u64,
}

/// How long solved challenges took.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SolveTimes {
    pub samples: u64,
    pub median_ms: Option<f64>,
    pub p90_ms: Option<f64>,
}

/// One stored event, as the console lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredShieldEvent {
    pub timestamp: UtcDateTime,
    pub node_id: Option<i32>,
    pub request_id: String,
    pub kind: String,
    pub ip: String,
    pub ja4: Option<String>,
    pub verdict: String,
    pub mode: String,
    pub reasons: Vec<String>,
    pub signature: Option<String>,
    pub host: String,
    pub path: String,
    pub user_agent: String,
    pub difficulty: Option<i16>,
    pub solve_ms: Option<i64>,
}

/// One environment and a window.
#[derive(Debug, Clone, Copy)]
pub struct StatsScope {
    pub project_id: i32,
    pub environment_id: i32,
    pub start: UtcDateTime,
    pub end: UtcDateTime,
}

#[async_trait]
pub trait ShieldStatsStorage: Send + Sync {
    /// Which backend answers, for the console to say so.
    fn backend(&self) -> &'static str;

    /// Requests by `proxy_logs.shield_verdict`, leaving out those with none.
    async fn verdict_counts(&self, scope: StatsScope) -> Result<Vec<KeyedCount>, ShieldStatsError>;

    /// Requests by the source each reason names (the list, or the
    /// signature), most first, at most [`MAX_SOURCES`]. A request counts
    /// once per source however many of its reasons name it.
    async fn source_counts(&self, scope: StatsScope) -> Result<Vec<KeyedCount>, ShieldStatsError>;

    /// `shield_events` by kind, verdict and mode.
    async fn event_counts(&self, scope: StatsScope) -> Result<Vec<EventCount>, ShieldStatsError>;

    /// The median and 90th percentile of `solve_ms` over solved challenges.
    async fn solve_times(&self, scope: StatsScope) -> Result<SolveTimes, ShieldStatsError>;

    /// The newest events before `before` that `filter` keeps, newest first.
    async fn recent_events(
        &self,
        project_id: i32,
        environment_id: i32,
        filter: &EventFilter,
        before: Option<UtcDateTime>,
        limit: u64,
    ) -> Result<Vec<StoredShieldEvent>, ShieldStatsError>;

    /// Addresses, in every project, that an automatic ban would have acted
    /// on: one exploit since `query.start`, or `query.probe_threshold` probes
    /// within any hour of it. The most recent first.
    async fn offenders(&self, query: &OffenderQuery) -> Result<Vec<IpAddr>, ShieldStatsError>;
}

/// See [`ShieldStatsStorage::offenders`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffenderQuery {
    pub start: UtcDateTime,
    pub probe_threshold: u32,
    /// The signatures that are probes, not exploits.
    pub probe_signatures: Vec<String>,
    pub limit: u64,
}

/// [`ShieldStatsStorage::offenders`] reads days of events for every project,
/// so it gives up rather than hold a connection.
const OFFENDERS_TIMEOUT_SECS: u64 = 10;
const PROBE_WINDOW_MS: u64 = 60 * 60 * 1000;
/// Fewest probe times read per address in ClickHouse.
const MIN_PROBES_PER_ADDRESS: u64 = 10_000;

/// Probe times read per address in ClickHouse: enough that an address whose
/// probes were cut here still shows a run that bans. The window holds at
/// most `hours + 2` clock hours, so this many times within it put
/// `probe_threshold` of them in one of those hours, whichever were kept.
fn probe_times_read(window: chrono::Duration, probe_threshold: u32) -> u64 {
    let hours = u64::try_from(window.num_hours()).unwrap_or(0) + 2;
    hours
        .saturating_mul(u64::from(probe_threshold))
        .max(MIN_PROBES_PER_ADDRESS)
}

/// Which events a list keeps; every field set must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventFilter {
    /// `verdict`, `challenge_issued`, `challenge_solved` or `challenge_failed`.
    pub kind: Option<String>,
    /// `block`, `challenge` or `log`.
    pub verdict: Option<String>,
    /// The client address; an IPv4-mapped IPv6 address is its IPv4 one.
    pub ip: Option<IpAddr>,
}

/// The source a stored reason names: `spamhaus_drop (185.93.89.0/24)` is
/// `spamhaus_drop`, `CVE-2021-41773 on /cgi-bin/x` is `CVE-2021-41773`.
/// The SQL in both backends does the same split; this is its reference.
pub fn reason_source(reason: &str) -> &str {
    let before_detail = reason.split(" (").next().unwrap_or(reason);
    before_detail.split(" on ").next().unwrap_or(before_detail)
}

/// The backend the request-log API uses, for the same configuration.
pub fn build_shield_stats_storage(
    config: Option<&temps_config::ServerConfig>,
    db: Arc<DatabaseConnection>,
    compression: temps_clickhouse::ClickHouseCompression,
) -> Arc<dyn ShieldStatsStorage> {
    match config.filter(|config| config.is_clickhouse_enabled()) {
        Some(config) => Arc::new(ClickHouseShieldStats::new(temps_clickhouse::build_client(
            config.clickhouse_url.as_deref().unwrap_or_default(),
            config.clickhouse_database.as_deref().unwrap_or_default(),
            config.clickhouse_user.as_deref().unwrap_or_default(),
            config.clickhouse_password.as_deref().unwrap_or_default(),
            compression,
        ))),
        None => Arc::new(PostgresShieldStats { db }),
    }
}

// ── Postgres ────────────────────────────────────────────────────────────────

pub struct PostgresShieldStats {
    db: Arc<DatabaseConnection>,
}

impl PostgresShieldStats {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    async fn rows(
        &self,
        operation: &'static str,
        sql: &str,
        scope: StatsScope,
    ) -> Result<Vec<sea_orm::QueryResult>, ShieldStatsError> {
        self.db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                [
                    scope.project_id.into(),
                    scope.environment_id.into(),
                    scope.start.into(),
                    scope.end.into(),
                ],
            ))
            .await
            .map_err(|source| ShieldStatsError::Database { operation, source })
    }
}

fn pg_err(operation: &'static str) -> impl FnOnce(DbErr) -> ShieldStatsError {
    move |source| ShieldStatsError::Database { operation, source }
}

fn count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Rows of one environment in the window, `$1`–`$4`, in `proxy_logs` or
/// `shield_events`.
const PG_SCOPE: &str = "project_id = $1 AND environment_id = $2 \
     AND timestamp >= $3 AND timestamp < $4";

/// [`PG_SCOPE`] for `proxy_logs` aliased as `p`.
const PG_SCOPE_P: &str = "p.project_id = $1 AND p.environment_id = $2 \
     AND p.timestamp >= $3 AND p.timestamp < $4";

#[async_trait]
impl ShieldStatsStorage for PostgresShieldStats {
    fn backend(&self) -> &'static str {
        "postgres"
    }

    async fn verdict_counts(&self, scope: StatsScope) -> Result<Vec<KeyedCount>, ShieldStatsError> {
        let sql = format!(
            "SELECT shield_verdict AS key, COUNT(*)::bigint AS count FROM proxy_logs \
             WHERE {PG_SCOPE} AND shield_verdict IS NOT NULL AND shield_verdict <> '' \
             GROUP BY shield_verdict"
        );
        keyed(
            self.rows("verdict_counts", &sql, scope).await?,
            "verdict_counts",
        )
    }

    async fn source_counts(&self, scope: StatsScope) -> Result<Vec<KeyedCount>, ShieldStatsError> {
        // Only a request with a verdict carries reasons; saying so lets the
        // partial `idx_proxy_logs_shield_verdict` index skip every other row.
        let sql = format!(
            "SELECT label AS key, COUNT(*)::bigint AS count FROM ( \
                 SELECT DISTINCT p.id, p.timestamp, \
                     split_part(split_part(r.reason, ' (', 1), ' on ', 1) AS label \
                 FROM proxy_logs p \
                 CROSS JOIN LATERAL jsonb_array_elements_text(p.shield_reasons) AS r(reason) \
                 WHERE {PG_SCOPE_P} AND p.shield_verdict IS NOT NULL AND p.shield_verdict <> '' \
                     AND jsonb_typeof(p.shield_reasons) = 'array' \
             ) labelled \
             GROUP BY label ORDER BY count DESC, label LIMIT {MAX_SOURCES}"
        );
        keyed(
            self.rows("source_counts", &sql, scope).await?,
            "source_counts",
        )
    }

    async fn event_counts(&self, scope: StatsScope) -> Result<Vec<EventCount>, ShieldStatsError> {
        let sql = format!(
            "SELECT kind, verdict, mode, COUNT(*)::bigint AS count FROM shield_events \
             WHERE {PG_SCOPE} GROUP BY kind, verdict, mode"
        );
        self.rows("event_counts", &sql, scope)
            .await?
            .iter()
            .map(|row| {
                Ok(EventCount {
                    kind: row.try_get("", "kind")?,
                    verdict: row.try_get("", "verdict")?,
                    mode: row.try_get("", "mode")?,
                    count: count(row.try_get("", "count")?),
                })
            })
            .collect::<Result<_, DbErr>>()
            .map_err(pg_err("event_counts"))
    }

    async fn solve_times(&self, scope: StatsScope) -> Result<SolveTimes, ShieldStatsError> {
        let sql = format!(
            "SELECT COUNT(solve_ms)::bigint AS samples, \
                 percentile_cont(0.5) WITHIN GROUP (ORDER BY solve_ms) AS median, \
                 percentile_cont(0.9) WITHIN GROUP (ORDER BY solve_ms) AS p90 \
             FROM shield_events \
             WHERE {PG_SCOPE} AND kind = 'challenge_solved' AND solve_ms IS NOT NULL"
        );
        let rows = self.rows("solve_times", &sql, scope).await?;
        let Some(row) = rows.first() else {
            return Ok(SolveTimes::default());
        };
        let read = || -> Result<SolveTimes, DbErr> {
            Ok(SolveTimes {
                samples: count(row.try_get("", "samples")?),
                median_ms: row.try_get("", "median")?,
                p90_ms: row.try_get("", "p90")?,
            })
        };
        read().map_err(pg_err("solve_times"))
    }

    async fn recent_events(
        &self,
        project_id: i32,
        environment_id: i32,
        filter: &EventFilter,
        before: Option<UtcDateTime>,
        limit: u64,
    ) -> Result<Vec<StoredShieldEvent>, ShieldStatsError> {
        let mut query = shield_events::Entity::find()
            .filter(shield_events::Column::ProjectId.eq(project_id))
            .filter(shield_events::Column::EnvironmentId.eq(environment_id));
        if let Some(kind) = &filter.kind {
            query = query.filter(shield_events::Column::Kind.eq(kind.as_str()));
        }
        if let Some(verdict) = &filter.verdict {
            query = query.filter(shield_events::Column::Verdict.eq(verdict.as_str()));
        }
        // The address is stored as the proxy wrote it, in canonical form.
        if let Some(ip) = filter.ip {
            query = query.filter(shield_events::Column::Ip.eq(ip.to_canonical().to_string()));
        }
        if let Some(before) = before {
            query = query.filter(shield_events::Column::Timestamp.lt(before));
        }
        let rows = query
            .order_by_desc(shield_events::Column::Timestamp)
            .order_by_desc(shield_events::Column::Id)
            .limit(limit)
            .all(self.db.as_ref())
            .await
            .map_err(pg_err("recent_events"))?;
        Ok(rows
            .into_iter()
            .map(|row| StoredShieldEvent {
                timestamp: row.timestamp,
                node_id: row.node_id,
                request_id: row.request_id,
                kind: row.kind,
                ip: row.ip,
                ja4: row.ja4.filter(|ja4| !ja4.is_empty()),
                verdict: row.verdict,
                mode: row.mode,
                reasons: serde_json::from_value(row.reasons).unwrap_or_default(),
                signature: row.signature.filter(|signature| !signature.is_empty()),
                host: row.host,
                path: row.path,
                user_agent: row.user_agent,
                difficulty: row.difficulty,
                solve_ms: row.solve_ms.map(i64::from),
            })
            .collect())
    }

    async fn offenders(&self, query: &OffenderQuery) -> Result<Vec<IpAddr>, ShieldStatsError> {
        const OPERATION: &str = "offenders";
        let probes = serde_json::to_value(&query.probe_signatures)
            .map_err(|e| pg_err(OPERATION)(DbErr::Custom(e.to_string())))?;
        let txn = self.db.begin().await.map_err(pg_err(OPERATION))?;
        txn.execute_unprepared(&format!(
            "SET LOCAL statement_timeout = '{OFFENDERS_TIMEOUT_SECS}s'"
        ))
        .await
        .map_err(pg_err(OPERATION))?;
        let rows = txn
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT ip FROM ( \
                     SELECT ip, timestamp, probe, \
                         lag(timestamp, $3) OVER (PARTITION BY ip, probe ORDER BY timestamp) \
                             AS run_start \
                     FROM ( \
                         SELECT ip, timestamp, \
                             signature IN (SELECT jsonb_array_elements_text($2::jsonb)) AS probe \
                         FROM shield_events \
                         WHERE timestamp >= $1 AND kind = 'verdict' \
                           AND COALESCE(signature, '') <> '' \
                     ) signed \
                 ) runs \
                 WHERE NOT probe OR timestamp - run_start <= interval '1 hour' \
                 GROUP BY ip ORDER BY max(timestamp) DESC, ip LIMIT $4",
                [
                    query.start.into(),
                    probes.into(),
                    i32::try_from(query.probe_threshold.saturating_sub(1))
                        .unwrap_or(i32::MAX)
                        .into(),
                    i64::try_from(query.limit).unwrap_or(i64::MAX).into(),
                ],
            ))
            .await
            .map_err(pg_err(OPERATION))?;
        txn.commit().await.map_err(pg_err(OPERATION))?;
        rows.iter()
            .map(|row| row.try_get::<String>("", "ip"))
            .collect::<Result<Vec<_>, _>>()
            .map(|addresses| parse_addresses(&addresses))
            .map_err(pg_err(OPERATION))
    }
}

/// The addresses that parse, in canonical form.
fn parse_addresses(addresses: &[String]) -> Vec<IpAddr> {
    addresses
        .iter()
        .filter_map(|text| text.parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .collect()
}

fn keyed(
    rows: Vec<sea_orm::QueryResult>,
    operation: &'static str,
) -> Result<Vec<KeyedCount>, ShieldStatsError> {
    rows.iter()
        .map(|row| {
            Ok(KeyedCount {
                key: row.try_get("", "key")?,
                count: count(row.try_get("", "count")?),
            })
        })
        .collect::<Result<_, DbErr>>()
        .map_err(pg_err(operation))
}

// ── ClickHouse ──────────────────────────────────────────────────────────────

pub struct ClickHouseShieldStats {
    client: ::clickhouse::Client,
}

impl ClickHouseShieldStats {
    pub fn new(client: ::clickhouse::Client) -> Self {
        Self { client }
    }
}

#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChKeyedRow {
    key: String,
    count: u64,
}

#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChEventCountRow {
    kind: String,
    verdict: String,
    mode: String,
    count: u64,
}

#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChSolveRow {
    samples: u64,
    median: f64,
    p90: f64,
}

#[derive(::clickhouse::Row, Deserialize, Debug)]
struct ChEventRow {
    ts: i64,
    node_id: Option<i32>,
    request_id: String,
    kind: String,
    ip: String,
    ja4: String,
    verdict: String,
    mode: String,
    reasons: Vec<String>,
    signature: String,
    host: String,
    path: String,
    user_agent: String,
    difficulty: Option<u8>,
    solve_ms: Option<u32>,
}

/// One environment's rows in the window: four binds, in this order.
const CH_SCOPE: &str = "project_id = ? AND environment_id = ? \
     AND timestamp >= fromUnixTimestamp64Milli(?) AND timestamp < fromUnixTimestamp64Milli(?)";

fn bind_scope(query: ::clickhouse::query::Query, scope: StatsScope) -> ::clickhouse::query::Query {
    query
        .bind(scope.project_id)
        .bind(scope.environment_id)
        .bind(scope.start.timestamp_millis())
        .bind(scope.end.timestamp_millis())
}

/// `shield_events` is created by the proxy's ClickHouse migrations, which
/// run in the background after startup. Until it exists there are no
/// events to show, which is what an empty answer says.
fn is_missing_table(error: &::clickhouse::error::Error) -> bool {
    let message = error.to_string();
    message.contains("UNKNOWN_TABLE") || message.contains("Code: 60")
}

fn ch_err(operation: &'static str) -> impl FnOnce(::clickhouse::error::Error) -> ShieldStatsError {
    move |error| ShieldStatsError::ClickHouse {
        operation,
        reason: error.to_string(),
    }
}

/// An IPv4 client is stored as `::ffff:a.b.c.d`; the console shows it as
/// it arrived.
fn display_ip(ip: String) -> String {
    match ip.strip_prefix("::ffff:") {
        Some(v4) if v4.parse::<std::net::Ipv4Addr>().is_ok() => v4.to_string(),
        _ => ip,
    }
}

#[async_trait]
impl ShieldStatsStorage for ClickHouseShieldStats {
    fn backend(&self) -> &'static str {
        "clickhouse"
    }

    /// A run that bans is `threshold` probes whose first and last are an
    /// hour apart or less. Each probe time is paired with the one
    /// `threshold - 1` places before it by two slices of the sorted times,
    /// so an address costs memory in proportion to its probes. A lambda
    /// that indexed the array instead would copy all of it per probe.
    async fn offenders(&self, query: &OffenderQuery) -> Result<Vec<IpAddr>, ShieldStatsError> {
        let probe_times = probe_times_read(Utc::now() - query.start, query.probe_threshold);
        let sql = format!(
            "WITH ? AS probe_signatures, toUInt64(?) AS threshold \
             SELECT IPv6NumToString(ip) AS address FROM ( \
                 SELECT ip, max(timestamp) AS newest, \
                     countIf(NOT has(probe_signatures, toString(signature))) AS exploits, \
                     arraySort(groupArrayIf({probe_times})( \
                         toUnixTimestamp64Milli(timestamp), \
                         has(probe_signatures, toString(signature)))) AS probed_at \
                 FROM shield_events \
                 WHERE timestamp >= fromUnixTimestamp64Milli(?) \
                   AND kind = 'verdict' AND signature != '' \
                 GROUP BY ip \
             ) \
             WHERE exploits > 0 OR arrayExists( \
                 (last, first) -> last - first <= {PROBE_WINDOW_MS}, \
                 arraySlice(probed_at, threshold), \
                 arraySlice(probed_at, 1, toUInt64(greatest( \
                     toInt64(length(probed_at)) - toInt64(threshold) + 1, 0)))) \
             ORDER BY newest DESC, address LIMIT ? \
             SETTINGS max_execution_time = {OFFENDERS_TIMEOUT_SECS}"
        );
        match self
            .client
            .query(&sql)
            .bind(&query.probe_signatures)
            .bind(query.probe_threshold)
            .bind(query.start.timestamp_millis())
            .bind(query.limit)
            .fetch_all::<String>()
            .await
        {
            Ok(rows) => Ok(parse_addresses(&rows)),
            Err(error) if is_missing_table(&error) => Ok(Vec::new()),
            Err(error) => Err(ch_err("offenders")(error)),
        }
    }

    async fn verdict_counts(&self, scope: StatsScope) -> Result<Vec<KeyedCount>, ShieldStatsError> {
        let sql = format!(
            "SELECT toString(shield_verdict) AS key, count() AS count FROM proxy_logs \
             WHERE {CH_SCOPE} AND shield_verdict != '' GROUP BY key"
        );
        let rows = bind_scope(self.client.query(&sql), scope)
            .fetch_all::<ChKeyedRow>()
            .await
            .map_err(ch_err("verdict_counts"))?;
        Ok(rows
            .into_iter()
            .map(|row| KeyedCount {
                key: row.key,
                count: row.count,
            })
            .collect())
    }

    async fn source_counts(&self, scope: StatsScope) -> Result<Vec<KeyedCount>, ShieldStatsError> {
        let sql = format!(
            "SELECT label AS key, count() AS count FROM ( \
                 SELECT arrayDistinct(arrayMap( \
                     r -> splitByString(' on ', splitByString(' (', toString(r))[1])[1], \
                     shield_reasons)) AS labels \
                 FROM proxy_logs WHERE {CH_SCOPE} AND notEmpty(shield_reasons) \
             ) ARRAY JOIN labels AS label \
             GROUP BY label ORDER BY count DESC, label LIMIT {MAX_SOURCES}"
        );
        let rows = bind_scope(self.client.query(&sql), scope)
            .fetch_all::<ChKeyedRow>()
            .await
            .map_err(ch_err("source_counts"))?;
        Ok(rows
            .into_iter()
            .map(|row| KeyedCount {
                key: row.key,
                count: row.count,
            })
            .collect())
    }

    async fn event_counts(&self, scope: StatsScope) -> Result<Vec<EventCount>, ShieldStatsError> {
        let sql = format!(
            "SELECT toString(kind) AS kind, toString(verdict) AS verdict, \
                 toString(mode) AS mode, count() AS count \
             FROM shield_events WHERE {CH_SCOPE} GROUP BY kind, verdict, mode"
        );
        match bind_scope(self.client.query(&sql), scope)
            .fetch_all::<ChEventCountRow>()
            .await
        {
            Ok(rows) => Ok(rows
                .into_iter()
                .map(|row| EventCount {
                    kind: row.kind,
                    verdict: row.verdict,
                    mode: row.mode,
                    count: row.count,
                })
                .collect()),
            Err(error) if is_missing_table(&error) => Ok(Vec::new()),
            Err(error) => Err(ch_err("event_counts")(error)),
        }
    }

    async fn solve_times(&self, scope: StatsScope) -> Result<SolveTimes, ShieldStatsError> {
        let sql = format!(
            "SELECT count() AS samples, \
                 toFloat64(quantileExact(0.5)(assumeNotNull(solve_ms))) AS median, \
                 toFloat64(quantileExact(0.9)(assumeNotNull(solve_ms))) AS p90 \
             FROM shield_events \
             WHERE {CH_SCOPE} AND kind = 'challenge_solved' AND solve_ms IS NOT NULL"
        );
        match bind_scope(self.client.query(&sql), scope)
            .fetch_one::<ChSolveRow>()
            .await
        {
            // Quantiles of nothing are not a measurement.
            Ok(row) if row.samples == 0 => Ok(SolveTimes::default()),
            Ok(row) => Ok(SolveTimes {
                samples: row.samples,
                median_ms: row.median.is_finite().then_some(row.median),
                p90_ms: row.p90.is_finite().then_some(row.p90),
            }),
            Err(error) if is_missing_table(&error) => Ok(SolveTimes::default()),
            Err(error) => Err(ch_err("solve_times")(error)),
        }
    }

    async fn recent_events(
        &self,
        project_id: i32,
        environment_id: i32,
        filter: &EventFilter,
        before: Option<UtcDateTime>,
        limit: u64,
    ) -> Result<Vec<StoredShieldEvent>, ShieldStatsError> {
        // Each filter adds a bound condition; an unset one adds none, so the
        // binds below follow the same order.
        let mut conditions = String::new();
        if filter.kind.is_some() {
            conditions.push_str(" AND shield_events.kind = ?");
        }
        // The select aliases `verdict` and `ip` as text, so these name the
        // table's columns: compared as stored, the skip indexes of
        // 0008_shield_events_indexes.sql can rule out granules.
        if filter.verdict.is_some() {
            conditions.push_str(" AND shield_events.verdict = ?");
        }
        if filter.ip.is_some() {
            conditions.push_str(" AND shield_events.ip = toIPv6(?)");
        }
        // `limit` is server-bounded by the caller; it is a number, not text.
        let sql = format!(
            "SELECT toUnixTimestamp64Milli(timestamp) AS ts, node_id, request_id, \
                 toString(kind) AS kind, toString(ip) AS ip, toString(ja4) AS ja4, \
                 toString(verdict) AS verdict, toString(mode) AS mode, \
                 arrayMap(r -> toString(r), reasons) AS reasons, \
                 toString(signature) AS signature, host, path, user_agent, difficulty, solve_ms \
             FROM shield_events \
             WHERE project_id = ? AND environment_id = ? \
                 AND timestamp < fromUnixTimestamp64Milli(?){conditions} \
             ORDER BY timestamp DESC LIMIT {limit}"
        );
        let before = before.unwrap_or_else(Utc::now).timestamp_millis();
        let mut query = self
            .client
            .query(&sql)
            .bind(project_id)
            .bind(environment_id)
            .bind(before);
        if let Some(kind) = &filter.kind {
            query = query.bind(kind.as_str());
        }
        if let Some(verdict) = &filter.verdict {
            query = query.bind(verdict.as_str());
        }
        // The column holds IPv4 as IPv4-mapped IPv6, as the writer stores it.
        if let Some(ip) = filter.ip {
            let mapped = match ip.to_canonical() {
                std::net::IpAddr::V4(v4) => v4.to_ipv6_mapped(),
                std::net::IpAddr::V6(v6) => v6,
            };
            query = query.bind(mapped.to_string());
        }
        let rows = match query.fetch_all::<ChEventRow>().await {
            Ok(rows) => rows,
            Err(error) if is_missing_table(&error) => Vec::new(),
            Err(error) => return Err(ch_err("recent_events")(error)),
        };
        Ok(rows
            .into_iter()
            .map(|row| StoredShieldEvent {
                timestamp: Utc
                    .timestamp_millis_opt(row.ts)
                    .single()
                    .unwrap_or_default(),
                node_id: row.node_id,
                request_id: row.request_id,
                kind: row.kind,
                ip: display_ip(row.ip),
                ja4: Some(row.ja4).filter(|ja4| !ja4.is_empty()),
                verdict: row.verdict,
                mode: row.mode,
                reasons: row.reasons,
                signature: Some(row.signature).filter(|signature| !signature.is_empty()),
                host: row.host,
                path: row.path,
                user_agent: row.user_agent,
                difficulty: row.difficulty.map(i16::from),
                solve_ms: row.solve_ms.map(i64::from),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However the probes of an address are cut, what is kept still holds a
    /// run that bans: spread as thinly as the window allows, one clock hour
    /// of it has `probe_threshold` of them.
    #[test]
    fn enough_probe_times_are_read_to_show_a_run_that_bans() {
        let week = chrono::Duration::days(7);
        for probe_threshold in [1, 5, 59, 60, 61, 100, 1000] {
            let read = probe_times_read(week, probe_threshold);
            // The week started in one clock hour and ends in another.
            let clock_hours = 7 * 24 + 1;
            let thinnest_hour = read.div_ceil(clock_hours);
            assert!(
                thinnest_hour >= u64::from(probe_threshold),
                "threshold {probe_threshold}: {read} times over {clock_hours} hours"
            );
            assert!(read >= MIN_PROBES_PER_ADDRESS);
        }
        // The fixed 10,000 this replaces fell short from a threshold of 61.
        assert!(10_000_u64.div_ceil(7 * 24 + 1) < 61);
        assert_eq!(probe_times_read(week, 1000), 170_000);
    }

    #[test]
    fn a_reason_names_its_source() {
        assert_eq!(
            reason_source("spamhaus_drop (185.93.89.0/24)"),
            "spamhaus_drop"
        );
        assert_eq!(
            reason_source("operator (ja4 t13d1516h2_8daaf6152771_02713d6af862, stale)"),
            "operator"
        );
        assert_eq!(
            reason_source("CVE-2021-41773 on /cgi-bin/.%2e/x"),
            "CVE-2021-41773"
        );
        assert_eq!(
            reason_source("browsers (claims Chrome, ja4 of curl)"),
            "browsers"
        );
        assert_eq!(reason_source("plain"), "plain");
    }

    #[test]
    fn ipv4_clients_read_as_they_arrived() {
        assert_eq!(display_ip("::ffff:203.0.113.9".into()), "203.0.113.9");
        assert_eq!(display_ip("2001:db8::1".into()), "2001:db8::1");
        assert_eq!(display_ip("::ffff:zz".into()), "::ffff:zz");
    }

    /// The ClickHouse event list filters as the Postgres one does: kind,
    /// verdict (an Enum8 there) and the address (IPv4 stored mapped).
    #[tokio::test]
    async fn clickhouse_events_filter_by_kind_verdict_and_address() -> anyhow::Result<()> {
        use std::time::Duration;
        use testcontainers::{
            core::{wait::HttpWaitStrategy, ContainerPort, WaitFor},
            runners::AsyncRunner,
            GenericImage, ImageExt,
        };
        let image = GenericImage::new("clickhouse/clickhouse-server", "26.2.5")
            .with_exposed_port(ContainerPort::Tcp(8123))
            .with_wait_for(WaitFor::http(
                HttpWaitStrategy::new("/ping")
                    .with_port(ContainerPort::Tcp(8123))
                    .with_expected_status_code(200u16),
            ))
            .with_env_var("CLICKHOUSE_DB", "shield_test")
            .with_env_var("CLICKHOUSE_PASSWORD", "test");
        let container = match image.start().await {
            Ok(container) => container,
            Err(error) => {
                eprintln!(
                    "Skipping ClickHouse Shield events test: cannot start container ({error})"
                );
                return Ok(());
            }
        };
        let port = container.get_host_port_ipv4(8123).await?;
        let client = temps_clickhouse::build_client(
            &format!("http://127.0.0.1:{port}"),
            "shield_test",
            "default",
            "test",
            temps_clickhouse::ClickHouseCompression::default(),
        );
        let mut ready = false;
        for _ in 0..50 {
            if client.query("SELECT 1").execute().await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(ready, "ClickHouse never became ready");
        // The table, and its skip indexes, as the migrations create them.
        crate::storage::clickhouse_migrations::apply_migrations(&client, "shield_test").await?;
        for (seconds, kind, verdict, ip) in [
            (10, "verdict", "block", "203.0.113.9"),
            (20, "verdict", "log", "203.0.113.9"),
            (30, "challenge_failed", "challenge", "203.0.113.9"),
            (40, "verdict", "block", "198.51.100.4"),
            (50, "challenge_issued", "challenge", "2001:db8::7"),
            (60, "verdict", "log", "198.51.100.4"),
        ] {
            client
                .query(
                    "INSERT INTO shield_events (timestamp, project_id, environment_id, request_id, \
                         kind, ip, verdict, mode, reasons, host, path, user_agent) \
                     SELECT now64(3) - toIntervalSecond(?), 1, 1, 'req', ?, toIPv6(?), ?, \
                         'selective', [], 'app.example.test', '/x', 'ua'",
                )
                .bind(seconds)
                .bind(kind)
                .bind(ip)
                .bind(verdict)
                .execute()
                .await?;
        }
        // Another environment's events never show.
        client
            .query(
                "INSERT INTO shield_events (timestamp, project_id, environment_id, request_id, \
                     kind, ip, verdict, mode, reasons, host, path, user_agent) \
                 SELECT now64(3), 1, 2, 'req', 'verdict', toIPv6('198.51.100.4'), 'block', \
                     'selective', [], 'app.example.test', '/x', 'ua'",
            )
            .execute()
            .await?;

        let stats = ClickHouseShieldStats { client };
        let list = |kind: Option<&str>, verdict: Option<&str>, ip: Option<&str>| {
            let filter = EventFilter {
                kind: kind.map(str::to_string),
                verdict: verdict.map(str::to_string),
                ip: ip.map(|ip| ip.parse().unwrap()),
            };
            let stats = &stats;
            async move {
                stats
                    .recent_events(1, 1, &filter, None, 100)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|event| (event.kind, event.verdict, event.ip))
                    .collect::<Vec<_>>()
            }
        };
        let owned = |rows: &[(&str, &str, &str)]| {
            rows.iter()
                .map(|(k, v, ip)| (k.to_string(), v.to_string(), ip.to_string()))
                .collect::<Vec<_>>()
        };

        assert_eq!(list(None, None, None).await.len(), 6);
        assert_eq!(
            list(None, Some("block"), None).await,
            owned(&[
                ("verdict", "block", "203.0.113.9"),
                ("verdict", "block", "198.51.100.4")
            ])
        );
        assert_eq!(
            list(Some("challenge_failed"), None, None).await,
            owned(&[("challenge_failed", "challenge", "203.0.113.9")])
        );
        for ip in ["198.51.100.4", "::ffff:198.51.100.4"] {
            assert_eq!(
                list(Some("verdict"), Some("log"), Some(ip)).await,
                owned(&[("verdict", "log", "198.51.100.4")]),
                "{ip}"
            );
        }
        assert_eq!(
            list(None, None, Some("2001:db8::7")).await,
            owned(&[("challenge_issued", "challenge", "2001:db8::7")])
        );

        // An address filter can skip granules: ClickHouse plans with the
        // address index from 0008_shield_events_indexes.sql.
        let plan: Vec<String> = stats
            .client
            .query(
                "EXPLAIN indexes = 1 SELECT toString(ip) AS ip FROM shield_events \
                 WHERE environment_id = 1 AND shield_events.ip = toIPv6('203.0.113.9')",
            )
            .fetch_all()
            .await?;
        assert!(
            plan.iter().any(|line| line.contains("shield_events_ip")),
            "{plan:#?}"
        );
        Ok(())
    }
}
