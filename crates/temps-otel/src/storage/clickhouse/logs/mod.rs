// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Log events in ClickHouse (ADR-016 phase 3): the `log_events` table of
//! `0010_log_events.sql`, and the reads that also cover the logs PostgreSQL
//! still holds from before ClickHouse was turned on.
//!
//! # No record twice, no record dropped
//!
//! PostgreSQL claims an adapter's record identity in the transaction that
//! inserts the record. ClickHouse cannot join a transaction, and a claim kept
//! anywhere else could outlive a failed insert and make the retry drop the
//! record. So there is no claim here. As for spans, the row's own key makes
//! writing it twice harmless ([`record_ids`]), and there is only one step, so
//! there is no state a crash can leave half done:
//!
//! - an insert failed, or its outcome is unknown: `OtelService` tries again
//!   under the same delivery id, and rows that had arrived are replaced by
//!   equal ones
//! - the sender sends the batch again, because it got no answer or a 503: a
//!   record with an identity is the same row, however much later. A record
//!   without one (plain OTLP) has nothing to recognise it by. It is stored
//!   again if it had arrived the first time, which nobody knows when an
//!   attempt timed out
//!
//! Merges collapse equal rows in the background, so every read collapses them
//! itself and never shows or counts one twice. The one precondition is that a
//! re-sent record carries the same timestamp, which is part of the key: the
//! adapters take it from the payload.
//!
//! For the hour after ClickHouse is turned on, a sender may repeat a record
//! that PostgreSQL stored. Its receipt is still there, and is checked
//! ([`LegacyLogs`]). The other direction is not covered: PostgreSQL alone does
//! not look in ClickHouse, so a record repeated just after ClickHouse is turned
//! off is stored there again, and shown twice once both are read.

mod filter;
mod legacy;
pub(crate) mod numeric;
mod releases;

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::migrations::WriteTable;
use super::{bind_all, ch_ingest_err, ch_query_err, ChCountRow, ClickHouseOtelStorage};
use crate::log_attributes::LogAttributeType;
use crate::storage::log_merge::{merge_pages, LogOrderKey, RowStream};
use crate::storage::timescaledb::LOG_DESTINATIONS_TIMEOUT_SECS;
use crate::storage::{OtelStorage, StorageResult};
use crate::types::{
    IngestIdentity, LogDestination, LogDestinationQuery, LogQuery, LogRecord, LogSeverity,
    ResourceInfo,
};
use filter::{log_filter, EnvironmentLogScope, LogFilterSql};
pub(super) use legacy::LegacyLogs;

/// Rows per insert request, as for spans and metrics.
const MAX_LOG_INSERT_BATCH: usize = 10_000;

/// Newest first, then the Sentry SDK's own order for logs that share a
/// timestamp, then the latest stored: the order of the PostgreSQL store, whose
/// serial id grows with the insert and with the position in the batch.
///
/// `timestamp` follows the equality on `project_id` in the sort key, so a
/// project's page is read backwards from its end and stops when it is full.
/// `LIMIT 1 BY` drops the copies merges have not collapsed yet.
const PAGE_ORDER_SQL: &str = "ORDER BY timestamp DESC, order_time DESC NULLS LAST, \
     order_seq DESC NULLS LAST, _version DESC, batch_index DESC, record_id DESC \
     LIMIT 1 BY project_id, timestamp, record_id";

/// Makes `FINAL` cheap. Copies of one record are equal, so a filter keeps all
/// of them or none, and it is safe to apply filters and skip indexes before
/// the copies are collapsed. Copies share a timestamp, hence a partition.
const FINAL_SETTINGS: [(&str, &str); 3] = [
    ("optimize_move_to_prewhere_if_final", "1"),
    ("use_skip_indexes_if_final", "1"),
    ("do_not_merge_across_partitions_select_final", "1"),
];

/// A row to insert, borrowing the record. Field order and types follow
/// `0010_log_events.sql`.
#[derive(::clickhouse::Row, Serialize)]
struct NewLogRow<'a> {
    project_id: i32,
    deployment_id: Option<i32>,
    service_name: &'a str,
    service_version: Option<&'a str>,
    deployment_environment: Option<&'a str>,
    timestamp: i64,
    observed_timestamp: i64,
    severity: &'a str,
    severity_text: &'a str,
    body: &'a str,
    trace_id: Option<&'a str>,
    span_id: Option<&'a str>,
    attributes: Vec<(&'a str, &'a str)>,
    attribute_types: Vec<(&'a str, &'a str)>,
    workload_kind: Option<&'a str>,
    workload_id: Option<i64>,
    order_time: Option<String>,
    order_seq: Option<String>,
    record_id: u128,
    batch_index: u32,
    _version: u64,
    retention_days: u16,
}

/// The columns of a [`LogRow`], in its field order.
const LOG_COLUMNS: &str = "project_id, deployment_id, service_name, service_version, \
     deployment_environment, timestamp, observed_timestamp, severity, severity_text, body, \
     trace_id, span_id, attributes, attribute_types, workload_kind, workload_id";

#[derive(::clickhouse::Row, Deserialize)]
struct LogRow {
    project_id: i32,
    deployment_id: Option<i32>,
    service_name: String,
    service_version: Option<String>,
    deployment_environment: Option<String>,
    timestamp: i64,
    observed_timestamp: i64,
    severity: String,
    severity_text: String,
    body: String,
    trace_id: Option<String>,
    span_id: Option<String>,
    attributes: Vec<(String, String)>,
    attribute_types: Vec<(String, String)>,
    workload_kind: Option<String>,
    workload_id: Option<i64>,
}

/// The table's sort key, which names one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LogRowId {
    project_id: i32,
    timestamp: i64,
    record_id: u128,
}

#[derive(::clickhouse::Row, Deserialize)]
struct LogKeyRow {
    project_id: i32,
    timestamp: i64,
    record_id: u128,
    order_time: Option<String>,
    order_seq: Option<String>,
}

#[derive(::clickhouse::Row, Deserialize)]
struct DestinationRow {
    host: Option<String>,
    port: Option<String>,
    address: Option<String>,
    connections: u64,
    first_seen: i64,
    last_seen: i64,
}

fn from_micros(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap_or_default()
}

fn order_time(attributes: &BTreeMap<String, String>) -> Option<String> {
    numeric::sort_key(attributes.get("temps.sentry.timestamp")?)
}

fn order_sequence(attributes: &BTreeMap<String, String>) -> Option<String> {
    numeric::sort_key(attributes.get("sentry.timestamp.sequence")?)
}

fn order_key(record: &LogRecord) -> LogOrderKey {
    LogOrderKey {
        timestamp_micros: record.timestamp.timestamp_micros(),
        sentry_time: order_time(&record.attributes),
        sentry_sequence: order_sequence(&record.attributes),
    }
}

/// The id a record's row is keyed on, or `None` for a record that repeats an
/// identity earlier in the same batch and is not stored again.
///
/// An identified record's id comes from its identity, so it is the same row
/// every time it is sent. Any other record's id is `delivery`, which the
/// caller keeps for every attempt to store one batch, with the record's
/// position in place of the last 32 bits: attempts repeat the rows, and two
/// equal records are still two.
fn record_ids(delivery: Uuid, records: &[LogRecord]) -> Vec<Option<u128>> {
    let mut seen: HashSet<(Option<i32>, u128)> = HashSet::new();
    records
        .iter()
        .enumerate()
        .map(|(index, record)| match &record.ingest_identity {
            Some(identity) => {
                let id = identity.row_id();
                seen.insert((record.project_id, id)).then_some(id)
            }
            None => Some((delivery.as_u128() & !u128::from(u32::MAX)) | index as u128),
        })
        .collect()
}

impl<'a> NewLogRow<'a> {
    fn new(
        record: &'a LogRecord,
        severity: &'a str,
        record_id: u128,
        batch_index: u32,
        version: u64,
        retention_days: u16,
    ) -> Self {
        Self {
            project_id: record.project_id.unwrap_or(0),
            deployment_id: record.deployment_id,
            service_name: &record.resource.service_name,
            service_version: record.resource.service_version.as_deref(),
            deployment_environment: record.resource.deployment_environment.as_deref(),
            // Finer digits are dropped, as PostgreSQL does.
            timestamp: record.timestamp.timestamp_micros(),
            observed_timestamp: record.observed_timestamp.timestamp_micros(),
            severity,
            severity_text: &record.severity_text,
            body: &record.body,
            trace_id: record.trace_id.as_deref(),
            span_id: record.span_id.as_deref(),
            attributes: record
                .attributes
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect(),
            attribute_types: record
                .attribute_types
                .iter()
                .map(|(key, ty)| (key.as_str(), ty.as_str()))
                .collect(),
            workload_kind: record.workload.map(|workload| workload.kind.as_str()),
            workload_id: record.workload.map(|workload| workload.id),
            order_time: order_time(&record.attributes),
            order_seq: order_sequence(&record.attributes),
            record_id,
            batch_index,
            _version: version,
            retention_days,
        }
    }
}

impl From<LogRow> for LogRecord {
    fn from(row: LogRow) -> Self {
        let workload = row
            .workload_kind
            .zip(row.workload_id)
            .and_then(|(kind, id)| Some(temps_workload::WorkloadRef::new(kind.parse().ok()?, id)));
        LogRecord {
            ingest_identity: None,
            project_id: Some(row.project_id).filter(|id| *id != 0),
            deployment_id: row.deployment_id,
            workload,
            resource: ResourceInfo {
                service_name: row.service_name,
                service_version: row.service_version,
                deployment_environment: row.deployment_environment,
                attributes: BTreeMap::new(),
            },
            timestamp: from_micros(row.timestamp),
            observed_timestamp: from_micros(row.observed_timestamp),
            severity: LogSeverity::from_stored(&row.severity),
            severity_text: row.severity_text,
            body: row.body,
            trace_id: row.trace_id,
            span_id: row.span_id,
            attributes: row.attributes.into_iter().collect(),
            attribute_types: row
                .attribute_types
                .into_iter()
                .filter_map(|(key, ty)| Some((key, LogAttributeType::from_stored(&ty)?)))
                .collect(),
        }
    }
}

impl From<DestinationRow> for LogDestination {
    fn from(row: DestinationRow) -> Self {
        LogDestination {
            host: row.host,
            port: row.port,
            address: row.address,
            connections: row.connections,
            first_seen: from_micros(row.first_seen),
            last_seen: from_micros(row.last_seen),
        }
    }
}

/// The rows of a ClickHouse query one at a time, for a merge with the ones in
/// PostgreSQL.
///
/// ClickHouse keeps its answer, on disk when it is large, until the query has
/// finished (`wait_end_of_query`). So the first row means that the rest needs no
/// more work, and the merge can take a PostgreSQL connection: see [`answered`].
///
/// [`answered`]: crate::storage::log_merge::answered
fn stream_rows<R, T>(
    operation: &'static str,
    query: ::clickhouse::query::Query,
    read: fn(R) -> T,
) -> StorageResult<RowStream<'static, T>>
where
    R: ::clickhouse::RowOwned + ::clickhouse::RowRead + Send + 'static,
    T: Send + 'static,
{
    let cursor = query
        .with_setting("wait_end_of_query", "1")
        .fetch::<R>()
        .map_err(|error| ch_query_err(operation, error))?;
    Ok(
        futures::stream::try_unfold(cursor, |mut cursor| async move {
            Ok(cursor.next().await?.map(|row| (row, cursor)))
        })
        .map_ok(read)
        .map_err(move |error| ch_query_err(operation, error))
        .boxed(),
    )
}

impl ClickHouseOtelStorage {
    pub(super) async fn insert_logs(
        &self,
        delivery: Uuid,
        records: &[LogRecord],
    ) -> StorageResult<u64> {
        if records.is_empty() {
            return Ok(0);
        }
        self.ensure_migrated(WriteTable::Logs, "store_logs")?;

        let ids = record_ids(delivery, records);
        let in_postgres = self.stored_in_postgres(records).await?;
        let rows: Vec<(usize, u128)> = ids
            .into_iter()
            .enumerate()
            .filter_map(|(index, id)| Some((index, id?)))
            .filter(|(index, _)| {
                let record = &records[*index];
                match (record.project_id, &record.ingest_identity) {
                    (Some(project_id), Some(identity)) if !in_postgres.is_empty() => {
                        !in_postgres.contains(&(project_id, identity.as_str().to_string()))
                    }
                    _ => true,
                }
            })
            .collect();

        // One version for the batch: a later attempt or delivery replaces an
        // earlier one, and batch_index orders the records within it.
        let version = u64::try_from(Utc::now().timestamp_micros()).unwrap_or(0);
        for chunk in rows.chunks(MAX_LOG_INSERT_BATCH) {
            let mut insert = self
                .ch
                .insert::<NewLogRow<'_>>(WriteTable::Logs.table_name())
                .await
                .map_err(|error| ch_ingest_err("store_logs (inserter setup)", error))?;
            for (index, record_id) in chunk {
                let record = &records[*index];
                let severity = record.severity.to_string();
                let retention_days = match record.project_id {
                    Some(project_id) => self
                        .resolver
                        .resolve(project_id, temps_core::RetentionTable::Logs),
                    None => self
                        .resolver
                        .resolve_unscoped(temps_core::RetentionTable::Logs),
                };
                let row = NewLogRow::new(
                    record,
                    &severity,
                    *record_id,
                    u32::try_from(*index).unwrap_or(u32::MAX),
                    version,
                    retention_days,
                );
                insert
                    .write(&row)
                    .await
                    .map_err(|error| ch_ingest_err("store_logs (write)", error))?;
            }
            insert
                .end()
                .await
                .map_err(|error| ch_ingest_err("store_logs (end)", error))?;
        }
        Ok(rows.len() as u64)
    }

    /// The records of `records` PostgreSQL stored before ClickHouse was turned
    /// on, by identity. Costs one atomic load once their receipts expired.
    async fn stored_in_postgres(
        &self,
        records: &[LogRecord],
    ) -> StorageResult<HashSet<(i32, String)>> {
        let identities: Vec<(i32, &IngestIdentity)> = records
            .iter()
            .filter_map(|record| Some((record.project_id?, record.ingest_identity.as_ref()?)))
            .collect();
        if identities.is_empty() || !self.legacy_logs.has_receipts(&self.inner).await? {
            return Ok(HashSet::new());
        }
        self.inner.stored_log_identities(&identities).await
    }

    /// The query's filter for `log_events`, or `None` when it can match no row.
    async fn log_filter(&self, query: &LogQuery) -> StorageResult<Option<LogFilterSql>> {
        let environment = match query.environment_id {
            Some(environment_id) => {
                let project_id = self.inner.environment_project(environment_id).await?;
                let spans = match project_id {
                    Some(project_id) => {
                        self.inner
                            .environment_span_scope(project_id, environment_id)
                            .await?
                    }
                    None => Default::default(),
                };
                Some(EnvironmentLogScope {
                    environment_id,
                    project_id,
                    spans,
                })
            }
            None => None,
        };
        log_filter(query, environment.as_ref())
    }

    /// One page of `log_events`. The page is found from the narrow columns it
    /// is ordered by, and only its own rows are then read in full: bodies and
    /// attributes are most of the table.
    async fn log_page(
        &self,
        filter: &LogFilterSql,
        limit: u64,
        offset: u64,
    ) -> StorageResult<Vec<LogRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {LOG_COLUMNS} FROM log_events \
             WHERE (project_id, timestamp, record_id) IN (\
                 SELECT project_id, timestamp, record_id FROM log_events WHERE {} \
                 {PAGE_ORDER_SQL} LIMIT ? OFFSET ?) \
             {PAGE_ORDER_SQL}",
            filter.sql
        );
        let mut page = bind_all(self.read.query(&sql), filter.binds.clone())
            .bind(limit)
            .bind(offset);
        if filter.matches_whole_range {
            // The page is the end of the range. More threads would each start
            // on a part of the range that the page never reaches.
            page = page.with_setting("max_threads", "1");
        }
        let rows = page
            .fetch_all::<LogRow>()
            .await
            .map_err(|error| ch_query_err("query_logs", error))?;
        Ok(rows.into_iter().map(LogRecord::from).collect())
    }

    /// The rows `ids`, in page order.
    async fn log_rows(&self, ids: &[LogRowId]) -> StorageResult<Vec<LogRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {LOG_COLUMNS} FROM log_events \
             WHERE (project_id, timestamp, record_id) IN (\
                 SELECT toInt32(id.1), fromUnixTimestamp64Micro(toInt64(id.2), 'UTC'), \
                        toUInt128(id.3) \
                 FROM (SELECT arrayJoin(arrayZip(?, ?, ?)) AS id)) \
             {PAGE_ORDER_SQL}"
        );
        let projects: Vec<i32> = ids.iter().map(|id| id.project_id).collect();
        let timestamps: Vec<i64> = ids.iter().map(|id| id.timestamp).collect();
        let records: Vec<String> = ids.iter().map(|id| id.record_id.to_string()).collect();
        let rows = self
            .read
            .query(&sql)
            .bind(projects)
            .bind(timestamps)
            .bind(records)
            .fetch_all::<LogRow>()
            .await
            .map_err(|error| ch_query_err("query_logs (rows of the page)", error))?;
        Ok(rows.into_iter().map(LogRecord::from).collect())
    }

    /// The order keys and ids of the first `limit` rows, in page order.
    fn log_keys(
        &self,
        filter: &LogFilterSql,
        limit: u64,
    ) -> StorageResult<RowStream<'static, (LogOrderKey, LogRowId)>> {
        let sql = format!(
            "SELECT project_id, timestamp, record_id, order_time, order_seq FROM log_events WHERE {} \
             {PAGE_ORDER_SQL} LIMIT ?",
            filter.sql
        );
        stream_rows::<LogKeyRow, _>(
            "query_logs (page position)",
            bind_all(self.read.query(&sql), filter.binds.clone()).bind(limit),
            |row| {
                let id = LogRowId {
                    project_id: row.project_id,
                    timestamp: row.timestamp,
                    record_id: row.record_id,
                };
                let key = LogOrderKey {
                    timestamp_micros: row.timestamp,
                    sentry_time: row.order_time,
                    sentry_sequence: row.order_seq,
                };
                (key, id)
            },
        )
    }

    /// A page of the logs of both stores.
    ///
    /// PostgreSQL is not read when it holds no log in the query's time range,
    /// nor when the page fills up with ClickHouse rows newer than everything
    /// PostgreSQL holds, which is every first page soon after the switch.
    pub(super) async fn read_logs(&self, query: LogQuery) -> StorageResult<Vec<LogRecord>> {
        let limit = query.limit.unwrap_or(100).min(1000);
        let offset = query.offset.unwrap_or(0);
        let Some(filter) = self.log_filter(&query).await? else {
            return Ok(Vec::new());
        };
        let page = self.log_page(&filter, limit, offset).await?;
        let Some(legacy) = self
            .legacy_logs_for(query.start_time, query.end_time)
            .await?
        else {
            return Ok(page);
        };
        let newer_than_legacy = page
            .last()
            .is_some_and(|record| record.timestamp > legacy.newest);
        if limit == 0 || (page.len() as u64 == limit && newer_than_legacy) {
            return Ok(page);
        }

        let old_page = |limit, offset| {
            self.inner.query_logs(LogQuery {
                limit: Some(limit),
                offset: Some(offset),
                ..query.clone()
            })
        };
        let (new, old) = if offset == 0 {
            (page, old_page(limit, 0).await?)
        } else {
            let keys = self.log_keys(&filter, offset.saturating_add(limit))?;
            let split = self
                .inner
                .split_log_page(&query, keys, offset, limit)
                .await?;
            let new = self.log_rows(&split.new_rows);
            let old = async {
                match split.old_limit {
                    0 => Ok(Vec::new()),
                    limit => old_page(limit, split.old_offset).await,
                }
            };
            futures::try_join!(new, old)?
        };
        Ok(merge_pages(new, old, limit as usize, order_key))
    }

    pub(super) async fn count_log_rows(&self, query: LogQuery) -> StorageResult<u64> {
        let Some(filter) = self.log_filter(&query).await? else {
            return Ok(0);
        };
        let sql = format!(
            "SELECT count() AS cnt FROM log_events FINAL WHERE {}",
            filter.sql
        );
        let count = with_final_settings(bind_all(self.read.query(&sql), filter.binds))
            .fetch_one::<ChCountRow>()
            .await
            .map_err(|error| ch_query_err("count_logs", error))?
            .cnt;
        match self
            .legacy_logs_for(query.start_time, query.end_time)
            .await?
        {
            Some(_) => Ok(count.saturating_add(self.inner.count_logs(query).await?)),
            None => Ok(count),
        }
    }

    /// See [`crate::storage::OtelStorage::log_destinations`]. The grouping is
    /// the PostgreSQL store's `destination_groups_sql`.
    pub(super) async fn read_log_destinations(
        &self,
        query: LogDestinationQuery,
    ) -> StorageResult<Vec<LogDestination>> {
        let legacy = self.legacy_logs_for(Some(query.start_time), None).await?;
        // Alone, ClickHouse picks the most used. Otherwise that is only known
        // after both stores are added up, so it returns every destination in
        // the order the merge needs.
        let order = match legacy {
            Some(_) => {
                "ORDER BY host ASC NULLS FIRST, port ASC NULLS FIRST, address ASC NULLS FIRST"
            }
            None => {
                "ORDER BY connections DESC, host ASC NULLS LAST, port ASC NULLS LAST, \
                 address ASC NULLS LAST LIMIT ?"
            }
        };
        let sql = format!(
            "SELECT host, port, address, sum(count) AS connections, \
                    min(started) AS first_seen, max(started) AS last_seen \
             FROM (SELECT if(mapContains(attributes, 'server.address') \
                             AND NOT match(attributes['server.address'], \
                                 '^([0-9]+([.][0-9]+){{3}}|.*:.*)$'), \
                             attributes['server.address'], NULL) AS host, \
                          if(mapContains(attributes, 'server.port'), \
                             attributes['server.port'], NULL) AS port, \
                          if(mapContains(attributes, 'network.peer.address'), \
                             replaceRegexpOne(attributes['network.peer.address'], \
                                 '^::ffff:([0-9]+([.][0-9]+){{3}})$', '\\\\1'), NULL) AS address, \
                          if(match(attributes['temps.egress.count'], '^[1-9][0-9]{{0,9}}$'), \
                             toUInt64OrZero(attributes['temps.egress.count']), 1) AS count, \
                          toUnixTimestamp64Micro(timestamp) AS started \
                   FROM log_events FINAL \
                   WHERE workload_kind = ? AND workload_id = ? \
                     AND timestamp >= fromUnixTimestamp64Micro(?) \
                     AND attributes['temps.egress.outcome'] = 'allowed' \
                     AND attributes['temps.egress.kind'] != 'relay') \
             GROUP BY host, port, address {order}"
        );
        let timeout = Duration::from_secs(u64::from(LOG_DESTINATIONS_TIMEOUT_SECS));
        let groups = with_final_settings(self.read.query(&sql))
            .with_setting("max_execution_time", timeout.as_secs().to_string())
            .bind(query.workload.kind.as_str())
            .bind(query.workload.id)
            .bind(query.start_time.timestamp_micros());
        if legacy.is_none() {
            return Ok(groups
                .bind(query.limit)
                .fetch_all::<DestinationRow>()
                .await
                .map_err(|error| ch_query_err("log_destinations", error))?
                .into_iter()
                .map(LogDestination::from)
                .collect());
        }
        let groups = stream_rows::<DestinationRow, _>("log_destinations", groups, Into::into)?;
        self.inner.merged_log_destinations(&query, groups).await
    }
}

fn with_final_settings(query: ::clickhouse::query::Query) -> ::clickhouse::query::Query {
    FINAL_SETTINGS
        .into_iter()
        .fold(query, |query, (name, value)| {
            query.with_setting(name, value)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A merge takes a PostgreSQL connection once the first row is there, which
    /// is only soon enough if ClickHouse has finished by then.
    #[tokio::test]
    async fn rows_to_merge_are_sent_once_the_query_has_finished() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            seen.lock().unwrap().push(uri.to_string());
            std::future::ready(())
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let query = ::clickhouse::Client::default()
            .with_url(url)
            .query("SELECT 1");
        let rows = stream_rows::<LogKeyRow, _>("test", query, |row| row.timestamp).unwrap();
        // The answer is empty; only what was asked matters.
        let _ = rows.collect::<Vec<_>>().await;
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].contains("wait_end_of_query=1"), "{}", asked[0]);
    }
}
