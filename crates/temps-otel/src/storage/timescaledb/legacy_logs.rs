// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reads of the logs still in PostgreSQL on an installation that now stores
//! logs in ClickHouse. `ClickHouseOtelStorage` merges them with its own until
//! retention has removed the last one (ADR-016, phase 3).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseTransaction, QueryResult, Statement, StreamTrait,
    TransactionTrait,
};

use super::{
    destination_groups_sql, log_destination, log_filter, TimescaleDbStorage,
    LOG_DESTINATIONS_TIMEOUT_SECS, LOG_ORDER_SQL,
};
use crate::storage::clickhouse::logs::numeric;
use crate::storage::clickhouse::read_limits::READ_MAX_EXECUTION_TIME;
use crate::storage::log_merge::{
    answered, merge_destinations, split_page, LogOrderKey, PageSplit, RowStream,
};
use crate::storage::StorageResult;
use crate::types::{IngestIdentity, LogDestination, LogDestinationQuery, LogQuery};

/// The time range the logs in PostgreSQL cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LegacyLogBounds {
    pub oldest: DateTime<Utc>,
    pub newest: DateTime<Utc>,
}

impl TimescaleDbStorage {
    /// `None` when no log is stored in PostgreSQL. Both ends are index reads
    /// of one row, whatever the table holds.
    pub(crate) async fn legacy_log_bounds(&self) -> StorageResult<Option<LegacyLogBounds>> {
        let row = self
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT (SELECT timestamp FROM otel_log_events ORDER BY timestamp ASC LIMIT 1) \
                            AS oldest, \
                        (SELECT timestamp FROM otel_log_events ORDER BY timestamp DESC LIMIT 1) \
                            AS newest",
            ))
            .await?;
        let Some(row) = row else { return Ok(None) };
        let oldest: Option<DateTime<Utc>> = row.try_get("", "oldest")?;
        let newest: Option<DateTime<Utc>> = row.try_get("", "newest")?;
        Ok(oldest
            .zip(newest)
            .map(|(oldest, newest)| LegacyLogBounds { oldest, newest }))
    }

    /// When the last retry receipt of a log stored in PostgreSQL expires, or
    /// `None` when none is left.
    pub(crate) async fn log_receipts_expire_at(&self) -> StorageResult<Option<DateTime<Utc>>> {
        let row = self
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT max(expires_at) AS expires_at FROM otel_ingest_receipts \
                 WHERE signal = 'logs' AND expires_at > NOW()",
            ))
            .await?;
        match row {
            Some(row) => Ok(row.try_get("", "expires_at")?),
            None => Ok(None),
        }
    }

    /// Which of `identities` PostgreSQL already stored a log for, by their
    /// unexpired receipts. Reads only: nothing is claimed.
    pub(crate) async fn stored_log_identities(
        &self,
        identities: &[(i32, &IngestIdentity)],
    ) -> StorageResult<HashSet<(i32, String)>> {
        let (projects, keys): (Vec<i32>, Vec<String>) = identities
            .iter()
            .map(|(project_id, identity)| (*project_id, identity.as_str().to_string()))
            .unzip();
        self.db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT r.project_id, r.source_key FROM otel_ingest_receipts r \
                 JOIN unnest($1::int[], $2::text[]) AS sent(project_id, source_key) \
                   ON r.project_id = sent.project_id AND r.source_key = sent.source_key \
                 WHERE r.signal = 'logs' AND r.expires_at > NOW()",
                [projects.into(), keys.into()],
            ))
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get("", "project_id")?,
                    row.try_get("", "source_key")?,
                ))
            })
            .collect()
    }

    /// Which rows of each store make up the page `offset`, `limit` of the
    /// logs `query` matches in either, given the ClickHouse rows' keys in page
    /// order. See [`split_page`].
    pub(crate) async fn split_log_page<R: Send>(
        &self,
        query: &LogQuery,
        clickhouse: RowStream<'_, (LogOrderKey, R)>,
        offset: u64,
        limit: u64,
    ) -> StorageResult<PageSplit<R>> {
        let (where_sql, mut values, next_param) = log_filter(query)?;
        let rows = i64::try_from(offset.saturating_add(limit)).unwrap_or(i64::MAX);
        values.push(rows.into());
        let sql = format!(
            "SELECT timestamp, attributes->>'temps.sentry.timestamp' AS sentry_time, \
                    attributes->>'sentry.timestamp.sequence' AS sentry_sequence \
             FROM otel_log_events WHERE {where_sql} \
             ORDER BY {LOG_ORDER_SQL} LIMIT ${next_param}"
        );
        let clickhouse = answered(clickhouse).await?;
        let tx = self.bounded_read(READ_MAX_EXECUTION_TIME.as_secs()).await?;
        let split = {
            let postgres = stream_rows(&tx, sql, values, |row| {
                let timestamp: DateTime<Utc> = row.try_get("", "timestamp")?;
                let key = |column: &str| -> StorageResult<Option<String>> {
                    let text: Option<String> = row.try_get("", column)?;
                    Ok(text.as_deref().and_then(numeric::sort_key))
                };
                Ok(LogOrderKey {
                    timestamp_micros: timestamp.timestamp_micros(),
                    sentry_time: key("sentry_time")?,
                    sentry_sequence: key("sentry_sequence")?,
                })
            })
            .await?;
            split_page(clickhouse, postgres, offset, limit).await?
        };
        tx.commit().await?;
        Ok(split)
    }

    /// The workload's most used destinations in either store, given every
    /// ClickHouse one ordered as [`merge_destinations`] needs.
    pub(crate) async fn merged_log_destinations(
        &self,
        query: &LogDestinationQuery,
        clickhouse: RowStream<'_, LogDestination>,
    ) -> StorageResult<Vec<LogDestination>> {
        let sql = format!(
            "{} ORDER BY host COLLATE \"C\" NULLS FIRST, port COLLATE \"C\" NULLS FIRST, \
             address COLLATE \"C\" NULLS FIRST",
            destination_groups_sql()
        );
        let values = vec![
            query.workload.kind.as_str().into(),
            query.workload.id.into(),
            query.start_time.into(),
        ];
        let clickhouse = answered(clickhouse).await?;
        let tx = self
            .bounded_read(u64::from(LOG_DESTINATIONS_TIMEOUT_SECS))
            .await?;
        let merged = {
            let postgres = stream_rows(&tx, sql, values, log_destination).await?;
            merge_destinations(clickhouse, postgres, query.limit as usize).await?
        };
        tx.commit().await?;
        Ok(merged)
    }

    /// A transaction whose statements PostgreSQL stops after `seconds`.
    async fn bounded_read(&self, seconds: u64) -> StorageResult<DatabaseTransaction> {
        let tx = self.db.begin().await?;
        tx.execute_unprepared(&format!("SET LOCAL statement_timeout = '{seconds}s'"))
            .await?;
        Ok(tx)
    }
}

async fn stream_rows<T: Send + 'static>(
    tx: &DatabaseTransaction,
    sql: String,
    values: Vec<sea_orm::Value>,
    read: fn(&QueryResult) -> StorageResult<T>,
) -> StorageResult<RowStream<'_, T>> {
    let rows = tx
        .stream(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            values,
        ))
        .await?;
    Ok(rows
        .map(move |row| row.map_err(Into::into).and_then(|row| read(&row)))
        .boxed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;
    use temps_workload::{WorkloadKind, WorkloadRef};

    /// Both merges wait for ClickHouse, which can take a minute, before they
    /// take a pooled connection. Here the pool has one, and ClickHouse answers
    /// only if it can be had meanwhile.
    #[tokio::test]
    async fn no_connection_is_held_while_clickhouse_works() {
        let test_db = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let mut options = sea_orm::ConnectOptions::new(test_db.database_url.clone());
        options
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5));
        let db = Arc::new(sea_orm::Database::connect(options).await.unwrap());
        let storage = TimescaleDbStorage::new(db.clone(), None);
        let answer = |db: Arc<sea_orm::DatabaseConnection>| async move {
            db.execute_unprepared("SELECT 1").await?;
            Ok(())
        };

        let now = Utc::now();
        let connection = answer(db.clone());
        let keys = futures::stream::once(async move {
            connection.await.map(|()| {
                let key = LogOrderKey {
                    timestamp_micros: now.timestamp_micros(),
                    sentry_time: None,
                    sentry_sequence: None,
                };
                (key, "newest")
            })
        });
        let query = LogQuery {
            project_id: 1,
            ..Default::default()
        };
        let split = storage
            .split_log_page(&query, keys.boxed(), 0, 10)
            .await
            .unwrap();
        assert_eq!(split.new_rows, ["newest"]);

        let connection = answer(db);
        let groups = futures::stream::once(async move {
            connection.await.map(|()| LogDestination {
                host: Some("api.example.com".into()),
                port: Some("443".into()),
                address: None,
                connections: 1,
                first_seen: now,
                last_seen: now,
            })
        });
        let query = LogDestinationQuery {
            workload: WorkloadRef::new(WorkloadKind::Sandbox, 9),
            start_time: now,
            limit: 10,
        };
        let merged = storage
            .merged_log_destinations(&query, groups.boxed())
            .await
            .unwrap();
        assert_eq!(merged.len(), 1);
    }
}
