// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! ClickHouse implementation of [`crate::services::traits::AnalyticsEvents`].
//!
//! Always compiled. Operators activate it by setting `TEMPS_CLICKHOUSE_*`
//! env vars; the plugin layer (in `plugin.rs`) then constructs this backend
//! instead of the Timescale-backed `AnalyticsEventsService` for the read
//! path. No rebuild with a feature flag is required.
//!
//! Design choices worth knowing:
//!
//! - **Same trait, different SQL dialect.** Each `query_*` method consumes
//!   the same `*Spec` value-type as the Timescale impl and renders it into
//!   ClickHouse SQL. The trait is intentionally storage-agnostic; this file
//!   only knows about CH.
//! - **Parameter binding via `?Identifier`/`?` placeholders.** The
//!   `clickhouse` crate's typed `query()` builder substitutes values via
//!   `.bind()`. We never `format!` user-controlled values into SQL.
//! - **`final` keyword on reads.** The `events` and `sessions` tables are
//!   `ReplacingMergeTree`; without `FINAL` you can see duplicate rows from
//!   in-progress merges. Performance cost is real but correctness wins.
//! - **Gap-fill via `WITH FILL`.** Replaces TimescaleDB's
//!   `time_bucket_gapfill`. The semantics are equivalent for our
//!   requested ranges (no edge surprises since we always pass start/end).
//! - **Approximate counts.** Where Postgres uses `COUNT(DISTINCT x)`, this
//!   uses `uniq(x)` — ClickHouse's HLL-based unique cardinality. Numbers
//!   are within 1% for our scales; documented divergence vs. Timescale.
//!
//! Methods that don't have a clean CH equivalent yet return a
//! `Validation` error with a clear message so operators see exactly which
//! query they hit. Better than silently returning wrong numbers.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::TimeZone;
use clickhouse::Row;
use serde::Deserialize;
use temps_core::UtcDateTime;

use crate::services::events_service::{calculate_trend_percentage, EventsError};
use crate::services::queries::{
    ActiveVisitorsSpec, AggregatedBucketsSpec, DashboardProjectsSpec, EventTypeBreakdownSpec,
    EventsCountSpec, EventsTimelineSpec, HasEventsSpec, HourlyVisitsSpec, PropertyBreakdownSpec,
    PropertyTimelineSpec, SessionBounceSpec, SessionEventsSpec, UniqueCountsSpec,
    VisitorBucketsSpec,
};
use crate::services::traits::AnalyticsEvents;
use crate::types::{
    AggregatedBucketItem, AggregatedBucketsResponse, AggregationLevel,
    AnalyticsSessionEventsResponse, DashboardProjectsAnalyticsResponse, EventCount, EventTimeline,
    EventTypeBreakdown, ProjectDashboardAnalytics, PropertyBreakdownItem,
    PropertyBreakdownResponse, PropertyColumn, PropertyTimelineItem, PropertyTimelineResponse,
    SessionBounceCounts, SessionEvent, UniqueCountsResponse, VisitorBucket,
};

/// ClickHouse-backed analytics read implementation.
///
/// Constructed via [`temps_analytics_backend::clickhouse::ClickHouseConfig`]
/// and the matching client. Cheap to clone — wraps an `Arc<Client>`.
pub struct ClickHouseEventsBackend {
    client: Arc<clickhouse::Client>,
    /// Postgres, for the project's own hosts (not replicated to ClickHouse),
    /// which the referrer breakdown needs to drop self-referrals.
    db: Arc<sea_orm::DatabaseConnection>,
}

impl ClickHouseEventsBackend {
    pub fn new(client: Arc<clickhouse::Client>, db: Arc<sea_orm::DatabaseConnection>) -> Self {
        Self { client, db }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// CH dialect of the count expression for a given aggregation level.
/// `uniq()` is HLL-approximate; correct to within ~1% at our scale.
fn count_expr(level: AggregationLevel) -> &'static str {
    match level {
        AggregationLevel::Events => "count()",
        AggregationLevel::Sessions => "uniq(session_id)",
        AggregationLevel::Visitors => "uniq(visitor_id)",
    }
}

/// Map a `bucket_size` string from the public API to a CH `INTERVAL`.
/// Defaults to 1 hour when unspecified or unrecognized.
fn ch_interval(bucket: Option<&str>) -> &'static str {
    match bucket {
        Some("hour") | Some("1 hour") | Some("1h") => "INTERVAL 1 HOUR",
        Some("day") | Some("1 day") | Some("1d") => "INTERVAL 1 DAY",
        Some("week") | Some("1 week") | Some("1w") => "INTERVAL 1 WEEK",
        Some("month") | Some("1 month") | Some("1mo") => "INTERVAL 1 MONTH",
        Some("5 minutes") | Some("5m") => "INTERVAL 5 MINUTE",
        _ => "INTERVAL 1 HOUR",
    }
}

/// Millisecond width matching each [`ch_interval`] bucket size, for use as the
/// numeric STEP in a `WITH FILL` clause over a Unix-milliseconds column.
/// Interval values aren't castable via `toInt64(...)` in CH 24.8 ("Illegal
/// type IntervalHour of argument of function toInt64"), so STEP must be a
/// plain number matching the bucket width instead. Month has no fixed
/// length; 30 days is an approximation, consistent with this file's existing
/// "approximate is fine" tolerance for CH-backed analytics (see module docs).
fn ch_interval_step_ms(bucket: Option<&str>) -> i64 {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 86_400_000;
    match bucket {
        Some("hour") | Some("1 hour") | Some("1h") => HOUR,
        Some("day") | Some("1 day") | Some("1d") => DAY,
        Some("week") | Some("1 week") | Some("1w") => 7 * DAY,
        Some("month") | Some("1 month") | Some("1mo") => 30 * DAY,
        Some("5 minutes") | Some("5m") => 5 * MINUTE,
        _ => HOUR,
    }
}

/// Interval and fill step for a bucket the handler has already sized with
/// `check_series_points`. Anything [`ch_interval`] has no name for, such as `1 year`
/// or `15m`, runs at that size in seconds. Falling back to one hour here would return
/// far more rows than the size check allowed.
fn ch_bucket(bucket: &str) -> (String, i64) {
    let named = matches!(
        bucket,
        "hour"
            | "1 hour"
            | "1h"
            | "day"
            | "1 day"
            | "1d"
            | "week"
            | "1 week"
            | "1w"
            | "month"
            | "1 month"
            | "1mo"
            | "5 minutes"
            | "5m"
    );
    match temps_core::time_window::interval_secs(bucket).filter(|_| !named) {
        Some(secs) => (
            format!("INTERVAL {secs} SECOND"),
            secs.saturating_mul(1_000),
        ),
        None => (
            ch_interval(Some(bucket)).to_string(),
            ch_interval_step_ms(Some(bucket)),
        ),
    }
}

/// Convert a `chrono::DateTime<Utc>` to seconds since the Unix epoch — the
/// shape ClickHouse's `DateTime64(3)` parses cleanly via `fromUnixTimestamp64Milli`.
fn to_unix_milli(t: UtcDateTime) -> i64 {
    t.timestamp_millis()
}

/// Wrap any CH error in an `EventsError::Validation` with the offending
/// query name surfaced. Internal errors at this layer are nearly always
/// "CH is unhappy with our SQL or unavailable," and the user-facing
/// behaviour is the same: 500 with a useful detail.
fn ch_err(query: &str, err: clickhouse::error::Error) -> EventsError {
    EventsError::Validation(format!("clickhouse {query} failed: {err}"))
}

/// Map a [`PropertyColumn`] to a ClickHouse expression that yields the
/// grouping value. Geo columns (country/region/city) are denormalized onto
/// the events table by the fan-out worker — see
/// `ch_fanout::row_to_ch` — so we never need a JOIN at query time.
///
/// Returns the SQL expression alongside the default sentinel string used
/// when the column is empty. `'Unknown'` for everything else; the referrer
/// column keeps the raw empty key so a real hostname cannot merge into the
/// no-referrer bucket (the "Direct" label is applied to the response).
fn property_column_expr(col: PropertyColumn) -> (&'static str, &'static str) {
    use PropertyColumn::*;
    match col {
        Channel => ("channel", "Unknown"),
        DeviceType => ("device_type", "Unknown"),
        Browser => ("browser", "Unknown"),
        BrowserVersion => ("browser_version", "Unknown"),
        OperatingSystem => ("operating_system", "Unknown"),
        OperatingSystemVersion => ("operating_system_version", "Unknown"),
        UtmSource => ("utm_source", "Unknown"),
        UtmMedium => ("utm_medium", "Unknown"),
        UtmCampaign => ("utm_campaign", "Unknown"),
        UtmTerm => ("utm_term", "Unknown"),
        UtmContent => ("utm_content", "Unknown"),
        // Empty key; labelled "Direct" only when the response is built.
        ReferrerHostname => ("referrer_hostname", ""),
        Language => ("language", "Unknown"),
        EventType => ("event_type", "Unknown"),
        EventName => ("event_name", "Unknown"),
        PagePath => ("page_path", "Unknown"),
        Pathname => ("pathname", "Unknown"),
        Country => ("country", "Unknown"),
        Region => ("region", "Unknown"),
        City => ("city", "Unknown"),
    }
}

/// Map an `aggregation_level` string ("events" / "sessions" / "visitors")
/// to the matching CH count expression. Mirrors `count_expr` for
/// [`AggregationLevel`] but takes a string because property breakdowns
/// receive the level as a free-form `&str` from the wire format.
fn count_expr_str(level: &str) -> &'static str {
    match level {
        "sessions" => "uniq(session_id)",
        "visitors" => "uniq(visitor_id)",
        _ => "count()",
    }
}

// ---------------------------------------------------------------------------
// SQL builders
//
// These three queries all compute a `percentage` (and, for breakdowns, a
// `total_count`) from a ClickHouse scalar subquery `(SELECT t FROM total)`.
// ClickHouse types a scalar subquery as `Nullable(T)` — it could match zero
// rows — and that nullability propagates through the surrounding `if(...)`
// arithmetic. The `clickhouse` crate decodes a `Nullable` column as a
// null-flag byte followed by the value, but a plain `f64`/`u64` struct field
// reads only the value bytes, so the RowBinary stream desyncs and every read
// fails with "not enough data, probably a row type mismatches a database
// schema". Wrapping each such expression in `assumeNotNull(...)` makes the
// returned column non-nullable so it lines up with the row structs
// (`CountAndPercentRow`, `BreakdownRow`) that hold plain `f64`/`u64`. The
// values are logically never NULL (sum over an empty set is 0, and the `if`
// guard short-circuits on a zero total), so the assumption is always sound.
//
// Extracted into pure functions so a Docker-free unit test can assert the
// guard is present — the integration test that would otherwise catch this
// is gated on a ClickHouse container and silently skips when Docker is
// unavailable.
// ---------------------------------------------------------------------------

/// Build the `query_events_count` SQL. `level_expr` is a trusted count
/// expression from [`count_expr`]; `custom_filter` is a fixed SQL fragment
/// (empty or the page-view exclusion) — neither is user-controlled.
fn events_count_sql(level_expr: &str, custom_filter: &str) -> String {
    let not_filtered = not_excluded_by_traffic_filter();
    format!(
        r#"
            WITH total AS (
                SELECT {level_expr} AS t
                FROM events FINAL
                WHERE project_id = ?
                  AND timestamp >= fromUnixTimestamp64Milli(?)
                  AND timestamp <= fromUnixTimestamp64Milli(?)
                  AND event_name != ''
                  AND {not_filtered}
                  AND (? = 0 OR environment_id = ?)
                  {custom_filter}
            )
            SELECT
                event_name AS name,
                {level_expr} AS count,
                assumeNotNull(if((SELECT t FROM total) > 0,
                   {level_expr} / (SELECT t FROM total) * 100,
                   0)) AS percentage
            FROM events FINAL
            WHERE project_id = ?
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              AND event_name != ''
              AND {not_filtered}
              AND (? = 0 OR environment_id = ?)
              {custom_filter}
            GROUP BY event_name
            ORDER BY count DESC
            LIMIT ?
            "#
    )
}

/// ClickHouse predicate, true for an event a traffic filter did not exclude.
/// The event reports leave out only those: they never left bots out, and
/// events sent without a user agent (server-side ingestion) are stored as the
/// bot `unknown`. `crawler_name` is `''` when unset.
fn not_excluded_by_traffic_filter() -> String {
    format!(
        "NOT (is_crawler = 1 AND crawler_name IN ({}))",
        temps_entities::events::quoted_traffic_filter_names()
    )
}

/// Build the `query_events_timeline` SQL. `interval`, `level_expr` and
/// `step_ms` are fixed values chosen from the bucket size and aggregation
/// level, never user input.
fn events_timeline_sql(interval: &str, level_expr: &str, step_ms: i64) -> String {
    let not_filtered = not_excluded_by_traffic_filter();
    // CH 26+ requires toUnixTimestamp64Milli's argument to be DateTime64.
    // toStartOfInterval returns DateTime, so wrap with toDateTime64(_, 3, 'UTC').
    format!(
        r#"
            SELECT
                toUnixTimestamp64Milli(toDateTime64(toStartOfInterval(timestamp, {interval}), 3, 'UTC')) AS bucket_ms,
                {level_expr} AS count
            FROM events FINAL
            WHERE project_id = ?
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              AND {not_filtered}
              AND (? = 0 OR environment_id = ?)
              AND (? = 0 OR event_name = ?)
            GROUP BY bucket_ms
            ORDER BY bucket_ms ASC
            WITH FILL
                FROM toUnixTimestamp64Milli(toDateTime64(toStartOfInterval(fromUnixTimestamp64Milli(?), {interval}), 3, 'UTC'))
                TO toUnixTimestamp64Milli(toDateTime64(toStartOfInterval(fromUnixTimestamp64Milli(?), {interval}), 3, 'UTC')) + 1
                STEP {step_ms}
            "#
    )
}

/// Build the `query_hourly_visits` SQL. `level_expr` is a trusted count
/// expression from [`count_expr`].
fn hourly_visits_sql(level_expr: &str) -> String {
    let not_filtered = not_excluded_by_traffic_filter();
    format!(
        r#"
            SELECT
                toUnixTimestamp64Milli(toDateTime64(toStartOfHour(timestamp), 3, 'UTC')) AS bucket_ms,
                {level_expr} AS count
            FROM events FINAL
            WHERE project_id = ?
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              AND event_type = 'page_view'
              AND {not_filtered}
              AND (? = 0 OR environment_id = ?)
            GROUP BY bucket_ms
            ORDER BY bucket_ms ASC
            WITH FILL
                FROM toUnixTimestamp64Milli(toDateTime64(toStartOfHour(fromUnixTimestamp64Milli(?)), 3, 'UTC'))
                TO toUnixTimestamp64Milli(toDateTime64(toStartOfHour(fromUnixTimestamp64Milli(?)), 3, 'UTC')) + 1
                STEP 3600000
            "#
    )
}

/// Build the `query_aggregated_buckets` SQL. `interval` and `level_expr` are
/// trusted fragments from [`ch_interval`] and [`count_expr`].
fn aggregated_buckets_sql(interval: &str, level_expr: &str, step_ms: i64) -> String {
    let not_filtered = not_excluded_by_traffic_filter();
    format!(
        r#"
            SELECT
                toUnixTimestamp64Milli(toDateTime64(toStartOfInterval(timestamp, {interval}), 3, 'UTC')) AS bucket_ms,
                {level_expr} AS count
            FROM events FINAL
            WHERE project_id = ?
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              AND {not_filtered}
              AND (? = 0 OR environment_id = ?)
              AND (? = 0 OR deployment_id = ?)
            GROUP BY bucket_ms
            ORDER BY bucket_ms ASC
            WITH FILL
                FROM toUnixTimestamp64Milli(toDateTime64(toStartOfInterval(fromUnixTimestamp64Milli(?), {interval}), 3, 'UTC'))
                TO toUnixTimestamp64Milli(toDateTime64(toStartOfInterval(fromUnixTimestamp64Milli(?), {interval}), 3, 'UTC')) + 1
                STEP {step_ms}
            "#
    )
}

/// Build the `query_event_type_breakdown` SQL. `level_expr` is a trusted
/// count expression from [`count_expr`].
fn event_type_breakdown_sql(level_expr: &str) -> String {
    let not_filtered = not_excluded_by_traffic_filter();
    format!(
        r#"
            WITH total AS (
                SELECT {level_expr} AS t
                FROM events FINAL
                WHERE project_id = ?
                  AND timestamp >= fromUnixTimestamp64Milli(?)
                  AND timestamp <= fromUnixTimestamp64Milli(?)
                  AND {not_filtered}
                  AND (? = 0 OR environment_id = ?)
            )
            SELECT
                event_type AS name,
                {level_expr} AS count,
                assumeNotNull(if((SELECT t FROM total) > 0,
                   {level_expr} / (SELECT t FROM total) * 100,
                   0)) AS percentage
            FROM events FINAL
            WHERE project_id = ?
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              AND {not_filtered}
              AND (? = 0 OR environment_id = ?)
            GROUP BY event_type
            ORDER BY count DESC
            "#
    )
}

/// Build the `query_property_timeline` SQL. `interval`, `col`, `sentinel`
/// and `count_sql` are fixed allowlisted strings. With
/// `exclude_self_referrals` it takes one more bind, the site hosts, after the
/// event-name filter's.
fn property_timeline_sql(
    interval: &str,
    col: &str,
    sentinel: &str,
    count_sql: &str,
    exclude_self_referrals: bool,
) -> String {
    let self_referral_clause = if exclude_self_referrals {
        format!(
            "AND {}",
            crate::services::referrer_scope::CH_EXCLUDE_SELF_REFERRALS
        )
    } else {
        String::new()
    };
    format!(
        r#"
            SELECT
                toUnixTimestamp64Milli(toDateTime64(toStartOfInterval(timestamp, {interval}), 3, 'UTC')) AS bucket_ms,
                if({col} = '', '{sentinel}', {col}) AS value,
                {count_sql} AS count
            FROM events FINAL
            WHERE project_id = ?
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              -- Same crawler gate as the breakdown, so the chart and the table
              -- rendered next to it count the same population.
              AND (? = 1 OR is_crawler = 0)
              AND (? = 0 OR environment_id = ?)
              AND (? = 0 OR deployment_id = ?)
              AND (? = 0 OR event_name = ?)
              {self_referral_clause}
            GROUP BY bucket_ms, value
            ORDER BY bucket_ms ASC, count DESC
            "#
    )
}

/// One `query_property_timeline` item. The referrer column groups on the raw
/// empty key ([`property_column_expr`]); the "Direct" label is applied here,
/// as in the breakdown, so both responses name the no-referrer bucket alike.
fn timeline_item(
    bucket_ms: i64,
    value: String,
    count: u64,
    is_referrer: bool,
) -> PropertyTimelineItem {
    PropertyTimelineItem {
        // Match Timescale impl: ISO-8601 with timezone (`to_rfc3339`).
        timestamp: from_unix_milli(bucket_ms).to_rfc3339(),
        value: crate::services::referrer_scope::label_if_referrer(is_referrer, value),
        count: count as i64,
    }
}

/// Build the `query_property_breakdown` SQL. `col`/`sentinel` come from the
/// allowlisted [`property_column_expr`] and `count_sql` from [`count_expr_str`]
/// — all three are fixed strings, never raw user input.
fn property_breakdown_sql(
    col: &str,
    sentinel: &str,
    count_sql: &str,
    exclude_self_referrals: bool,
) -> String {
    let self_referral_clause = if exclude_self_referrals {
        format!(
            "AND {}",
            crate::services::referrer_scope::CH_EXCLUDE_SELF_REFERRALS
        )
    } else {
        String::new()
    };
    format!(
        r#"
            WITH value_counts AS (
                SELECT
                    if({col} = '', '{sentinel}', {col}) AS value,
                    {count_sql} AS count
                FROM events FINAL
                WHERE project_id = ?
                  AND timestamp >= fromUnixTimestamp64Milli(?)
                  AND timestamp <= fromUnixTimestamp64Milli(?)
                  -- Crawlers excluded unless the caller opts in, matching the
                  -- Postgres impl so the two backends report one population.
                  AND (? = 1 OR is_crawler = 0)
                  AND (? = 0 OR environment_id = ?)
                  AND (? = 0 OR deployment_id = ?)
                  AND (? = 0 OR event_name = ?)
                  AND (? = 0 OR country = ?)
                  AND (? = 0 OR region = ?)
                  AND (? = 0 OR browser = ?)
                  AND (? = 0 OR operating_system = ?)
                  AND (? = 0 OR channel = ?)
                  AND (? = 0 OR ifNull(event_name, '') NOT IN ('', 'page_view', 'page_leave', 'heartbeat'))
                  AND (? = 0
                       OR (? = 1 AND referrer_hostname = ?)
                       OR (? = 2 AND referrer_hostname = ''))
                  {self_referral_clause}
                GROUP BY value
                HAVING count > 0
            ),
            total AS (SELECT sum(count) AS t FROM value_counts)
            SELECT
                value,
                count,
                assumeNotNull(if((SELECT t FROM total) > 0,
                   count / (SELECT t FROM total) * 100,
                   0)) AS percentage,
                assumeNotNull((SELECT t FROM total)) AS total_count
            FROM value_counts
            ORDER BY count DESC
            LIMIT ?
            "#
    )
}

// ---------------------------------------------------------------------------
// Row types
// ---------------------------------------------------------------------------

#[derive(Row, Deserialize)]
struct CountAndPercentRow {
    name: String,
    count: u64,
    percentage: f64,
}

#[derive(Row, Deserialize)]
struct BucketRow {
    /// Stored as Unix millis so we don't fight the `clickhouse` crate's
    /// limited timezone support.
    bucket_ms: i64,
    count: u64,
}

/// One exported event; see [`crate::types::ExportEvent`].
#[derive(Row, Deserialize)]
struct EventPageRow {
    event_id: i64,
    ts_ms: i64,
    environment_id: Option<i32>,
    session_id: String,
    visitor_id: Option<i32>,
    event_type: String,
    event_name: String,
    pathname: String,
    page_title: String,
    referrer_hostname: String,
    channel: String,
    utm_source: String,
    utm_medium: String,
    utm_campaign: String,
    browser: String,
    operating_system: String,
    device_type: String,
    country: String,
    language: String,
    props: String,
}

#[derive(Row, Deserialize)]
struct ScalarU64 {
    value: u64,
}

#[derive(Row, Deserialize)]
struct VisitorBucketRow {
    b: i64,
    visitors: u64,
}

#[derive(Row, Deserialize)]
struct RetentionSizeRow {
    cohort: i64,
    segment: Option<String>,
    visitors: u64,
}

#[derive(Row, Deserialize)]
struct RetentionCellRow {
    cohort: i64,
    segment: Option<String>,
    period: i64,
    visitors: u64,
}

#[derive(Row, Deserialize)]
struct BounceRow {
    sessions: u64,
    bounced_sessions: u64,
}

#[derive(Row, Deserialize)]
struct ScalarU8 {
    value: u8,
}

// Session event row matches the SELECT order in `query_session_events`.
#[derive(Row, Deserialize)]
struct SessionEventRow {
    event_id: i64,
    event_name: String,
    event_type: String,
    event_data: String,
    timestamp_ms: i64,
    page_url: String,
    page_title: String,
}

// ---------------------------------------------------------------------------
// Trait impl
// ---------------------------------------------------------------------------

#[async_trait]
impl AnalyticsEvents for ClickHouseEventsBackend {
    async fn query_events_count(&self, q: EventsCountSpec) -> Result<Vec<EventCount>, EventsError> {
        let level_expr = count_expr(q.aggregation_level);
        let custom_filter = if q.custom_events_only {
            "AND event_name NOT IN ('page_view', 'page_leave', 'heartbeat')"
        } else {
            ""
        };

        let sql = events_count_sql(level_expr, custom_filter);

        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);

        let rows = self
            .client
            .query(&sql)
            // total subquery binds
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            // outer query binds
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(q.limit as u32)
            .fetch_all::<CountAndPercentRow>()
            .await
            .map_err(|e| ch_err("query_events_count", e))?;

        Ok(rows
            .into_iter()
            .map(|r| EventCount {
                event_name: r.name,
                count: r.count as i64,
                percentage: r.percentage,
            })
            .collect())
    }

    async fn query_session_events(
        &self,
        q: SessionEventsSpec,
    ) -> Result<Option<AnalyticsSessionEventsResponse>, EventsError> {
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);

        let sql = r#"
            SELECT
                event_id AS event_id,
                ifNull(event_name, '') AS event_name,
                event_type,
                ifNull(props, '') AS event_data,
                toUnixTimestamp64Milli(timestamp) AS timestamp_ms,
                ifNull(href, '') AS page_url,
                ifNull(page_title, '') AS page_title
            FROM events FINAL
            WHERE session_id = ?
              AND project_id = ?
              AND (? = 0 OR environment_id = ?)
            ORDER BY timestamp ASC
        "#;

        let rows = self
            .client
            .query(sql)
            .bind(&q.session_id)
            .bind(q.scope.project_id)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .fetch_all::<SessionEventRow>()
            .await
            .map_err(|e| ch_err("query_session_events", e))?;

        if rows.is_empty() {
            return Ok(None);
        }

        let total_events = rows.len();
        let events = rows
            .into_iter()
            .map(|r| SessionEvent {
                id: r.event_id as i32,
                event_name: empty_to_none(r.event_name),
                event_type: Some(r.event_type),
                event_data: serde_json::from_str(&r.event_data).ok(),
                timestamp: format_unix_milli(r.timestamp_ms),
                page_url: empty_to_none(r.page_url),
                page_title: empty_to_none(r.page_title),
            })
            .collect();

        Ok(Some(AnalyticsSessionEventsResponse {
            session_id: q.session_id,
            events,
            total_events,
        }))
    }

    async fn query_has_events(&self, q: HasEventsSpec) -> Result<bool, EventsError> {
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);

        let row = self
            .client
            .query(
                r#"
                SELECT toUInt8(count() > 0) AS value
                FROM events
                WHERE project_id = ?
                  AND (? = 0 OR environment_id = ?)
                LIMIT 1
                "#,
            )
            .bind(q.scope.project_id)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .fetch_one::<ScalarU8>()
            .await
            .map_err(|e| ch_err("query_has_events", e))?;

        Ok(row.value != 0)
    }

    async fn query_event_type_breakdown(
        &self,
        q: EventTypeBreakdownSpec,
    ) -> Result<Vec<EventTypeBreakdown>, EventsError> {
        let level_expr = count_expr(q.aggregation_level);
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);

        let sql = event_type_breakdown_sql(level_expr);

        let rows = self
            .client
            .query(&sql)
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .fetch_all::<CountAndPercentRow>()
            .await
            .map_err(|e| ch_err("query_event_type_breakdown", e))?;

        Ok(rows
            .into_iter()
            .map(|r| EventTypeBreakdown {
                event_type: r.name,
                count: r.count as i64,
                percentage: r.percentage,
            })
            .collect())
    }

    async fn query_events_timeline(
        &self,
        q: EventsTimelineSpec,
    ) -> Result<Vec<EventTimeline>, EventsError> {
        let level_expr = count_expr(q.aggregation_level);

        // Auto-detect bucket size if not provided. Same heuristic as the
        // Timescale impl so dashboards pick the same granularity.
        let duration = q.range.end - q.range.start;
        let bucket_size = q
            .bucket_size
            .as_deref()
            .unwrap_or(if duration.num_days() <= 1 {
                "hour"
            } else if duration.num_days() <= 30 {
                "day"
            } else {
                "week"
            });
        let interval = match bucket_size {
            "hour" => "INTERVAL 1 HOUR",
            "day" => "INTERVAL 1 DAY",
            _ => "INTERVAL 1 WEEK",
        };
        // `bucket_ms` is a numeric (Unix-milliseconds) column, so WITH FILL's STEP
        // must be a plain number, not an Interval value -- `toInt64(INTERVAL 1
        // HOUR)` fails in CH 24.8 with "Illegal type IntervalHour of argument of
        // function toInt64". Interval types aren't castable that way; step by the
        // equivalent millisecond count instead.
        let step_ms: i64 = match bucket_size {
            "hour" => 3_600_000,
            "day" => 86_400_000,
            _ => 604_800_000,
        };

        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let event_filter_flag: i32 = q.event_name.as_ref().map(|_| 1).unwrap_or(0);
        let event_filter_value: String = q.event_name.clone().unwrap_or_default();
        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);

        let sql = events_timeline_sql(interval, level_expr, step_ms);

        let rows = self
            .client
            .query(&sql)
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(event_filter_flag)
            .bind(&event_filter_value)
            .bind(start_ms)
            .bind(end_ms)
            .fetch_all::<BucketRow>()
            .await
            .map_err(|e| ch_err("query_events_timeline", e))?;

        Ok(rows
            .into_iter()
            .map(|r| EventTimeline {
                date: from_unix_milli(r.bucket_ms),
                count: r.count as i64,
            })
            .collect())
    }

    async fn query_property_breakdown(
        &self,
        q: PropertyBreakdownSpec,
    ) -> Result<PropertyBreakdownResponse, EventsError> {
        let (col, sentinel) = property_column_expr(q.group_by_column.clone());
        let count_sql = count_expr_str(&q.aggregation_level);
        let group_by_str = q.group_by_column.as_str().to_string();

        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let dep_filter_flag: i32 = q.scope.deployment_id.map(|_| 1).unwrap_or(0);
        let dep_filter_value: i32 = q.scope.deployment_id.unwrap_or(0);
        let event_filter_flag: i32 = q.event_name.as_ref().map(|_| 1).unwrap_or(0);
        let event_filter_value = q.event_name.clone().unwrap_or_default();
        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);
        let crawler_flag: i32 = i32::from(q.include_crawlers);

        // Drill-down filters mirror the Postgres impl. Every filter is
        // optional; the (flag = 0 OR column = value) idiom keeps the SQL
        // shape constant regardless of which filters are populated.
        let f = q.filters.clone().unwrap_or_default();
        let f_country_flag = i32::from(f.country.is_some());
        let f_country_value = f.country.clone().unwrap_or_default();
        let f_region_flag = i32::from(f.region.is_some());
        let f_region_value = f.region.clone().unwrap_or_default();
        let f_browser_flag = i32::from(f.browser.is_some());
        let f_browser_value = f.browser.clone().unwrap_or_default();
        let f_os_flag = i32::from(f.operating_system.is_some());
        let f_os_value = f.operating_system.clone().unwrap_or_default();
        let f_channel_flag = i32::from(f.channel.is_some());
        let f_channel_value = f.channel.clone().unwrap_or_default();
        // 'Direct' is the sentinel for "no referrer" — match it as empty
        // string since CH stores empty referrer_hostname as ''.
        let (f_referrer_flag, f_referrer_value) = match f.referrer.as_deref() {
            None => (0, String::new()),
            Some("Direct") => (2, String::new()),
            Some(other) => (1, other.to_string()),
        };

        // Self-referrals (the project's own hosts, subdomains and per-event
        // hostname) are dropped for the referrer breakdown, with the same
        // dot-boundary rule as channel classification, for the referrer
        // breakdown and the drill-down under one referrer; the same gate as
        // the Postgres path.
        let is_referrer = matches!(q.group_by_column, PropertyColumn::ReferrerHostname);
        let exclude_self_referrals =
            crate::services::referrer_scope::excludes_self_referrals(is_referrer, &f);
        let site_hosts = crate::services::referrer_scope::load_site_hosts_if(
            exclude_self_referrals,
            self.db.as_ref(),
            q.scope.project_id,
        )
        .await?;
        let sql = property_breakdown_sql(col, sentinel, count_sql, exclude_self_referrals);

        #[derive(Row, Deserialize)]
        struct BreakdownRow {
            value: String,
            count: u64,
            percentage: f64,
            total_count: u64,
        }

        let mut query = self
            .client
            .query(&sql)
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            // Must stay adjacent to the `(? = 1 OR is_crawler = 0)` gate: the
            // CH driver binds positionally, so bind order IS the contract.
            .bind(crawler_flag)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(dep_filter_flag)
            .bind(dep_filter_value)
            .bind(event_filter_flag)
            .bind(&event_filter_value)
            .bind(f_country_flag)
            .bind(&f_country_value)
            .bind(f_region_flag)
            .bind(&f_region_value)
            .bind(f_browser_flag)
            .bind(&f_browser_value)
            .bind(f_os_flag)
            .bind(&f_os_value)
            .bind(f_channel_flag)
            .bind(&f_channel_value)
            .bind(i32::from(f.custom_events_only))
            // Referrer filter has three states (none / equality / direct-only)
            // so it gets three params; matched by the (? = 0 OR …) chain.
            .bind(f_referrer_flag)
            .bind(f_referrer_flag)
            .bind(&f_referrer_value)
            .bind(f_referrer_flag);
        if exclude_self_referrals {
            query = query.bind(&site_hosts);
        }
        if let Some(size) =
            crate::services::referrer_scope::ch_max_query_size_for(&sql, &site_hosts)
        {
            query = query.with_setting("max_query_size", size.to_string());
        }
        let rows = query
            .bind(q.limit as u32)
            .fetch_all::<BreakdownRow>()
            .await
            .map_err(|e| ch_err("query_property_breakdown", e))?;

        let total = rows.first().map(|r| r.total_count as i64).unwrap_or(0);
        Ok(PropertyBreakdownResponse {
            property: group_by_str,
            items: rows
                .into_iter()
                .map(|r| PropertyBreakdownItem {
                    value: crate::services::referrer_scope::label_if_referrer(is_referrer, r.value),
                    count: r.count as i64,
                    percentage: r.percentage,
                })
                .collect(),
            total,
        })
    }

    async fn query_property_timeline(
        &self,
        q: PropertyTimelineSpec,
    ) -> Result<PropertyTimelineResponse, EventsError> {
        let (col, sentinel) = property_column_expr(q.group_by_column.clone());
        let count_sql = count_expr_str(&q.aggregation_level);
        let group_by_str = q.group_by_column.as_str().to_string();
        let is_referrer = matches!(q.group_by_column, PropertyColumn::ReferrerHostname);

        // Bucket auto-detection mirrors the Postgres impl so dashboards
        // pick the same granularity at the same range widths.
        let duration_days = (q.range.end - q.range.start).num_days();
        let bucket_label = q.bucket_size.clone().unwrap_or_else(|| {
            if duration_days <= 1 {
                "1 hour".to_string()
            } else if duration_days <= 7 {
                "1 day".to_string()
            } else if duration_days <= 60 {
                "1 week".to_string()
            } else {
                "1 month".to_string()
            }
        });
        let interval = ch_interval(Some(bucket_label.as_str()));

        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let dep_filter_flag: i32 = q.scope.deployment_id.map(|_| 1).unwrap_or(0);
        let dep_filter_value: i32 = q.scope.deployment_id.unwrap_or(0);
        let event_filter_flag: i32 = q.event_name.as_ref().map(|_| 1).unwrap_or(0);
        let event_filter_value = q.event_name.clone().unwrap_or_default();
        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);

        // Same self-referral rule as the breakdown, so the referrer chart and
        // the table beside it count the same events. No channel filter here.
        let exclude_self_referrals = crate::services::referrer_scope::excludes_self_referrals(
            is_referrer,
            &crate::types::PropertyBreakdownFilters::default(),
        );
        let site_hosts = crate::services::referrer_scope::load_site_hosts_if(
            exclude_self_referrals,
            self.db.as_ref(),
            q.scope.project_id,
        )
        .await?;
        let sql = property_timeline_sql(interval, col, sentinel, count_sql, exclude_self_referrals);

        #[derive(Row, Deserialize)]
        struct TimelineRow {
            bucket_ms: i64,
            value: String,
            count: u64,
        }

        let mut query = self
            .client
            .query(&sql)
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            // Positional: must stay adjacent to its `(? = 1 OR is_crawler = 0)`.
            .bind(i32::from(q.include_crawlers))
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(dep_filter_flag)
            .bind(dep_filter_value)
            .bind(event_filter_flag)
            .bind(&event_filter_value);
        if exclude_self_referrals {
            query = query.bind(&site_hosts);
        }
        if let Some(size) =
            crate::services::referrer_scope::ch_max_query_size_for(&sql, &site_hosts)
        {
            query = query.with_setting("max_query_size", size.to_string());
        }
        let rows = query
            .fetch_all::<TimelineRow>()
            .await
            .map_err(|e| ch_err("query_property_timeline", e))?;

        Ok(PropertyTimelineResponse {
            property: group_by_str,
            bucket_size: bucket_label,
            items: rows
                .into_iter()
                .map(|r| timeline_item(r.bucket_ms, r.value, r.count, is_referrer))
                .collect(),
        })
    }

    async fn query_active_visitors(&self, q: ActiveVisitorsSpec) -> Result<i64, EventsError> {
        // 5-minute live window. Counts identified (non-anonymous, non-crawler)
        // visitors, matching the `get_live_visitors` list definition.
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let dep_filter_flag: i32 = q.scope.deployment_id.map(|_| 1).unwrap_or(0);
        let dep_filter_value: i32 = q.scope.deployment_id.unwrap_or(0);

        let row = self
            .client
            .query(
                r#"
                SELECT uniqIf(visitor_id, visitor_id IS NOT NULL) AS value
                FROM events FINAL
                WHERE project_id = ?
                  AND (? = 0 OR environment_id = ?)
                  AND (? = 0 OR deployment_id = ?)
                  AND timestamp >= now64() - INTERVAL 5 MINUTE
                  AND is_crawler = 0
                "#,
            )
            .bind(q.scope.project_id)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(dep_filter_flag)
            .bind(dep_filter_value)
            .fetch_one::<ScalarU64>()
            .await
            .map_err(|e| ch_err("query_active_visitors", e))?;

        Ok(row.value as i64)
    }

    async fn query_hourly_visits(
        &self,
        q: HourlyVisitsSpec,
    ) -> Result<Vec<EventTimeline>, EventsError> {
        let level_expr = count_expr(q.aggregation_level);
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);

        let sql = hourly_visits_sql(level_expr);

        let rows = self
            .client
            .query(&sql)
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(start_ms)
            .bind(end_ms)
            .fetch_all::<BucketRow>()
            .await
            .map_err(|e| ch_err("query_hourly_visits", e))?;

        Ok(rows
            .into_iter()
            .map(|r| EventTimeline {
                date: from_unix_milli(r.bucket_ms),
                count: r.count as i64,
            })
            .collect())
    }

    async fn query_visitor_buckets(
        &self,
        q: VisitorBucketsSpec,
    ) -> Result<Vec<VisitorBucket>, EventsError> {
        if q.bucket_secs <= 0 {
            return Err(EventsError::Validation(format!(
                "bucket_secs must be positive (got {})",
                q.bucket_secs
            )));
        }
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        // `uniqExact`, not `uniq`: the counts must match Timescale's.
        let sql = r#"
            SELECT intDiv(toInt64(toUnixTimestamp(timestamp)), ?) AS b,
                   uniqExact(visitor_id) AS visitors
            FROM events FINAL
            WHERE project_id = ?
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp < fromUnixTimestamp64Milli(?)
              AND event_type = 'page_view'
              AND is_crawler = 0
              AND visitor_id IS NOT NULL
              AND (? = 0 OR environment_id = ?)
            GROUP BY b
            ORDER BY b
        "#;
        let rows = self
            .client
            .query(sql)
            .bind(q.bucket_secs)
            .bind(q.scope.project_id)
            .bind(to_unix_milli(q.range.start))
            .bind(to_unix_milli(q.range.end))
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .fetch_all::<VisitorBucketRow>()
            .await
            .map_err(|e| ch_err("query_visitor_buckets", e))?;
        Ok(rows
            .into_iter()
            .map(|r| VisitorBucket {
                bucket_start_secs: r.b.saturating_mul(q.bucket_secs),
                visitors: r.visitors as i64,
            })
            .collect())
    }

    async fn count_event_pages(
        &self,
        q: crate::services::queries::EventPageSpec,
        cap: u64,
    ) -> Result<u64, EventsError> {
        q.validate().map_err(EventsError::Validation)?;
        let (after_flag, after_ms, after_id) = match q.after {
            Some((at, id)) => (1i32, to_unix_milli(at), id),
            None => (0, 0, 0),
        };
        let count = self
            .client
            .query(
                "SELECT count() FROM ( \
                     SELECT 1 FROM events FINAL \
                     WHERE project_id = ? AND timestamp >= fromUnixTimestamp64Milli(?) \
                       AND timestamp < fromUnixTimestamp64Milli(?) \
                       AND (? = 0 OR environment_id = ?) AND (? = 0 OR event_name = ?) \
                       AND (? = 1 OR is_crawler = 0) \
                       AND (? = 0 OR (timestamp, event_id) > (fromUnixTimestamp64Milli(?), ?)) \
                     LIMIT ? \
                 )",
            )
            .bind(q.scope.project_id)
            .bind(to_unix_milli(q.start))
            .bind(to_unix_milli(q.end))
            .bind(i32::from(q.scope.environment_id.is_some()))
            .bind(q.scope.environment_id.unwrap_or(0))
            .bind(i32::from(q.event_name.is_some()))
            .bind(q.event_name.clone().unwrap_or_default())
            .bind(i32::from(q.include_crawlers))
            .bind(after_flag)
            .bind(after_ms)
            .bind(after_id)
            .bind(cap)
            .fetch_one::<u64>()
            .await
            .map_err(|e| ch_err("count_event_pages", e))?;
        Ok(count)
    }

    async fn query_event_page(
        &self,
        q: crate::services::queries::EventPageSpec,
    ) -> Result<Vec<crate::types::ExportEvent>, EventsError> {
        q.validate().map_err(EventsError::Validation)?;
        // The sort key is (project_id, timestamp, event_name, event_id), so
        // a page is a range read in order; FINAL folds re-ingested rows.
        let sql = format!(
            "SELECT event_id, toUnixTimestamp64Milli(timestamp) AS ts_ms, environment_id, \
                    session_id, visitor_id, toString(event_type) AS event_type, \
                    toString(event_name) AS event_name, pathname, page_title, referrer_hostname, \
                    toString(channel) AS channel, toString(utm_source) AS utm_source, \
                    toString(utm_medium) AS utm_medium, toString(utm_campaign) AS utm_campaign, \
                    toString(browser) AS browser, toString(operating_system) AS operating_system, \
                    toString(device_type) AS device_type, toString(country) AS country, \
                    toString(language) AS language, props \
             FROM events FINAL \
             WHERE project_id = ? AND timestamp >= fromUnixTimestamp64Milli(?) \
               AND timestamp < fromUnixTimestamp64Milli(?) \
               AND (? = 0 OR environment_id = ?) AND (? = 0 OR event_name = ?) \
               AND (? = 1 OR is_crawler = 0) \
               AND (? = 0 OR (timestamp, event_id) > (fromUnixTimestamp64Milli(?), ?)) \
             ORDER BY timestamp, event_id \
             LIMIT {}",
            q.limit
        );
        let (after_flag, after_ms, after_id) = match q.after {
            Some((at, id)) => (1i32, to_unix_milli(at), id),
            None => (0, 0, 0),
        };
        let rows = self
            .client
            .query(&sql)
            .bind(q.scope.project_id)
            .bind(to_unix_milli(q.start))
            .bind(to_unix_milli(q.end))
            .bind(i32::from(q.scope.environment_id.is_some()))
            .bind(q.scope.environment_id.unwrap_or(0))
            .bind(i32::from(q.event_name.is_some()))
            .bind(q.event_name.clone().unwrap_or_default())
            .bind(i32::from(q.include_crawlers))
            .bind(after_flag)
            .bind(after_ms)
            .bind(after_id)
            .fetch_all::<EventPageRow>()
            .await
            .map_err(|e| ch_err("query_event_page", e))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                crate::types::ExportEvent {
                    id: r.event_id,
                    timestamp: from_unix_milli(r.ts_ms),
                    environment_id: r.environment_id,
                    session_id: Some(r.session_id),
                    visitor_id: r.visitor_id,
                    event_type: r.event_type,
                    event_name: Some(r.event_name),
                    pathname: r.pathname,
                    page_title: Some(r.page_title),
                    referrer_hostname: Some(r.referrer_hostname),
                    channel: Some(r.channel),
                    utm_source: Some(r.utm_source),
                    utm_medium: Some(r.utm_medium),
                    utm_campaign: Some(r.utm_campaign),
                    browser: Some(r.browser),
                    operating_system: Some(r.operating_system),
                    device_type: Some(r.device_type),
                    country: Some(r.country),
                    language: Some(r.language),
                    properties: Some(r.props),
                }
                .normalized()
            })
            .collect())
    }

    async fn query_retention(
        &self,
        q: crate::services::queries::RetentionSpec,
    ) -> Result<crate::types::RetentionMatrix, EventsError> {
        use crate::services::queries::{
            RetentionSplit, RETENTION_PERIOD_SECS, RETENTION_SAMPLE_MODULUS,
            RETENTION_SAMPLE_MULTIPLIER,
        };
        q.validate().map_err(EventsError::Validation)?;
        let flag_key =
            match &q.split {
                None => None,
                Some(RetentionSplit::FlagVariant { flag_key }) => Some(flag_key.clone()),
                Some(RetentionSplit::ErrorInFirstSession) => return Err(EventsError::Validation(
                    "Retention split by errors in the first session is not supported when events \
                     are read from ClickHouse: error events live in PostgreSQL"
                        .into(),
                )),
            };
        // Numbers are validated and inlined; strings are bound.
        let t0 = q.start.timestamp();
        let week = RETENTION_PERIOD_SECS;
        let start_ms = to_unix_milli(q.start);
        let cohort_end_ms = to_unix_milli(q.cohort_end());
        let read_end_ms = to_unix_milli(q.read_end());
        let env_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_value: i32 = q.scope.environment_id.unwrap_or(0);
        let start_named: i32 = i32::from(q.start_event.is_some());
        let return_named: i32 = i32::from(q.return_event.is_some());
        // `uniqExact` and `min`, so the counts match Timescale's.
        let all_cohort_sql = format!(
            "SELECT assumeNotNull(visitor_id) AS vid, min(timestamp) AS first_at, \
                    intDiv(toInt64(toUnixTimestamp(min(timestamp))) - {t0}, {week}) AS cohort \
             FROM events FINAL \
             WHERE project_id = ? AND timestamp >= fromUnixTimestamp64Milli(?) \
               AND timestamp < fromUnixTimestamp64Milli(?) \
               AND is_crawler = 0 AND visitor_id IS NOT NULL AND (? = 0 OR environment_id = ?) \
               AND ((? = 0 AND event_type = 'page_view') OR (? = 1 AND event_name = ?)) \
             GROUP BY vid"
        );
        // A split reads at most `split_visitor_cap` visitors, in the hash
        // order the Timescale backend also uses (the same integers).
        let cohort_sql = match q.sample_limit() {
            Some(cap) => format!(
                "SELECT * FROM ({all_cohort_sql}) \
                 ORDER BY (toInt64(vid) * {RETENTION_SAMPLE_MULTIPLIER}) % {RETENTION_SAMPLE_MODULUS}, vid \
                 LIMIT {cap}"
            ),
            None => all_cohort_sql.clone(),
        };
        let (segment_join, segment_expr) = if flag_key.is_some() {
            (
                "LEFT JOIN ( \
                     SELECT assumeNotNull(visitor_id) AS vid, \
                            argMin(JSONExtractString(props, 'variant'), timestamp) AS segment \
                     FROM events FINAL \
                     WHERE project_id = ? AND timestamp >= fromUnixTimestamp64Milli(?) \
                       AND timestamp < fromUnixTimestamp64Milli(?) AND visitor_id IS NOT NULL \
                       AND (? = 0 OR environment_id = ?) \
                       AND event_name = 'flag_exposure' \
                       AND JSONExtractString(props, 'flag_key') = ? \
                     GROUP BY vid \
                 ) AS s ON s.vid = c.vid",
                "s.segment",
            )
        } else {
            ("", "CAST(NULL, 'Nullable(String)')")
        };
        let bind_cohort = |query: clickhouse::query::Query| {
            query
                .bind(q.scope.project_id)
                .bind(start_ms)
                .bind(cohort_end_ms)
                .bind(env_flag)
                .bind(env_value)
                .bind(start_named)
                .bind(start_named)
                .bind(q.start_event.clone().unwrap_or_default())
        };
        let bind_segment = |query: clickhouse::query::Query| match &flag_key {
            Some(key) => query
                .bind(q.scope.project_id)
                .bind(start_ms)
                .bind(read_end_ms)
                .bind(env_flag)
                .bind(env_value)
                .bind(key.clone()),
            None => query,
        };

        let sizes_sql = format!(
            "SELECT c.cohort AS cohort, {segment_expr} AS segment, uniqExact(c.vid) AS visitors \
             FROM ({cohort_sql}) AS c {segment_join} \
             GROUP BY cohort, segment \
             SETTINGS join_use_nulls = 1"
        );
        let sizes = bind_segment(bind_cohort(self.client.query(&sizes_sql)))
            .fetch_all::<RetentionSizeRow>()
            .await
            .map_err(|e| ch_err("query_retention sizes", e))?;

        let periods = q.periods;
        let cells_sql = format!(
            "SELECT c.cohort AS cohort, {segment_expr} AS segment, e.week - c.cohort AS period, \
                    uniqExact(c.vid) AS visitors \
             FROM ({cohort_sql}) AS c \
             INNER JOIN ( \
                 SELECT assumeNotNull(visitor_id) AS vid, timestamp AS ts, \
                        intDiv(toInt64(toUnixTimestamp(timestamp)) - {t0}, {week}) AS week \
                 FROM events FINAL \
                 WHERE project_id = ? AND timestamp >= fromUnixTimestamp64Milli(?) \
                   AND timestamp < fromUnixTimestamp64Milli(?) \
                   AND is_crawler = 0 AND visitor_id IS NOT NULL \
                   AND (? = 0 OR environment_id = ?) \
                   AND ((? = 0 AND event_type = 'page_view') OR (? = 1 AND event_name = ?)) \
             ) AS e ON e.vid = c.vid \
             {segment_join} \
             WHERE e.ts >= c.first_at \
             GROUP BY cohort, segment, period \
             HAVING period >= 0 AND period <= {periods} \
             SETTINGS join_use_nulls = 1"
        );
        let cells = bind_segment(
            bind_cohort(self.client.query(&cells_sql))
                .bind(q.scope.project_id)
                .bind(start_ms)
                .bind(read_end_ms)
                .bind(env_flag)
                .bind(env_value)
                .bind(return_named)
                .bind(return_named)
                .bind(q.return_event.clone().unwrap_or_default()),
        )
        .fetch_all::<RetentionCellRow>()
        .await
        .map_err(|e| ch_err("query_retention cells", e))?;

        let visitors_total = match q.sample_limit() {
            Some(_) => {
                let total = bind_cohort(
                    self.client
                        .query(&format!("SELECT count() FROM ({all_cohort_sql})")),
                )
                .fetch_one::<u64>()
                .await
                .map_err(|e| ch_err("query_retention total", e))?;
                i64::try_from(total).unwrap_or(i64::MAX)
            }
            None => sizes.iter().map(|r| r.visitors as i64).sum(),
        };
        let sampled = q
            .sample_limit()
            .is_some_and(|cap| visitors_total > i64::from(cap));
        Ok(crate::types::RetentionMatrix {
            visitors_total,
            sampled,
            sizes: sizes
                .into_iter()
                .map(|r| crate::types::RetentionCohortSize {
                    cohort: r.cohort.max(0) as u32,
                    segment: r.segment,
                    visitors: r.visitors as i64,
                })
                .collect(),
            cells: cells
                .into_iter()
                .map(|r| crate::types::RetentionCell {
                    cohort: r.cohort.max(0) as u32,
                    segment: r.segment,
                    period: r.period.max(0) as u32,
                    visitors: r.visitors as i64,
                })
                .collect(),
        }
        .sorted())
    }

    async fn query_session_bounce(
        &self,
        q: SessionBounceSpec,
    ) -> Result<SessionBounceCounts, EventsError> {
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let dep_filter_flag: i32 = q.scope.deployment_id.map(|_| 1).unwrap_or(0);
        let dep_filter_value: i32 = q.scope.deployment_id.unwrap_or(0);
        // Exact counts (not `uniq`), so the numbers match the Timescale
        // implementation row for row.
        let sql = r#"
            SELECT count() AS sessions, countIf(page_views = 1) AS bounced_sessions
            FROM (
                SELECT if(startsWith(session_id, 'v2|'), splitByChar('|', session_id)[2], session_id)
                           AS session_key,
                       count() AS page_views
                FROM events FINAL
                WHERE project_id = ?
                  AND timestamp >= fromUnixTimestamp64Milli(?)
                  AND timestamp < fromUnixTimestamp64Milli(?)
                  AND event_type = 'page_view'
                  AND is_crawler = 0
                  AND notEmpty(session_id)
                  AND (? = 0 OR environment_id = ?)
                  AND (? = 0 OR deployment_id = ?)
                GROUP BY session_key
            )
        "#;
        let row = self
            .client
            .query(sql)
            .bind(q.scope.project_id)
            .bind(to_unix_milli(q.range.start))
            .bind(to_unix_milli(q.range.end))
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(dep_filter_flag)
            .bind(dep_filter_value)
            .fetch_one::<BounceRow>()
            .await
            .map_err(|e| ch_err("query_session_bounce", e))?;
        Ok(SessionBounceCounts {
            sessions: row.sessions as i64,
            bounced_sessions: row.bounced_sessions as i64,
        })
    }

    async fn query_unique_counts(
        &self,
        q: UniqueCountsSpec,
    ) -> Result<UniqueCountsResponse, EventsError> {
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let dep_filter_flag: i32 = q.scope.deployment_id.map(|_| 1).unwrap_or(0);
        let dep_filter_value: i32 = q.scope.deployment_id.unwrap_or(0);
        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);

        if q.metric == "returning_visitors" {
            let sql = r#"
                SELECT uniq(visitor_id) AS value
                FROM events FINAL
                WHERE project_id = ?
                  AND timestamp >= fromUnixTimestamp64Milli(?)
                  AND timestamp <= fromUnixTimestamp64Milli(?)
                  AND visitor_id IS NOT NULL
                  AND event_type = 'page_view'
                  AND is_crawler = 0
                  AND (? = 0 OR environment_id = ?)
                  AND (? = 0 OR deployment_id = ?)
                  AND visitor_id IN (
                      SELECT visitor_id
                      FROM events FINAL
                      WHERE project_id = ?
                        AND timestamp < fromUnixTimestamp64Milli(?)
                        AND visitor_id IS NOT NULL
                        AND event_type = 'page_view'
                        AND is_crawler = 0
                        AND (? = 0 OR environment_id = ?)
                        AND (? = 0 OR deployment_id = ?)
                  )
            "#;

            let row = self
                .client
                .query(sql)
                .bind(q.scope.project_id)
                .bind(start_ms)
                .bind(end_ms)
                .bind(env_filter_flag)
                .bind(env_filter_value)
                .bind(dep_filter_flag)
                .bind(dep_filter_value)
                .bind(q.scope.project_id)
                .bind(start_ms)
                .bind(env_filter_flag)
                .bind(env_filter_value)
                .bind(dep_filter_flag)
                .bind(dep_filter_value)
                .fetch_one::<ScalarU64>()
                .await
                .map_err(|e| ch_err("query_returning_visitors", e))?;

            return Ok(UniqueCountsResponse {
                count: row.value as i64,
            });
        }

        // The Timescale impl validates the metric here; do the same so behavior
        // is identical.
        let count_expr = match q.metric.as_str() {
            "sessions" => {
                "uniqIf(if(startsWith(session_id, 'v2|'), splitByChar('|', session_id)[2], session_id), event_type = 'page_view' AND notEmpty(session_id))"
            }
            "visitors" => "uniqIf(visitor_id, event_type = 'page_view')",
            "page_views" => "countIf(event_type = 'page_view')",
            "paths" => "uniqIf(page_path, event_type = 'page_view')",
            other => {
                return Err(EventsError::Validation(format!(
                    "Invalid metric '{other}'. Valid options: sessions, visitors, returning_visitors, page_views, paths"
                )))
            }
        };

        // Crawler traffic excluded to match the Timescale impl.
        let sql = format!(
            r#"
            SELECT {count_expr} AS value
            FROM events FINAL
            WHERE project_id = ?
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              AND is_crawler = 0
              AND (? = 0 OR environment_id = ?)
              AND (? = 0 OR deployment_id = ?)
            "#
        );

        let row = self
            .client
            .query(&sql)
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(dep_filter_flag)
            .bind(dep_filter_value)
            .fetch_one::<ScalarU64>()
            .await
            .map_err(|e| ch_err("query_unique_counts", e))?;

        Ok(UniqueCountsResponse {
            count: row.value as i64,
        })
    }

    async fn query_dashboard_projects(
        &self,
        q: DashboardProjectsSpec,
    ) -> Result<DashboardProjectsAnalyticsResponse, EventsError> {
        use std::collections::HashMap;

        // Empty input short-circuits to empty output without hitting CH.
        if q.project_ids.is_empty() {
            return Ok(DashboardProjectsAnalyticsResponse {
                projects: HashMap::new(),
            });
        }

        // Three CH queries in parallel would cut latency, but tokio::join!
        // here would also fan out three separate connections. Sequential is
        // fine for the dashboard view — each is sub-second on a healthy CH.
        // If this becomes a bottleneck, batch them into a single query
        // with FILTER clauses in CH ≥ 23.

        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);
        // Previous period: same duration, shifted back. Mirrors Timescale impl.
        let duration = q.range.end - q.range.start;
        let prev_start_ms = to_unix_milli(q.range.start - duration);
        let prev_end_ms = start_ms;

        // ---- Query 1: current-period unique visitors per project ----
        // Sub-select FROM (SELECT … FROM events FINAL) gives FINAL once
        // and lets the outer aggregate group cleanly.
        #[derive(Row, Deserialize)]
        struct ProjectCountRow {
            project_id: i32,
            visitors: u64,
        }

        let current_sql = r#"
            SELECT
                project_id,
                uniq(visitor_id) AS visitors
            FROM events FINAL
            WHERE has(?, project_id)
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              AND event_type = 'page_view'
              AND is_crawler = 0
            GROUP BY project_id
        "#;

        let project_ids = q.project_ids.clone();
        let current: Vec<ProjectCountRow> = self
            .client
            .query(current_sql)
            .bind(project_ids.clone())
            .bind(start_ms)
            .bind(end_ms)
            .fetch_all::<ProjectCountRow>()
            .await
            .map_err(|e| ch_err("query_dashboard_projects[current]", e))?;
        let current_map: HashMap<i32, i64> = current
            .into_iter()
            .map(|r| (r.project_id, r.visitors as i64))
            .collect();

        // ---- Query 2: previous-period unique visitors per project ----
        let previous: Vec<ProjectCountRow> = self
            .client
            .query(current_sql)
            .bind(project_ids.clone())
            .bind(prev_start_ms)
            .bind(prev_end_ms)
            .fetch_all::<ProjectCountRow>()
            .await
            .map_err(|e| ch_err("query_dashboard_projects[previous]", e))?;
        let previous_map: HashMap<i32, i64> = previous
            .into_iter()
            .map(|r| (r.project_id, r.visitors as i64))
            .collect();

        // ---- Query 3: hourly sparkline per project (page_view only) ----
        // ClickHouse `WITH FILL` only fills along ORDER BY, so we have to
        // pivot per project_id at the application layer. Each project gets
        // a sparse row set; we densify in Rust below.
        #[derive(Row, Deserialize)]
        struct HourlyRow {
            project_id: i32,
            bucket_ms: i64,
            visitors: u64,
        }

        let hourly_sql = r#"
            SELECT
                project_id,
                toUnixTimestamp64Milli(toDateTime64(toStartOfHour(timestamp), 3, 'UTC')) AS bucket_ms,
                uniq(visitor_id) AS visitors
            FROM events FINAL
            WHERE has(?, project_id)
              AND timestamp >= fromUnixTimestamp64Milli(?)
              AND timestamp <= fromUnixTimestamp64Milli(?)
              AND event_type = 'page_view'
              AND is_crawler = 0
            GROUP BY project_id, bucket_ms
            ORDER BY project_id, bucket_ms
        "#;

        let hourly_rows: Vec<HourlyRow> = self
            .client
            .query(hourly_sql)
            .bind(project_ids.clone())
            .bind(start_ms)
            .bind(end_ms)
            .fetch_all::<HourlyRow>()
            .await
            .map_err(|e| ch_err("query_dashboard_projects[hourly]", e))?;

        let mut hourly_map: HashMap<i32, HashMap<i64, i64>> = HashMap::new();
        for r in hourly_rows {
            hourly_map
                .entry(r.project_id)
                .or_default()
                .insert(r.bucket_ms, r.visitors as i64);
        }

        // Densify: produce one EventTimeline per hour in [start, end] for
        // every project, including zero-visitor hours. Mirrors the
        // Timescale impl's generate_series gap-fill.
        let bucket_start = align_to_hour_ms(start_ms);
        let bucket_end = align_to_hour_ms(end_ms);
        let mut buckets = Vec::new();
        let mut t = bucket_start;
        while t <= bucket_end {
            buckets.push(t);
            t += 3_600_000; // one hour in ms
        }

        let mut projects = HashMap::new();
        for &pid in &q.project_ids {
            let counts = hourly_map.remove(&pid).unwrap_or_default();
            let hourly_visits: Vec<EventTimeline> = buckets
                .iter()
                .map(|&ms| EventTimeline {
                    date: from_unix_milli(ms),
                    count: counts.get(&ms).copied().unwrap_or(0),
                })
                .collect();

            let current = current_map.get(&pid).copied().unwrap_or(0);
            let previous = previous_map.get(&pid).copied().unwrap_or(0);
            let trend_percentage = calculate_trend_percentage(current, previous);

            projects.insert(
                pid.to_string(),
                ProjectDashboardAnalytics {
                    project_id: pid,
                    unique_visitors: current,
                    previous_unique_visitors: previous,
                    trend_percentage,
                    hourly_visits,
                },
            );
        }

        Ok(DashboardProjectsAnalyticsResponse { projects })
    }

    async fn query_aggregated_buckets(
        &self,
        q: AggregatedBucketsSpec,
    ) -> Result<AggregatedBucketsResponse, EventsError> {
        let level_expr = count_expr(q.aggregation_level);
        let (interval, step_ms) = ch_bucket(q.bucket_size.as_str());
        let env_filter_flag: i32 = q.scope.environment_id.map(|_| 1).unwrap_or(0);
        let env_filter_value: i32 = q.scope.environment_id.unwrap_or(0);
        let dep_filter_flag: i32 = q.scope.deployment_id.map(|_| 1).unwrap_or(0);
        let dep_filter_value: i32 = q.scope.deployment_id.unwrap_or(0);
        let start_ms = to_unix_milli(q.range.start);
        let end_ms = to_unix_milli(q.range.end);

        let sql = aggregated_buckets_sql(&interval, level_expr, step_ms);

        let rows = self
            .client
            .query(&sql)
            .bind(q.scope.project_id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(env_filter_flag)
            .bind(env_filter_value)
            .bind(dep_filter_flag)
            .bind(dep_filter_value)
            .bind(start_ms)
            .bind(end_ms)
            .fetch_all::<BucketRow>()
            .await
            .map_err(|e| ch_err("query_aggregated_buckets", e))?;

        let total: i64 = rows.iter().map(|r| r.count as i64).sum();

        Ok(AggregatedBucketsResponse {
            bucket_size: q.bucket_size.clone(),
            aggregation_level: q.aggregation_level.as_str().to_string(),
            items: rows
                .into_iter()
                .map(|r| AggregatedBucketItem {
                    timestamp: format_unix_milli(r.bucket_ms),
                    count: r.count as i64,
                })
                .collect(),
            total,
        })
    }
}

// ---------------------------------------------------------------------------
// Local helpers (post-query reshaping)
// ---------------------------------------------------------------------------

fn empty_to_none(s: String) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Format Unix millis the way the Timescale path serializes a `UtcDateTime`
/// — `"YYYY-MM-DD HH:MM:SS"` with no timezone suffix. Keeps wire output
/// identical between backends so dashboards don't need a backend-aware
/// formatter.
fn format_unix_milli(ms: i64) -> String {
    let secs = ms / 1000;
    let nsec = ((ms % 1000) * 1_000_000) as u32;
    chrono::Utc
        .timestamp_opt(secs, nsec)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

/// Floor a Unix-millis timestamp to the start of its UTC hour. Used by the
/// dashboard sparkline densifier to align bucket boundaries with CH's
/// `toStartOfHour(timestamp)` so the in-memory grid lines up with the
/// values CH returns.
fn align_to_hour_ms(ms: i64) -> i64 {
    const HOUR_MS: i64 = 3_600_000;
    (ms / HOUR_MS) * HOUR_MS
}

fn from_unix_milli(ms: i64) -> UtcDateTime {
    let secs = ms / 1000;
    let nsec = ((ms % 1000) * 1_000_000) as u32;
    chrono::Utc
        .timestamp_opt(secs, nsec)
        .single()
        .unwrap_or(chrono::DateTime::UNIX_EPOCH)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
//
// Real-CH integration tests against a `clickhouse/clickhouse-server`
// testcontainer. Validates SQL dialect, parameter binding, the row mapper,
// and the migration runner end-to-end. If Docker is not available the test
// skips gracefully (per CLAUDE.md: never `#[ignore]`).
//
// The fan-out worker is exercised indirectly — we ingest rows using the
// same `ChEventRow` shape via the same `clickhouse::Client::insert()` path,
// then read them back through the trait methods. If the row shape is wrong
// or a query is malformed, this test catches it before any operator does.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_with_no_named_interval_runs_at_the_size_it_was_checked_at() {
        let (interval, step_ms) = ch_bucket("1 year");
        assert_eq!(interval, "INTERVAL 31536000 SECOND");
        assert_eq!(step_ms, 31_536_000_000);
        let (interval, step_ms) = ch_bucket("15m");
        assert_eq!(interval, "INTERVAL 900 SECOND");
        assert_eq!(step_ms, 900_000);
    }

    #[test]
    fn named_buckets_keep_their_calendar_interval() {
        assert_eq!(ch_bucket("1 month").0, "INTERVAL 1 MONTH");
        assert_eq!(
            ch_bucket("1 day"),
            ("INTERVAL 1 DAY".to_string(), 86_400_000)
        );
        assert_eq!(ch_bucket("5m").0, "INTERVAL 5 MINUTE");
    }

    use chrono::{Duration, Utc};

    use crate::services::queries::{
        AnalyticsScope, EventTypeBreakdownSpec, EventsCountSpec, EventsTimelineSpec, HasEventsSpec,
        HourlyVisitsSpec, PropertyBreakdownSpec, SessionEventsSpec, TimeRange, UniqueCountsSpec,
    };
    use crate::services::traits::AnalyticsEvents;
    use crate::types::{AggregationLevel, PropertyColumn};

    /// Postgres stand-in for the container tests: they never exercise the
    /// project-host lookup, so an empty mock is enough.
    fn test_db() -> Arc<sea_orm::DatabaseConnection> {
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection())
    }

    /// Bring up a ClickHouse container, run migrations, and return a
    /// connected backend ready to query against. Returns `None` if Docker
    /// isn't reachable so the test can skip without failing CI on
    /// machines that don't have Docker.
    async fn setup_clickhouse() -> Option<(
        ClickHouseEventsBackend,
        Arc<::clickhouse::Client>,
        // The container handle has to outlive the test, so return it.
        // Boxed-as-any so we don't need to name the testcontainers types.
        Box<dyn std::any::Any + Send>,
    )> {
        use testcontainers::{
            core::{wait::HttpWaitStrategy, ContainerPort, WaitFor},
            runners::AsyncRunner,
            GenericImage, ImageExt,
        };

        // Probe Docker. If not reachable, skip.
        //
        // The clickhouse-server image writes "Ready for connections" only to its
        // in-container log file — never to stdout/stderr — so a log-message wait
        // always times out and the test silently skips. Wait on the HTTP /ping
        // endpoint (returns 200 "Ok." once the server accepts queries) instead,
        // per the same fix already applied in temps-otel's clickhouse tests.
        let image = GenericImage::new("clickhouse/clickhouse-server", "24.8")
            .with_exposed_port(ContainerPort::Tcp(8123))
            .with_wait_for(WaitFor::http(
                HttpWaitStrategy::new("/ping")
                    .with_port(ContainerPort::Tcp(8123))
                    .with_expected_status_code(200u16),
            ))
            .with_env_var("CLICKHOUSE_DB", "temps_test")
            // Do NOT set CLICKHOUSE_USER=default (the image's user-init then
            // rejects the pre-existing default user) and do NOT use an empty
            // password (an empty CLICKHOUSE_PASSWORD leaves `default`
            // unauthenticatable in 24.8).
            .with_env_var("CLICKHOUSE_PASSWORD", "test");

        let container = match image.start().await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Skipping ClickHouse test: failed to start container ({e})");
                return None;
            }
        };

        let host_port = match container.get_host_port_ipv4(8123).await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Skipping ClickHouse test: cannot get host port ({e})");
                return None;
            }
        };

        let url = format!("http://127.0.0.1:{host_port}");
        let client = temps_clickhouse::build_client(
            &url,
            "temps_test",
            "default",
            "test",
            temps_clickhouse::ClickHouseCompression::Lz4,
        );

        // Wait briefly for CH to fully accept HTTP queries (the readiness
        // message is on stdout but the HTTP listener can lag a moment).
        let mut last_err = String::new();
        for _ in 0..30 {
            match client.query("SELECT 1").execute().await {
                Ok(_) => {
                    last_err.clear();
                    break;
                }
                Err(e) => {
                    last_err = format!("{e}");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
        if !last_err.is_empty() {
            eprintln!("Skipping ClickHouse test: server never became ready ({last_err})");
            return None;
        }

        // Apply migrations. If this fails, the test SHOULD fail loudly —
        // it's the entire reason we're running.
        temps_analytics_backend::migrations::apply_migrations(&client)
            .await
            .expect("apply_migrations failed against testcontainer ClickHouse");

        let client = Arc::new(client);
        let backend = ClickHouseEventsBackend::new(Arc::clone(&client), test_db());
        Some((backend, client, Box::new(container)))
    }

    // Local row type: matches the production DDL field-for-field. We duplicate it
    // here rather than taking a dep on the fan-out module, because the fan-out
    // type is `#[cfg(feature = "clickhouse")]`-gated within ch_fanout but the test
    // module here is already feature-gated, so we could in principle use it. The
    // duplication is intentional: if the test row diverges from the production
    // row, the test fails loudly. Shared by every seeding helper below so we
    // don't duplicate the 50-field struct a third time per test.
    #[derive(::clickhouse::Row, serde::Serialize)]
    struct SeedRow {
        event_id: i64,
        project_id: i32,
        environment_id: Option<i32>,
        deployment_id: Option<i32>,
        session_id: String,
        visitor_id: Option<i32>,
        timestamp: i64,
        hostname: String,
        pathname: String,
        page_path: String,
        href: String,
        querystring: String,
        page_title: String,
        referrer: String,
        referrer_hostname: String,
        event_type: String,
        event_name: String,
        props: String,
        user_agent: String,
        browser: String,
        browser_version: String,
        operating_system: String,
        operating_system_version: String,
        device_type: String,
        screen_width: Option<i16>,
        screen_height: Option<i16>,
        viewport_width: Option<i16>,
        viewport_height: Option<i16>,
        ip_geolocation_id: Option<i32>,
        country: String,
        region: String,
        city: String,
        channel: String,
        utm_source: String,
        utm_medium: String,
        utm_campaign: String,
        utm_term: String,
        utm_content: String,
        ttfb: Option<f32>,
        lcp: Option<f32>,
        fid: Option<f32>,
        fcp: Option<f32>,
        cls: Option<f32>,
        inp: Option<f32>,
        is_entry: u8,
        is_exit: u8,
        is_bounce: u8,
        is_crawler: u8,
        time_on_page: Option<i32>,
        session_page_number: Option<i32>,
        scroll_depth: Option<i32>,
        clicks: Option<i32>,
        language: String,
        crawler_name: String,
    }

    #[allow(clippy::too_many_arguments)]
    fn make_row(
        event_id: i64,
        project_id: i32,
        session_id: &str,
        visitor_id: Option<i32>,
        event_type: &str,
        event_name: &str,
        ts_ms: i64,
    ) -> SeedRow {
        SeedRow {
            event_id,
            project_id,
            environment_id: Some(1),
            deployment_id: None,
            session_id: session_id.to_string(),
            visitor_id,
            timestamp: ts_ms,
            hostname: "example.com".into(),
            pathname: "/".into(),
            page_path: "/".into(),
            href: "https://example.com/".into(),
            querystring: String::new(),
            page_title: "Home".into(),
            referrer: String::new(),
            referrer_hostname: String::new(),
            event_type: event_type.into(),
            event_name: event_name.into(),
            props: "{}".into(),
            user_agent: "test-agent".into(),
            browser: "Firefox".into(),
            browser_version: "120".into(),
            operating_system: "Linux".into(),
            operating_system_version: "6".into(),
            device_type: "desktop".into(),
            screen_width: Some(1920),
            screen_height: Some(1080),
            viewport_width: Some(1920),
            viewport_height: Some(1080),
            ip_geolocation_id: None,
            country: "US".into(),
            region: "CA".into(),
            city: "San Francisco".into(),
            channel: "direct".into(),
            utm_source: String::new(),
            utm_medium: String::new(),
            utm_campaign: String::new(),
            utm_term: String::new(),
            utm_content: String::new(),
            ttfb: None,
            lcp: None,
            fid: None,
            fcp: None,
            cls: None,
            inp: None,
            is_entry: 0,
            is_exit: 0,
            is_bounce: 0,
            is_crawler: 0,
            time_on_page: None,
            session_page_number: None,
            scroll_depth: None,
            clicks: None,
            language: "en".into(),
            crawler_name: String::new(),
        }
    }

    /// Writes rows via the inserter, then forces the background
    /// ReplacingMergeTree merge with `OPTIMIZE TABLE ... FINAL` so `FINAL` reads
    /// return deterministic results in tests (production tolerates some
    /// duplication during merges; tests want determinism).
    async fn insert_rows(client: &::clickhouse::Client, rows: &[SeedRow]) {
        let mut inserter = client
            .insert::<SeedRow>("events")
            .await
            .expect("inserter setup");
        for row in rows {
            inserter.write(row).await.expect("insert row");
        }
        inserter.end().await.expect("inserter end");

        client
            .query("OPTIMIZE TABLE events FINAL")
            .execute()
            .await
            .expect("optimize");
    }

    /// Insert a few hand-crafted rows so we have something to query.
    async fn seed_rows(client: &::clickhouse::Client) {
        let now = Utc::now();
        let t = |mins_ago: i64| (now - Duration::minutes(mins_ago)).timestamp_millis();

        // Project 7, visitor 100: 1 visit before the reporting range, then
        // session A with 2 page_views + 1 signup inside it.
        // Project 7, session B, visitor 101: 1 page_view, 1 click.
        // Project 7 also has one API-only session which must not count as a
        // browser analytics session.
        // Project 8, session C, visitor 102: 1 page_view (different project — must
        // not leak into project 7 queries).
        let rows = [
            make_row(
                7,
                7,
                "sess-prior",
                Some(100),
                "page_view",
                "page_view",
                t(180),
            ),
            make_row(1, 7, "sess-a", Some(100), "page_view", "page_view", t(60)),
            make_row(2, 7, "sess-a", Some(100), "page_view", "page_view", t(50)),
            make_row(3, 7, "sess-a", Some(100), "signup", "signup", t(45)),
            make_row(4, 7, "sess-b", Some(101), "page_view", "page_view", t(30)),
            make_row(5, 7, "sess-b", Some(101), "click", "click", t(25)),
            make_row(
                11,
                7,
                "sess-api-only",
                Some(199),
                "api_request",
                "api_request",
                t(20),
            ),
            make_row(6, 8, "sess-c", Some(102), "page_view", "page_view", t(20)),
            // Project 9 is dedicated to the include_crawlers gate so these
            // rows perturb none of the project 7/8 assertions above: one human
            // visitor and one crawler visitor.
            make_row(
                9,
                9,
                "sess-human",
                Some(903),
                "page_view",
                "page_view",
                t(15),
            ),
            {
                let mut bot = make_row(
                    10,
                    9,
                    "sess-bot",
                    Some(900),
                    "page_view",
                    "page_view",
                    t(15),
                );
                bot.is_crawler = 1;
                bot
            },
            // Project 20 is dedicated to the active-visitors count fix
            // (issue #1020): a single visitor across two tabs/sessions, an
            // anonymous session with no visitor_id, and a crawler — all
            // inside the 5-minute active window. Counting sessions instead
            // of identified visitors, or not excluding crawlers, would
            // inflate this above 1.
            make_row(
                12,
                20,
                "sess-multi-tab-1",
                Some(200),
                "page_view",
                "page_view",
                t(2),
            ),
            make_row(
                13,
                20,
                "sess-multi-tab-2",
                Some(200),
                "page_view",
                "page_view",
                t(1),
            ),
            make_row(
                14,
                20,
                "sess-anonymous",
                None,
                "page_view",
                "page_view",
                t(1),
            ),
            {
                let mut bot = make_row(
                    15,
                    20,
                    "sess-bot-live",
                    Some(201),
                    "page_view",
                    "page_view",
                    t(1),
                );
                bot.is_crawler = 1;
                bot
            },
        ];

        insert_rows(client, &rows).await;
    }

    fn project_scope(project_id: i32) -> AnalyticsScope {
        AnalyticsScope::project(project_id).with_environment(Some(1))
    }

    fn full_range() -> TimeRange {
        // 2 hours of slack on either side so all seeded events are inside.
        let start = Utc::now() - Duration::hours(2);
        let end = Utc::now() + Duration::hours(1);
        TimeRange { start, end }
    }

    #[tokio::test]
    async fn ch_backend_full_query_surface() {
        let Some((backend, client, _container)) = setup_clickhouse().await else {
            // Say so out loud. A silent `return` here reports `ok` for a test
            // that executed nothing, which is how an untested query change can
            // look verified — observed while reviewing this very file.
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };

        seed_rows(&client).await;

        // ---- query_has_events ----
        assert!(
            backend
                .query_has_events(HasEventsSpec {
                    scope: project_scope(7),
                })
                .await
                .expect("query_has_events project 7"),
            "project 7 has events"
        );
        assert!(
            !backend
                .query_has_events(HasEventsSpec {
                    scope: project_scope(999),
                })
                .await
                .expect("query_has_events project 999"),
            "project 999 has no events"
        );

        // ---- query_events_count (events level, custom-only=true) ----
        // Default custom_events_only=true filters out page_view, so we
        // should see signup (1) and click (1) only — page_views excluded.
        let counts = backend
            .query_events_count(EventsCountSpec::new(
                full_range(),
                project_scope(7),
                AggregationLevel::Events,
                Some(50),
                Some(true),
            ))
            .await
            .expect("query_events_count");
        let names: std::collections::HashSet<&str> =
            counts.iter().map(|c| c.event_name.as_str()).collect();
        assert!(
            names.contains("signup") && names.contains("click"),
            "expected signup+click, got {:?}",
            names
        );
        assert!(
            !names.contains("page_view"),
            "page_view should be filtered when custom_events_only=true"
        );

        // ---- query_events_count (custom-only=false) ----
        let counts_all = backend
            .query_events_count(EventsCountSpec::new(
                full_range(),
                project_scope(7),
                AggregationLevel::Events,
                Some(50),
                Some(false),
            ))
            .await
            .expect("query_events_count all");
        let total_events: i64 = counts_all.iter().map(|c| c.count).sum();
        // 6 events on project 7. Project 8's row must not leak in.
        assert_eq!(total_events, 6, "got {:?}", counts_all);

        // ---- query_event_type_breakdown ----
        let by_type = backend
            .query_event_type_breakdown(EventTypeBreakdownSpec {
                range: full_range(),
                scope: project_scope(7),
                aggregation_level: AggregationLevel::Events,
            })
            .await
            .expect("query_event_type_breakdown");
        // 3 page_view, 1 signup, 1 click on project 7.
        let pv_count = by_type
            .iter()
            .find(|r| r.event_type == "page_view")
            .map(|r| r.count)
            .unwrap_or(0);
        assert_eq!(pv_count, 3);

        // ---- query_active_visitors ----
        // The seeded events are 60-20 minutes ago, all outside the 5-min
        // active window. So this should be 0.
        let active = backend
            .query_active_visitors(crate::services::queries::ActiveVisitorsSpec {
                scope: project_scope(7).with_deployment(None),
            })
            .await
            .expect("query_active_visitors");
        assert_eq!(active, 0, "no events in last 5 min");

        // Regression for #1020: the badge must count identified visitors,
        // not sessions, and must exclude crawlers/anonymous traffic — same
        // definition the `live-visitors` list uses. Project 20 has one
        // visitor across 2 sessions, one anonymous session, and one crawler,
        // all inside the window: the count must be 1, not 3.
        let active_project_20 = backend
            .query_active_visitors(crate::services::queries::ActiveVisitorsSpec {
                scope: project_scope(20).with_deployment(None),
            })
            .await
            .expect("query_active_visitors project 20");
        assert_eq!(
            active_project_20, 1,
            "expected 1 identified visitor (multi-tab session counted once, \
             anonymous and crawler sessions excluded), got {active_project_20}"
        );

        // ---- query_unique_counts: visitors ----
        let visitors = backend
            .query_unique_counts(UniqueCountsSpec {
                range: full_range(),
                scope: project_scope(7).with_deployment(None),
                metric: "visitors".to_string(),
            })
            .await
            .expect("query_unique_counts visitors");
        // 2 distinct visitor_ids on project 7 (100, 101).
        assert_eq!(visitors.count, 2);

        // ---- query_unique_counts: sessions ----
        let sessions = backend
            .query_unique_counts(UniqueCountsSpec {
                range: full_range(),
                scope: project_scope(7).with_deployment(None),
                metric: "sessions".to_string(),
            })
            .await
            .expect("query_unique_counts sessions");
        // Only sessions with a page view are browser sessions. The API-only
        // event must not inflate the analytics headline.
        assert_eq!(sessions.count, 2);

        // ---- query_unique_counts: returning visitors ----
        let returning_visitors = backend
            .query_unique_counts(UniqueCountsSpec {
                range: full_range(),
                scope: project_scope(7).with_deployment(None),
                metric: "returning_visitors".to_string(),
            })
            .await
            .expect("query_unique_counts returning_visitors");
        // Visitor 100 has an event before the range; visitor 101 is new.
        assert_eq!(returning_visitors.count, 1);

        // ---- query_unique_counts: page_views ----
        let pvs = backend
            .query_unique_counts(UniqueCountsSpec {
                range: full_range(),
                scope: project_scope(7).with_deployment(None),
                metric: "page_views".to_string(),
            })
            .await
            .expect("query_unique_counts page_views");
        assert_eq!(pvs.count, 3);

        // ---- query_unique_counts: bad metric ----
        let bad = backend
            .query_unique_counts(UniqueCountsSpec {
                range: full_range(),
                scope: project_scope(7),
                metric: "nonsense".to_string(),
            })
            .await;
        assert!(
            matches!(bad, Err(EventsError::Validation(_))),
            "bad metric must yield Validation error"
        );

        // ---- query_session_events ----
        let session = backend
            .query_session_events(SessionEventsSpec {
                session_id: "sess-a".to_string(),
                scope: project_scope(7),
            })
            .await
            .expect("query_session_events");
        let session = session.expect("session A exists");
        assert_eq!(session.session_id, "sess-a");
        assert_eq!(session.total_events, 3);
        // Events ordered by timestamp ASC.
        assert_eq!(session.events[0].event_type.as_deref(), Some("page_view"));

        let none = backend
            .query_session_events(SessionEventsSpec {
                session_id: "does-not-exist".to_string(),
                scope: project_scope(7),
            })
            .await
            .expect("query_session_events none");
        assert!(none.is_none(), "missing session must be None");

        // ---- query_events_timeline ----
        // Smoke-check: the WITH FILL clause is the trickiest piece of the
        // CH SQL and a syntax error here would surface. We don't assert
        // exact bucket counts because gap-fill semantics depend on the
        // chosen interval, but we DO assert the call succeeds.
        let timeline = backend
            .query_events_timeline(EventsTimelineSpec {
                range: full_range(),
                scope: project_scope(7),
                aggregation_level: AggregationLevel::Events,
                event_name: None,
                bucket_size: Some("hour".to_string()),
            })
            .await
            .expect("query_events_timeline");
        assert!(
            !timeline.is_empty(),
            "timeline must have at least one bucket"
        );

        // ---- query_hourly_visits ----
        // Filters event_type='page_view' so only the 3 page_views count.
        let hourly = backend
            .query_hourly_visits(HourlyVisitsSpec {
                range: full_range(),
                scope: project_scope(7),
                aggregation_level: AggregationLevel::Events,
            })
            .await
            .expect("query_hourly_visits");
        let hourly_total: i64 = hourly.iter().map(|p| p.count).sum();
        assert_eq!(hourly_total, 3, "page_view count: {:?}", hourly);

        // ---- query_aggregated_buckets ----
        let aggr = backend
            .query_aggregated_buckets(crate::services::queries::AggregatedBucketsSpec {
                range: full_range(),
                scope: project_scope(7).with_deployment(None),
                aggregation_level: AggregationLevel::Events,
                bucket_size: "hour".to_string(),
            })
            .await
            .expect("query_aggregated_buckets");
        assert_eq!(aggr.total, 6);

        // ---- query_property_breakdown ----
        // Group by channel; all 6 project-7 events have channel="direct".
        // events level = 6 raw events, all under one bucket.
        let pb = backend
            .query_property_breakdown(PropertyBreakdownSpec::new(
                full_range(),
                project_scope(7),
                None,
                PropertyColumn::Channel,
                "events",
                Some(20),
                None,
            ))
            .await
            .expect("query_property_breakdown channel");
        assert_eq!(pb.property, "channel");

        // include_crawlers gate: the bot row must be invisible by default and
        // visible on opt-in. This is what proves the positional bind lines up
        // with the `(? = 1 OR is_crawler = 0)` placeholder — a misplaced bind
        // would shift every later filter and change these totals.
        let bots_off = backend
            .query_property_breakdown(
                PropertyBreakdownSpec::new(
                    full_range(),
                    project_scope(9),
                    None,
                    PropertyColumn::Channel,
                    "visitors",
                    Some(20),
                    None,
                )
                .with_crawlers(false),
            )
            .await
            .expect("breakdown without crawlers");
        let bots_on = backend
            .query_property_breakdown(
                PropertyBreakdownSpec::new(
                    full_range(),
                    project_scope(9),
                    None,
                    PropertyColumn::Channel,
                    "visitors",
                    Some(20),
                    None,
                )
                .with_crawlers(true),
            )
            .await
            .expect("breakdown with crawlers");
        let off_total: i64 = bots_off.items.iter().map(|i| i.count).sum();
        let on_total: i64 = bots_on.items.iter().map(|i| i.count).sum();
        assert_eq!(off_total, 1, "default must count only the human visitor");
        assert_eq!(on_total, 2, "opt-in must also count the crawler visitor");
        assert_eq!(pb.total, 6);
        assert!(
            pb.items.iter().any(|i| i.value == "direct" && i.count == 6),
            "expected channel=direct count=6, got {:?}",
            pb.items
        );

        // Group by country (denormalized geo column populated by seed).
        let pb_country = backend
            .query_property_breakdown(PropertyBreakdownSpec::new(
                full_range(),
                project_scope(7),
                None,
                PropertyColumn::Country,
                "events",
                Some(20),
                None,
            ))
            .await
            .expect("query_property_breakdown country");
        assert!(
            pb_country.items.iter().any(|i| i.value == "US"),
            "expected country=US in {:?}",
            pb_country.items
        );

        // ---- query_property_timeline ----
        let pt = backend
            .query_property_timeline(crate::services::queries::PropertyTimelineSpec {
                range: full_range(),
                scope: project_scope(7).with_deployment(None),
                event_name: None,
                group_by_column: PropertyColumn::Channel,
                aggregation_level: "events".to_string(),
                bucket_size: Some("1 hour".to_string()),
                include_crawlers: false,
            })
            .await
            .expect("query_property_timeline");
        assert_eq!(pt.property, "channel");
        let pt_total: i64 = pt.items.iter().map(|i| i.count).sum();
        assert_eq!(pt_total, 6, "got {:?}", pt.items);

        // The timeline must honour include_crawlers exactly like the breakdown.
        // It previously accepted the flag and silently discarded it, so the
        // chart counted bots while the table beside it did not — asserted here
        // on both sides so a dropped bind or a missing predicate fails loudly.
        let timeline_spec = |include: bool| PropertyTimelineSpec {
            range: full_range(),
            scope: project_scope(9),
            event_name: None,
            group_by_column: PropertyColumn::Channel,
            aggregation_level: "visitors".to_string(),
            bucket_size: Some("1 hour".to_string()),
            include_crawlers: include,
        };
        let tl_off: i64 = backend
            .query_property_timeline(timeline_spec(false))
            .await
            .expect("timeline without crawlers")
            .items
            .iter()
            .map(|i| i.count)
            .sum();
        let tl_on: i64 = backend
            .query_property_timeline(timeline_spec(true))
            .await
            .expect("timeline with crawlers")
            .items
            .iter()
            .map(|i| i.count)
            .sum();
        assert_eq!(tl_off, 1, "timeline default must exclude the crawler");
        assert_eq!(tl_on, 2, "timeline opt-in must include the crawler");

        // ---- query_dashboard_projects: empty short-circuit ----
        let empty_dash = backend
            .query_dashboard_projects(crate::services::queries::DashboardProjectsSpec {
                project_ids: vec![],
                range: full_range(),
            })
            .await
            .expect("empty dashboard returns Ok");
        assert!(
            empty_dash.projects.is_empty(),
            "empty input must yield empty response without hitting CH"
        );

        // ---- query_dashboard_projects: real input ----
        let dash = backend
            .query_dashboard_projects(crate::services::queries::DashboardProjectsSpec {
                project_ids: vec![7, 8],
                range: full_range(),
            })
            .await
            .expect("query_dashboard_projects");
        let p7 = dash.projects.get("7").expect("project 7 in response");
        // 2 distinct visitors on project 7 (100, 101).
        assert_eq!(p7.unique_visitors, 2);
        // Hourly sparkline has one EventTimeline per hour in range,
        // including zero-visitor hours (densified to mirror PG impl).
        assert!(
            !p7.hourly_visits.is_empty(),
            "sparkline must include densified buckets"
        );
        let p8 = dash.projects.get("8").expect("project 8 in response");
        assert_eq!(p8.unique_visitors, 1);

        // ---- migration runner is idempotent ----
        // Re-applying must skip everything, not error.
        let report = temps_analytics_backend::migrations::apply_migrations(&client)
            .await
            .expect("re-apply migrations idempotent");
        assert!(
            report.applied.is_empty(),
            "second migration run must apply nothing, got {:?}",
            report.applied
        );
        // Keep in sync with `MIGRATIONS` in temps-analytics-backend/src/migrations.rs.
        // This assertion was stale (hardcoded at 3 from when the list had only 3
        // entries) and went unnoticed because this test always silently skipped
        // before the ClickHouse container wait-condition fix above -- it never
        // actually ran against a live container to catch the drift.
        assert_eq!(report.skipped.len(), 6, "all six migrations skipped");
    }

    /// Regression test: `query_dashboard_projects` used to hardcode the trend to a
    /// flat `+100.0` whenever a project's previous-period count was 0 — whether
    /// that was a genuinely brand-new project or (on the Timescale backend) an
    /// artifact of a not-yet-warmed continuous aggregate. The ClickHouse backend
    /// never had the aggregate-staleness problem (it always read raw `events` for
    /// both periods), but it carried the identical fabricated-percentage bug,
    /// explicitly written to "mirror the Timescale impl". This locks in the fix:
    /// no previous-period baseline must omit the trend, and a real previous count
    /// must produce the real ratio, not a hardcoded value.
    #[tokio::test]
    async fn ch_dashboard_trend_omits_fabricated_percentage() {
        let Some((backend, client, _container)) = setup_clickhouse().await else {
            // Say so out loud. A silent `return` here reports `ok` for a test
            // that executed nothing, which is how an untested query change can
            // look verified — observed while reviewing this very file.
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };

        let now = Utc::now();
        let t = |mins_ago: i64| (now - Duration::minutes(mins_ago)).timestamp_millis();

        // Project 20: brand new -- only current-period traffic (3 visitors),
        // nothing in the previous period at all.
        let rows_new_project = [
            make_row(
                101,
                20,
                "sess-new-a",
                Some(200),
                "page_view",
                "page_view",
                t(30),
            ),
            make_row(
                102,
                20,
                "sess-new-b",
                Some(201),
                "page_view",
                "page_view",
                t(20),
            ),
            make_row(
                103,
                20,
                "sess-new-c",
                Some(202),
                "page_view",
                "page_view",
                t(10),
            ),
        ];

        // Project 21: real traffic in both periods -- previous=4, current=6,
        // a genuine +50% trend, to prove real ratios still compute correctly.
        let range = full_range();
        let duration = range.end - range.start;
        // Anchor "recent" (current period) and "older" (previous period) relative
        // to the query range rather than `now`, so this doesn't depend on how
        // `full_range()`'s slack is defined.
        let prev_ms = (range.start - duration + chrono::Duration::minutes(10)).timestamp_millis();
        let curr_ms = (range.start + chrono::Duration::minutes(10)).timestamp_millis();
        let rows_baseline_project = [
            make_row(
                104,
                21,
                "sess-prev-a",
                Some(210),
                "page_view",
                "page_view",
                prev_ms,
            ),
            make_row(
                105,
                21,
                "sess-prev-b",
                Some(211),
                "page_view",
                "page_view",
                prev_ms,
            ),
            make_row(
                106,
                21,
                "sess-prev-c",
                Some(212),
                "page_view",
                "page_view",
                prev_ms,
            ),
            make_row(
                107,
                21,
                "sess-prev-d",
                Some(213),
                "page_view",
                "page_view",
                prev_ms,
            ),
            make_row(
                108,
                21,
                "sess-curr-a",
                Some(220),
                "page_view",
                "page_view",
                curr_ms,
            ),
            make_row(
                109,
                21,
                "sess-curr-b",
                Some(221),
                "page_view",
                "page_view",
                curr_ms,
            ),
            make_row(
                110,
                21,
                "sess-curr-c",
                Some(222),
                "page_view",
                "page_view",
                curr_ms,
            ),
            make_row(
                111,
                21,
                "sess-curr-d",
                Some(223),
                "page_view",
                "page_view",
                curr_ms,
            ),
            make_row(
                112,
                21,
                "sess-curr-e",
                Some(224),
                "page_view",
                "page_view",
                curr_ms,
            ),
            make_row(
                113,
                21,
                "sess-curr-f",
                Some(225),
                "page_view",
                "page_view",
                curr_ms,
            ),
        ];

        insert_rows(&client, &rows_new_project).await;
        insert_rows(&client, &rows_baseline_project).await;

        let dash = backend
            .query_dashboard_projects(crate::services::queries::DashboardProjectsSpec {
                project_ids: vec![20, 21],
                range,
            })
            .await
            .expect("query_dashboard_projects");

        let new_project = dash.projects.get("20").expect("project 20 in response");
        assert_eq!(new_project.unique_visitors, 3);
        assert_eq!(new_project.previous_unique_visitors, 0);
        assert_eq!(
            new_project.trend_percentage, None,
            "a brand-new project with no previous-period baseline must not show a fabricated +100%"
        );

        let baseline_project = dash.projects.get("21").expect("project 21 in response");
        assert_eq!(baseline_project.unique_visitors, 6);
        assert_eq!(baseline_project.previous_unique_visitors, 4);
        assert_eq!(
            baseline_project.trend_percentage,
            Some(50.0),
            "trend must be the real (6-4)/4*100 ratio, not a hardcoded fallback"
        );

        println!("✅ ClickHouse dashboard trend regression test passed!");
    }

    // ── SQL-shape guards (no Docker required) ──────────────────────────────
    //
    // The integration test above is the real end-to-end check, but it skips
    // silently when Docker is unavailable — which is exactly how the
    // Nullable-scalar-subquery bug shipped. These guards run in plain
    // `cargo test`: they assert the SQL each row struct deserializes wraps
    // its nullable scalar-subquery columns in `assumeNotNull(...)`, so a
    // `Nullable(T)` column can never be read into a plain `f64`/`u64` field
    // (which fails with "not enough data, probably a row type mismatch").

    /// Helper: every `(SELECT t FROM total)` reference that feeds an output
    /// column must sit inside an `assumeNotNull(...)`. We assert by checking
    /// the SQL has no bare `) AS percentage` / `) AS total_count` whose
    /// expression isn't `assumeNotNull`-wrapped. Cheap, robust proxy: the
    /// only output columns built from the scalar subquery are wrapped.
    fn assert_no_bare_nullable_output(sql: &str) {
        // The percentage column is always derived from the scalar subquery.
        assert!(
            sql.contains("assumeNotNull(if((SELECT t FROM total) > 0,"),
            "percentage column must wrap the Nullable if(...) in assumeNotNull; SQL:\n{sql}"
        );
        assert!(
            !sql.contains("0) AS percentage"),
            "found an unwrapped `0) AS percentage` — the Nullable if(...) leaks; SQL:\n{sql}"
        );
    }

    #[test]
    fn event_count_reports_leave_out_filtered_rows_in_both_scopes() {
        // Traffic filters store excluded events with `is_crawler = 1` and a
        // filter `crawler_name`; the per-event counts and the total behind
        // their percentages must both leave them out.
        let predicate = format!("AND {}", not_excluded_by_traffic_filter());
        for sql in [
            events_count_sql("count()", ""),
            event_type_breakdown_sql("count()"),
        ] {
            assert_eq!(sql.matches(&predicate).count(), 2, "{sql}");
        }
        // The timeline drawn beside those counts reads the same population.
        // So do the visit and bucket charts.
        for sql in [
            events_timeline_sql("INTERVAL 1 DAY", "count()", 86_400_000),
            hourly_visits_sql("count()"),
            aggregated_buckets_sql("INTERVAL 1 DAY", "count()", 86_400_000),
        ] {
            assert_eq!(sql.matches(&predicate).count(), 1, "{sql}");
        }
        // Only filter exclusions: a bot verdict, including the `unknown` that
        // UA-less server-side events carry, is not a reason to drop an event.
        assert!(!events_count_sql("count()", "").contains("AND is_crawler = 0"));
        assert!(predicate.contains("'rule:ip'") && !predicate.contains("'unknown'"));
    }

    #[test]
    fn events_count_sql_wraps_nullable_percentage() {
        // Both aggregation levels and both custom-filter states.
        for level in ["count()", "uniq(session_id)", "uniq(visitor_id)"] {
            for filter in ["", "AND event_name NOT IN ('page_view')"] {
                let sql = events_count_sql(level, filter);
                assert_no_bare_nullable_output(&sql);
                // The count column itself is non-nullable (count()/uniq()) and
                // must NOT be wrapped — sanity-check we didn't over-wrap.
                assert!(sql.contains(&format!("{level} AS count")));
            }
        }
    }

    #[test]
    fn event_type_breakdown_sql_wraps_nullable_percentage() {
        for level in ["count()", "uniq(session_id)", "uniq(visitor_id)"] {
            let sql = event_type_breakdown_sql(level);
            assert_no_bare_nullable_output(&sql);
        }
    }

    #[test]
    fn property_breakdown_sql_wraps_nullable_percentage_and_total() {
        let sql = property_breakdown_sql("channel", "Unknown", "count()", false);
        assert_no_bare_nullable_output(&sql);
        // total_count is the raw scalar subquery — it MUST be wrapped, since a
        // bare `(SELECT t FROM total)` is `Nullable(UInt64)` and the
        // `total_count: u64` field can't decode it.
        assert!(
            sql.contains("assumeNotNull((SELECT t FROM total)) AS total_count"),
            "total_count must wrap the scalar subquery in assumeNotNull; SQL:\n{sql}"
        );
        assert!(
            !sql.contains("total)) AS total_count")
                || sql.contains("assumeNotNull((SELECT t FROM total)) AS total_count"),
            "total_count column must be assumeNotNull-wrapped; SQL:\n{sql}"
        );
    }

    /// A group whose events all have a NULL `visitor_id`/`session_id` (e.g.
    /// spoofed-referrer spam posted straight to the ingest endpoint, never
    /// through a real browser session) must not surface with `count = 0` —
    /// `uniq(...)` skips NULLs but `GROUP BY value` doesn't, so without this
    /// guard the zero-count group still comes back in the top-N list.
    #[test]
    fn property_breakdown_sql_filters_zero_count_groups() {
        let sql = property_breakdown_sql("referrer_hostname", "", "uniq(visitor_id)", true);
        assert!(
            sql.contains("HAVING count > 0"),
            "value_counts CTE must drop zero-count groups; SQL:\n{sql}"
        );
    }

    #[test]
    fn property_breakdown_sql_self_referral_clause_is_opt_in_and_binds_in_order() {
        let on = property_breakdown_sql("referrer_hostname", "", "count()", true);
        let off = property_breakdown_sql("referrer_hostname", "", "count()", false);
        assert!(on.contains("arrayExists"), "SQL:\n{on}");
        assert!(!off.contains("arrayExists"), "SQL:\n{off}");
        // The one extra placeholder sits after the referrer filter binds and
        // before LIMIT's: `on` has exactly one more `?` than `off`.
        assert_eq!(on.matches('?').count(), off.matches('?').count() + 1);
        assert!(on.find("referrer_hostname = ''))").unwrap() < on.find("arrayExists").unwrap());
        assert!(on.find("arrayExists").unwrap() < on.find("LIMIT ?").unwrap());
    }

    #[test]
    fn property_timeline_sql_self_referral_clause_is_opt_in_and_last() {
        let on = property_timeline_sql("INTERVAL 1 HOUR", "referrer_hostname", "", "count()", true);
        let off =
            property_timeline_sql("INTERVAL 1 HOUR", "referrer_hostname", "", "count()", false);
        assert!(on.contains("arrayExists"), "SQL:\n{on}");
        assert!(!off.contains("arrayExists"), "SQL:\n{off}");
        // One extra placeholder, bound after the event-name filter's.
        assert_eq!(on.matches('?').count(), off.matches('?').count() + 1);
        assert!(on.find("event_name = ?)").unwrap() < on.find("arrayExists").unwrap());
        assert!(on.find("arrayExists").unwrap() < on.find("GROUP BY").unwrap());
    }

    /// The referrer timeline groups on the raw empty key like the breakdown,
    /// so it must label that bucket "Direct" too; other columns pass through.
    #[test]
    fn timeline_item_labels_only_the_empty_referrer_key() {
        assert_eq!(timeline_item(0, String::new(), 3, true).value, "Direct");
        assert_eq!(
            timeline_item(0, "google.com".into(), 3, true).value,
            "google.com"
        );
        assert_eq!(timeline_item(0, String::new(), 3, false).value, "");
        assert_eq!(timeline_item(0, "Unknown".into(), 3, false).count, 3);
    }

    #[test]
    fn referrer_breakdown_groups_on_empty_key_not_a_label() {
        let (col, sentinel) = property_column_expr(PropertyColumn::ReferrerHostname);
        assert_eq!((col, sentinel), ("referrer_hostname", ""));
    }

    /// Exhaustive guard across the allowlisted grouping columns: every
    /// property-breakdown variant produces the same wrapped output shape, so
    /// drilling into any dimension (browser, country, referrer, …) is safe.
    #[test]
    fn property_breakdown_sql_wrapped_for_every_column() {
        use crate::types::PropertyColumn::*;
        let columns = [
            Channel,
            DeviceType,
            Browser,
            OperatingSystem,
            ReferrerHostname,
            Country,
            Region,
            City,
            UtmSource,
            EventName,
            PagePath,
        ];
        for col in columns {
            let (expr, sentinel) = property_column_expr(col.clone());
            for level in ["events", "sessions", "visitors"] {
                let count_sql = count_expr_str(level);
                let sql = property_breakdown_sql(expr, sentinel, count_sql, true);
                assert_no_bare_nullable_output(&sql);
                assert!(
                    sql.contains("assumeNotNull((SELECT t FROM total)) AS total_count"),
                    "column {col:?} / level {level}: total_count not wrapped"
                );
            }
        }
    }

    // ── Wire compression against a server whose default codec is ZSTD ────
    //
    // ClickHouse 26.9 made ZSTD the default `network_compression_method`; the
    // `clickhouse` client only decodes LZ4, so before the compression mode was
    // pinned every row-returning query failed with `decompression error:
    // incorrect magic number` and the migrations never applied. This drives
    // the production `ClickHouseBackend` + migration runner against a stock
    // 26.9 server in both modes. Skips when Docker is unavailable.

    #[tokio::test]
    async fn backend_decodes_and_migrates_in_both_compression_modes_on_a_zstd_default_server() {
        use temps_analytics_backend::clickhouse::{ClickHouseBackend, ClickHouseConfig};
        use temps_analytics_backend::AnalyticsBackend;
        use temps_clickhouse::ClickHouseCompression;
        use testcontainers::{
            core::{wait::HttpWaitStrategy, ContainerPort, Mount, WaitFor},
            runners::AsyncRunner,
            GenericImage, ImageExt,
        };

        let image = GenericImage::new("clickhouse/clickhouse-server", "26.9")
            .with_exposed_port(ContainerPort::Tcp(8123))
            .with_wait_for(WaitFor::http(
                HttpWaitStrategy::new("/ping")
                    .with_port(ContainerPort::Tcp(8123))
                    .with_expected_status_code(200u16),
            ))
            .with_env_var("CLICKHOUSE_PASSWORD", "test")
            // Data is throwaway; keep it off the Docker disk.
            .with_mount(Mount::tmpfs_mount("/var/lib/clickhouse"))
            .with_mount(Mount::tmpfs_mount("/var/log/clickhouse-server"));
        let container = match image.start().await {
            Ok(container) => container,
            Err(e) => {
                eprintln!("Skipping ClickHouse compression test: cannot start container ({e})");
                return;
            }
        };
        let (Ok(host), Ok(port)) = (
            container.get_host().await,
            container.get_host_port_ipv4(8123).await,
        ) else {
            eprintln!("Skipping ClickHouse compression test: cannot resolve container address");
            return;
        };
        let url = format!("http://{host}:{port}");

        // Wait for the HTTP query path with the uncompressed client, which has
        // no codec to disagree about.
        let waiter = ClickHouseBackend::new(
            ClickHouseConfig::new(&url, "default", "default", "test")
                .with_compression(ClickHouseCompression::None),
        )
        .client_clone();
        let mut ready = false;
        for _ in 0..50 {
            if waiter.query("SELECT 1").execute().await.is_ok() {
                ready = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        if !ready {
            eprintln!("Skipping ClickHouse compression test: server never became ready");
            return;
        }

        for mode in ClickHouseCompression::ALL {
            // The analytics migration runner works in the client's database
            // and does not create it.
            let database = format!("analytics_{mode}");
            waiter
                .query(&format!("CREATE DATABASE IF NOT EXISTS `{database}`"))
                .execute()
                .await
                .unwrap_or_else(|e| panic!("{mode} mode: create database failed: {e}"));

            let backend = ClickHouseBackend::new(
                ClickHouseConfig::new(&url, &database, "default", "test").with_compression(mode),
            );
            backend
                .health_check()
                .await
                .unwrap_or_else(|e| panic!("{mode} mode: health check failed: {e}"));

            let client = backend.client_clone();
            let report = temps_analytics_backend::migrations::apply_migrations(&client)
                .await
                .unwrap_or_else(|e| panic!("{mode} mode: migrations failed: {e}"));
            assert_eq!(report.applied.len(), 6, "{mode} mode: {:?}", report.applied);

            // Reading the tracking table back is a row-returning query: the
            // exact shape that failed with a ZSTD-default server.
            let recorded = client
                .query("SELECT name FROM _temps_ch_migrations FINAL ORDER BY name")
                .fetch_all::<String>()
                .await
                .unwrap_or_else(|e| panic!("{mode} mode: reading tracking rows failed: {e}"));
            assert_eq!(recorded.len(), 6, "{mode} mode: {recorded:?}");
            assert_eq!(recorded[0], "0001_events", "{mode} mode");

            // A second pass skips everything.
            let again = temps_analytics_backend::migrations::apply_migrations(&client)
                .await
                .unwrap_or_else(|e| panic!("{mode} mode: second pass failed: {e}"));
            assert!(again.applied.is_empty(), "{mode} mode");
        }
    }

    /// Same seed and expectations as
    /// `event_pages_resume_after_the_last_event_without_gaps` on Timescale.
    #[tokio::test]
    async fn ch_event_pages_match_the_timescale_export() {
        use crate::services::events_service::tests::{
            all_event_pages, assert_event_count_expectations, assert_event_page_expectations,
            EVENT_PAGE_SEED,
        };
        use crate::services::queries::EventPageSpec;
        let Some((backend, client, _container)) = setup_clickhouse().await else {
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };
        let now = Utc::now();
        let start = now - Duration::hours(1);
        let rows: Vec<SeedRow> = EVENT_PAGE_SEED
            .iter()
            .enumerate()
            .map(|(n, (session, secs, name, crawler, props))| {
                let mut row = make_row(
                    n as i64 + 1,
                    41,
                    session,
                    None,
                    if *name == "page_view" {
                        "page_view"
                    } else {
                        "custom"
                    },
                    name,
                    (start + Duration::seconds(*secs)).timestamp_millis(),
                );
                row.is_crawler = u8::from(*crawler);
                if let Some(p) = props {
                    row.props = p.to_string();
                }
                row
            })
            .collect();
        insert_rows(&client, &rows).await;
        let spec = |event_name: Option<&str>| EventPageSpec {
            scope: AnalyticsScope::project(41),
            start,
            end: now,
            event_name: event_name.map(str::to_string),
            include_crawlers: false,
            after: None,
            limit: 2,
        };
        let all = all_event_pages(&backend, spec(None)).await;
        let page_views = all_event_pages(&backend, spec(Some("page_view"))).await;
        assert_event_page_expectations(&all, &page_views);
        assert_event_count_expectations(&backend, spec(None), spec(Some("page_view"))).await;
    }

    /// Same seed and expectations as
    /// `retention_counts_weekly_cohorts_and_their_returns` on Timescale.
    #[tokio::test]
    async fn ch_retention_matches_the_timescale_definition() {
        use crate::services::events_service::tests::{
            assert_retention_expectations, RETENTION_SEED,
        };
        use crate::services::queries::{RetentionSpec, RetentionSplit};
        let Some((backend, client, _container)) = setup_clickhouse().await else {
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };
        let now = Utc::now();
        let start = now - Duration::days(21);
        let rows: Vec<SeedRow> = RETENTION_SEED
            .iter()
            .enumerate()
            .map(|(n, (key, name, days, crawler, variant))| {
                let at =
                    start + Duration::days(*days) + Duration::minutes(i64::from(variant.is_some()));
                let mut row = make_row(
                    n as i64 + 1,
                    40,
                    &format!("s-{key}-{days}"),
                    Some(i32::from(*key)),
                    if *name == "page_view" {
                        "page_view"
                    } else {
                        "custom"
                    },
                    name,
                    at.timestamp_millis(),
                );
                row.is_crawler = u8::from(*crawler);
                if let Some(v) = variant {
                    row.props =
                        serde_json::json!({"flag_key": "checkout", "variant": v, "reason": "rule"})
                            .to_string();
                }
                row
            })
            .collect();
        insert_rows(&client, &rows).await;
        let spec = |split| RetentionSpec {
            scope: AnalyticsScope::project(40),
            start,
            cohorts: 2,
            periods: 2,
            start_event: None,
            return_event: None,
            split,
            end: now,
            split_visitor_cap: crate::services::queries::MAX_RETENTION_SPLIT_VISITORS,
        };
        let plain = backend
            .query_retention(spec(None))
            .await
            .expect("retention");
        let split = backend
            .query_retention(spec(Some(RetentionSplit::FlagVariant {
                flag_key: "checkout".into(),
            })))
            .await
            .expect("split retention");
        assert_retention_expectations(&plain, &split);
        let sampled = backend
            .query_retention(RetentionSpec {
                split_visitor_cap: 2,
                ..spec(Some(RetentionSplit::FlagVariant {
                    flag_key: "checkout".into(),
                }))
            })
            .await
            .expect("sampled split");
        crate::services::events_service::tests::assert_sampled_retention(&sampled);
        let errors = backend
            .query_retention(spec(Some(RetentionSplit::ErrorInFirstSession)))
            .await;
        assert!(matches!(errors, Err(EventsError::Validation(m)) if m.contains("PostgreSQL")));
    }

    /// Same seed and expectation as
    /// `a_custom_event_breakdown_leaves_out_the_tracker_s_events` on Timescale.
    #[tokio::test]
    async fn ch_custom_event_breakdown_leaves_out_the_tracker_s_events() {
        use crate::services::events_service::tests::{
            assert_custom_events_only, custom_events_spec, CUSTOM_EVENT_SEED,
        };
        let Some((backend, client, _container)) = setup_clickhouse().await else {
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };
        let start = Utc::now() - Duration::hours(3);
        let at = (start + Duration::hours(1)).timestamp_millis();
        let rows: Vec<SeedRow> = CUSTOM_EVENT_SEED
            .iter()
            .enumerate()
            .map(|(n, name)| {
                let kind = if *name == "page_view" {
                    "page_view"
                } else {
                    "custom"
                };
                make_row(n as i64 + 1, 44, "s-1", Some(7), kind, name, at)
            })
            .collect();
        insert_rows(&client, &rows).await;
        let breakdown = backend
            .query_property_breakdown(custom_events_spec(44, start))
            .await
            .expect("breakdown");
        assert_custom_events_only(&breakdown);
    }

    /// Postgres stand-in answering the two project-host lookups of one
    /// referrer breakdown per `(custom, environment)` pair.
    fn site_hosts_db(rounds: Vec<(Vec<String>, Vec<String>)>) -> Arc<sea_orm::DatabaseConnection> {
        let rows = |domains: Vec<String>| {
            domains
                .into_iter()
                .map(|d| {
                    std::collections::BTreeMap::from([(
                        "domain".to_string(),
                        sea_orm::Value::from(d),
                    )])
                })
                .collect::<Vec<_>>()
        };
        let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
        for (custom, env) in rounds {
            db = db.append_query_results([rows(custom), rows(env)]);
        }
        Arc::new(db.into_connection())
    }

    /// Referrer breakdown against a real ClickHouse: a sibling host under a
    /// wildcard custom domain is a self-referral, an outside host is kept, the
    /// empty key comes back as "Direct" (breakdown and timeline), and a
    /// project with 20,000 domains still runs: nothing is dropped and the
    /// inlined host array does not exceed the server's query-size limit.
    #[tokio::test]
    async fn ch_referrer_breakdown_drops_same_site_referrers() {
        let Some((_, client, _container)) = setup_clickhouse().await else {
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };
        let at = (Utc::now() - Duration::minutes(10)).timestamp_millis();
        let rows: Vec<SeedRow> = [
            "blog.example.test",
            "search.example.invalid",
            "",
            "app.example.test",
        ]
        .iter()
        .enumerate()
        .map(|(n, referrer)| {
            let mut row = make_row(
                n as i64 + 1,
                78,
                &format!("s-{n}"),
                Some(n as i32 + 1),
                "page_view",
                "page_view",
                at,
            );
            row.hostname = "app.example.test".into();
            row.referrer_hostname = (*referrer).into();
            row
        })
        .collect();
        insert_rows(&client, &rows).await;

        let wildcard = vec!["*.example.test".to_string()];
        let mut many: Vec<String> = (0..20_000)
            .map(|i| format!("site-{i:05}.example.invalid"))
            .collect();
        many.extend(wildcard.clone());
        let backend = ClickHouseEventsBackend::new(
            Arc::clone(&client),
            // Breakdown, then timeline; each with the wildcard, then 20k hosts.
            site_hosts_db(vec![
                (wildcard.clone(), Vec::new()),
                (Vec::new(), many.clone()),
                (wildcard, Vec::new()),
                (Vec::new(), many),
            ]),
        );
        let spec = || {
            PropertyBreakdownSpec::new(
                full_range(),
                project_scope(78),
                None,
                PropertyColumn::ReferrerHostname,
                "events",
                Some(20),
                None,
            )
        };
        for case in ["wildcard", "20k hosts"] {
            let breakdown = backend
                .query_property_breakdown(spec())
                .await
                .unwrap_or_else(|e| panic!("{case}: breakdown failed: {e}"));
            let mut values: Vec<(String, i64)> = breakdown
                .items
                .iter()
                .map(|i| (i.value.clone(), i.count))
                .collect();
            values.sort();
            assert_eq!(
                values,
                vec![
                    ("Direct".to_string(), 1),
                    ("search.example.invalid".to_string(), 1)
                ],
                "{case}"
            );
        }

        // The timeline counts the same events as the breakdown: same-site
        // referrers dropped, the empty key labelled "Direct".
        for case in ["wildcard", "20k hosts"] {
            let timeline = backend
                .query_property_timeline(PropertyTimelineSpec {
                    range: full_range(),
                    scope: project_scope(78),
                    event_name: None,
                    group_by_column: PropertyColumn::ReferrerHostname,
                    aggregation_level: "events".to_string(),
                    bucket_size: Some("1 day".to_string()),
                    include_crawlers: false,
                })
                .await
                .unwrap_or_else(|e| panic!("{case}: timeline failed: {e}"));
            let mut totals = std::collections::BTreeMap::<String, i64>::new();
            for item in timeline.items {
                *totals.entry(item.value).or_insert(0) += item.count;
            }
            assert_eq!(
                totals,
                std::collections::BTreeMap::from([
                    ("Direct".to_string(), 1),
                    ("search.example.invalid".to_string(), 1)
                ]),
                "{case}"
            );
        }
    }

    /// The pages under a referrer row count the same visitors as the row. No
    /// configured domains: one visitor on `alpha.example.test` referred by
    /// itself (same-site), one on `beta.example.test` referred by
    /// `alpha.example.test` (an outside referrer for that site).
    #[tokio::test]
    async fn ch_referrer_drill_down_counts_the_row_s_population() {
        let Some((_, client, _container)) = setup_clickhouse().await else {
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };
        let at = (Utc::now() - Duration::minutes(10)).timestamp_millis();
        let rows: Vec<SeedRow> = ["alpha.example.test", "beta.example.test"]
            .iter()
            .enumerate()
            .map(|(n, host)| {
                let mut row = make_row(
                    n as i64 + 1,
                    79,
                    &format!("s-{n}"),
                    Some(n as i32 + 1),
                    "page_view",
                    "page_view",
                    at,
                );
                row.hostname = (*host).into();
                row.referrer_hostname = "alpha.example.test".into();
                row
            })
            .collect();
        insert_rows(&client, &rows).await;
        let backend = ClickHouseEventsBackend::new(
            Arc::clone(&client),
            site_hosts_db(vec![(Vec::new(), Vec::new()), (Vec::new(), Vec::new())]),
        );
        let spec = |column, filters| {
            PropertyBreakdownSpec::new(
                full_range(),
                project_scope(79),
                None,
                column,
                "visitors",
                Some(20),
                filters,
            )
        };
        let row = backend
            .query_property_breakdown(spec(PropertyColumn::ReferrerHostname, None))
            .await
            .expect("referrer breakdown");
        assert_eq!(row.items.len(), 1, "{:?}", row.items);
        assert_eq!(row.items[0].value, "alpha.example.test");
        assert_eq!(row.items[0].count, 1);

        let pages = backend
            .query_property_breakdown(spec(
                PropertyColumn::Pathname,
                Some(crate::types::PropertyBreakdownFilters {
                    referrer: Some("alpha.example.test".to_string()),
                    ..Default::default()
                }),
            ))
            .await
            .expect("pages under the referrer");
        let pages_total: i64 = pages.items.iter().map(|i| i.count).sum();
        assert_eq!(pages_total, 1, "{:?}", pages.items);
    }

    /// Same seed and expectation as
    /// `a_retention_flag_split_reads_exposures_of_the_report_environment` on
    /// Timescale.
    #[tokio::test]
    async fn ch_retention_split_reads_one_environment() {
        use crate::services::events_service::tests::{
            assert_retention_reads_one_environment, RETENTION_ENVIRONMENT_SEED,
        };
        use crate::services::queries::{RetentionSpec, RetentionSplit};
        let Some((backend, client, _container)) = setup_clickhouse().await else {
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };
        let start = Utc::now() - Duration::days(14);
        let rows: Vec<SeedRow> = RETENTION_ENVIRONMENT_SEED
            .iter()
            .enumerate()
            .map(|(n, (env, minutes, name, variant))| {
                let at = start + Duration::days(1) + Duration::minutes(*minutes);
                let mut row = make_row(
                    n as i64 + 1,
                    43,
                    "s-1",
                    Some(7),
                    if *name == "page_view" {
                        "page_view"
                    } else {
                        "custom"
                    },
                    name,
                    at.timestamp_millis(),
                );
                row.environment_id = Some(i32::from(*env));
                if let Some(v) = variant {
                    row.props =
                        serde_json::json!({"flag_key": "checkout", "variant": v, "reason": "rule"})
                            .to_string();
                }
                row
            })
            .collect();
        insert_rows(&client, &rows).await;
        let split = backend
            .query_retention(RetentionSpec {
                scope: AnalyticsScope {
                    environment_id: Some(1),
                    ..AnalyticsScope::project(43)
                },
                start,
                cohorts: 2,
                periods: 2,
                start_event: None,
                return_event: None,
                split: Some(RetentionSplit::FlagVariant {
                    flag_key: "checkout".into(),
                }),
                end: Utc::now(),
                split_visitor_cap: crate::services::queries::MAX_RETENTION_SPLIT_VISITORS,
            })
            .await
            .expect("split retention");
        assert_retention_reads_one_environment(&split);
    }

    /// A resumed export counts and reads only what follows its `(timestamp,
    /// id)` cursor, within one millisecond too.
    #[tokio::test]
    async fn ch_event_pages_resume_within_one_millisecond() {
        use crate::services::queries::EventPageSpec;
        let Some((backend, client, _container)) = setup_clickhouse().await else {
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };
        let now = Utc::now();
        let at = (now - Duration::hours(1)).timestamp_millis();
        let rows = [
            make_row(1, 55, "s", Some(1), "page_view", "page_view", at),
            make_row(2, 55, "s", Some(1), "page_view", "page_view", at),
        ];
        insert_rows(&client, &rows).await;
        let start = chrono::DateTime::from_timestamp_millis(at).expect("timestamp");
        let resumed = EventPageSpec {
            scope: AnalyticsScope::project(55),
            start,
            end: now,
            event_name: None,
            include_crawlers: false,
            after: Some((start, 1)),
            limit: 1,
        };
        let count = backend
            .count_event_pages(resumed.clone(), 10)
            .await
            .expect("count");
        assert_eq!(count, 1);
        let page = backend.query_event_page(resumed).await.expect("page");
        assert_eq!(page.iter().map(|e| e.id).collect::<Vec<_>>(), vec![2]);
    }

    /// Same seed and expectations as
    /// `session_bounce_counts_one_page_sessions_and_skips_crawlers` on
    /// Timescale: the two implementations must agree.
    #[tokio::test]
    async fn ch_session_bounce_matches_the_timescale_definition() {
        let Some((backend, client, _container)) = setup_clickhouse().await else {
            println!("SKIPPED: ClickHouse container unavailable — this test asserted NOTHING");
            return;
        };
        let now = Utc::now();
        let t = |mins_ago: i64| (now - Duration::minutes(mins_ago)).timestamp_millis();
        let mut bot = make_row(6, 30, "s4", Some(4), "page_view", "page_view", t(10));
        bot.is_crawler = 1;
        let rows = [
            make_row(1, 30, "v2|s1|a", Some(1), "page_view", "page_view", t(50)),
            make_row(2, 30, "v2|s1|b", Some(1), "page_view", "page_view", t(40)),
            make_row(3, 30, "s2", Some(2), "page_view", "page_view", t(30)),
            make_row(4, 30, "s3", Some(3), "page_view", "page_view", t(20)),
            make_row(5, 30, "s3", Some(3), "click", "click", t(19)),
            bot,
            make_row(7, 30, "s5", Some(5), "page_view", "page_view", t(300)),
        ];
        insert_rows(&client, &rows).await;
        let counts = backend
            .query_session_bounce(crate::services::queries::SessionBounceSpec {
                range: TimeRange {
                    start: now - Duration::hours(2),
                    end: now,
                },
                scope: AnalyticsScope::project(30),
            })
            .await
            .expect("bounce");
        assert_eq!(
            counts,
            SessionBounceCounts {
                sessions: 3,
                bounced_sessions: 2
            }
        );
        let buckets = |bucket_secs| {
            backend.query_visitor_buckets(crate::services::queries::VisitorBucketsSpec {
                range: TimeRange {
                    start: now - Duration::hours(2),
                    end: now,
                },
                scope: AnalyticsScope::project(30),
                bucket_secs,
            })
        };
        // One ten-year bucket holds the whole range: visitors 1, 2 and 3;
        // the crawler and the 5-hour-old visit are out.
        let whole = buckets(315_360_000).await.expect("buckets");
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].visitors, 3);
        let hours = buckets(3_600).await.expect("hour buckets");
        assert!(hours
            .iter()
            .all(|b| b.bucket_start_secs % 3_600 == 0 && b.visitors <= 3));
    }
}
