// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The ClickHouse half of the release list: how many logs, spans and metric
//! points each release sent. The other signals are in PostgreSQL, which adds
//! them all up (`ReleaseService` in `temps-error-tracking`).
//!
//! The list counts what its links open. Traces and metrics are read from
//! ClickHouse alone, so the ones PostgreSQL holds from before ClickHouse was
//! turned on are not counted, until `temps backfill clickhouse` copies the
//! traces. Log pages read both stores, so PostgreSQL adds its old logs.

use serde::Deserialize;

use super::super::{bind_all, ch_query_err, ChBind, ClickHouseOtelStorage};
use super::{from_micros, with_final_settings};
use crate::storage::StorageResult;
use crate::types::{ReleaseSignalQuery, ReleaseSignals, StoredReleaseSignals};
use crate::OtelError;

/// Releases added up at most: they are held in memory and bound into one
/// PostgreSQL statement. A query with more is refused, because leaving some
/// out would make the counts and the total wrong.
const MAX_RELEASES: usize = 10_000;

const MAX_EXECUTION_SECS: &str = "10";

#[derive(::clickhouse::Row, Deserialize)]
struct ReleaseRow {
    release: String,
    first_seen: i64,
    last_seen: i64,
    logs: u64,
    spans: u64,
    metric_points: u64,
    example_trace_id: Option<String>,
    example_log_trace_id: Option<String>,
    example_metric_name: Option<String>,
}

/// One table's releases. `counts` and `examples` are the columns after the
/// times, in [`ReleaseRow`]'s order.
fn signal_sql(table: &str, time: &str, counts: &str, examples: &str, one_release: bool) -> String {
    let release = if one_release {
        "service_version = ?"
    } else {
        "service_version != ''"
    };
    // A NUL cannot be bound into PostgreSQL, whose list this joins, and
    // ingest there never stored one.
    format!(
        "SELECT toString(assumeNotNull(service_version)) AS release, \
                toUnixTimestamp64Micro(toDateTime64(min({time}), 6, 'UTC')) AS first_seen, \
                toUnixTimestamp64Micro(toDateTime64(max({time}), 6, 'UTC')) AS last_seen, \
                {counts}, {examples} \
         FROM {table} \
         WHERE project_id = ? AND {time} >= fromUnixTimestamp64Micro(?) \
           AND {time} <= fromUnixTimestamp64Micro(?) \
           AND {release} AND position(assumeNotNull(service_version), char(0)) = 0 \
         GROUP BY release"
    )
}

impl ClickHouseOtelStorage {
    pub(in crate::storage::clickhouse) async fn read_release_signals(
        &self,
        query: ReleaseSignalQuery,
    ) -> StorageResult<StoredReleaseSignals> {
        let postgres_holds_logs = self
            .legacy_logs_for(Some(query.start_time), Some(query.end_time))
            .await?
            .is_some();
        if query.project_id <= 0 {
            return Ok(StoredReleaseSignals {
                releases: Vec::new(),
                postgres_holds_logs,
            });
        }
        let one_release = query.release.is_some();
        // Spans and metrics are read as the span statistics are, without
        // FINAL: a re-sent span may count twice until its copies merge, and
        // collapsing them here would read every span of the window by key.
        let signals = [
            signal_sql(
                "log_events FINAL",
                "timestamp",
                "count() AS logs, 0 AS spans, 0 AS metric_points",
                "CAST(NULL, 'Nullable(String)') AS example_trace_id, \
                 min(trace_id) AS example_log_trace_id, \
                 CAST(NULL, 'Nullable(String)') AS example_metric_name",
                one_release,
            ),
            signal_sql(
                "spans",
                "start_time",
                "0 AS logs, count() AS spans, 0 AS metric_points",
                "toNullable(min(trace_id)) AS example_trace_id, \
                 CAST(NULL, 'Nullable(String)') AS example_log_trace_id, \
                 CAST(NULL, 'Nullable(String)') AS example_metric_name",
                one_release,
            ),
            signal_sql(
                "metrics",
                "timestamp",
                "0 AS logs, 0 AS spans, count() AS metric_points",
                "CAST(NULL, 'Nullable(String)') AS example_trace_id, \
                 CAST(NULL, 'Nullable(String)') AS example_log_trace_id, \
                 toNullable(min(metric_name)) AS example_metric_name",
                one_release,
            ),
        ];
        let sql = format!(
            "SELECT release, min(signal.first_seen) AS first_seen, \
                    max(signal.last_seen) AS last_seen, \
                    sum(signal.logs) AS logs, sum(signal.spans) AS spans, \
                    sum(signal.metric_points) AS metric_points, \
                    min(signal.example_trace_id) AS example_trace_id, \
                    min(signal.example_log_trace_id) AS example_log_trace_id, \
                    min(signal.example_metric_name) AS example_metric_name \
             FROM ({}) AS signal GROUP BY release LIMIT {}",
            signals.join(" UNION ALL "),
            MAX_RELEASES + 1
        );
        let mut binds = Vec::new();
        for _ in &signals {
            binds.push(ChBind::I32(query.project_id));
            binds.push(ChBind::I64(query.start_time.timestamp_micros()));
            binds.push(ChBind::I64(query.end_time.timestamp_micros()));
            binds.extend(query.release.clone().map(ChBind::Str));
        }
        let releases: Vec<ReleaseSignals> =
            with_final_settings(bind_all(self.read.query(&sql), binds))
                .with_setting("max_execution_time", MAX_EXECUTION_SECS)
                .fetch_all::<ReleaseRow>()
                .await
                .map_err(|error| ch_query_err("release_signals", error))?
                .into_iter()
                .map(ReleaseSignals::from)
                .collect();
        if releases.len() > MAX_RELEASES {
            return Err(OtelError::Validation {
                message: format!(
                    "Project {} received telemetry from more than {MAX_RELEASES} releases in \
                     this period. Ask for fewer days or for one release.",
                    query.project_id
                ),
            });
        }
        Ok(StoredReleaseSignals {
            releases,
            postgres_holds_logs,
        })
    }
}

impl From<ReleaseRow> for ReleaseSignals {
    fn from(row: ReleaseRow) -> Self {
        let example = |value: Option<String>| value.filter(|text| !text.contains('\0'));
        ReleaseSignals {
            release: row.release,
            first_seen: from_micros(row.first_seen),
            last_seen: from_micros(row.last_seen),
            logs: row.logs,
            spans: row.spans,
            metric_points: row.metric_points,
            example_trace_id: example(row.example_trace_id),
            example_log_trace_id: example(row.example_log_trace_id),
            example_metric_name: example(row.example_metric_name),
        }
    }
}
