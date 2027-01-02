// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which chunks of a hypertable a query opens.
//!
//! TimescaleDB can leave chunks out of a query at two moments. While
//! planning, it opens only the chunks whose time range the query's bounds
//! allow. When the bounds cannot be evaluated at that point (a bound cast to
//! `timestamp` is compared through the session time zone, for one), the
//! planner opens every chunk and the executor drops the unneeded ones later.
//! The rows returned are the same, but planning then costs time proportional
//! to the number of chunks the table has, on every execution.
//!
//! PostgreSQL locks each relation the planner opens and keeps the lock until
//! the transaction ends, so the chunks a transaction has locked after running
//! one query are the chunks that query opened. [`chunks_locked_by`] reports
//! them, for tests that must fail when a query stops being excluded while
//! planning. It needs a pool of one connection ([`TestDatabase::single_session`]):
//! the transaction, the query under test and the lock count must share a
//! session.

use std::future::Future;
use std::sync::Arc;

use sea_orm::prelude::DateTimeUtc;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, DbErr,
    FromQueryResult, Statement,
};

use crate::TestDatabase;

/// The chunks of a hypertable one transaction locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromQueryResult)]
pub struct LockedChunks {
    /// Chunks the hypertable has.
    pub total: i64,
    /// Chunks the transaction locked.
    pub locked: i64,
    /// Locked chunks whose time range lies entirely outside the window given
    /// to [`chunks_locked_by`]: no row the query may read is in them.
    pub outside: i64,
}

#[derive(FromQueryResult)]
struct Name {
    name: String,
}

impl TestDatabase {
    /// A pool of exactly one connection to this test database.
    ///
    /// Session state set on it (a time zone, an open transaction) is what the
    /// next query through the pool runs under, so a service built on it can
    /// be exercised in a session that differs from the default one.
    pub async fn single_session(&self) -> Result<Arc<DatabaseConnection>, DbErr> {
        let schema = Name::find_by_statement(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT current_schema()::text AS name",
        ))
        .one(self.db.as_ref())
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("current_schema() returned no row".to_string()))?
        .name;

        let mut options = ConnectOptions::new(self.database_url.clone());
        options
            .max_connections(1)
            .min_connections(1)
            .sqlx_logging(false);
        let session = Database::connect(options).await?;
        // The schema name comes from the server, quoted as an identifier.
        session
            .execute_unprepared(&format!(
                "SET search_path TO \"{}\", public",
                schema.replace('"', "\"\"")
            ))
            .await?;
        Ok(Arc::new(session))
    }
}

/// Runs `query` in a transaction on `session` and reports the chunks of
/// `hypertable` (in the session's current schema) the transaction locked,
/// and how many of them hold no row between `from` and `to` inclusive.
///
/// `session` must come from [`TestDatabase::single_session`], and `query`
/// must run on that same pool. The transaction is rolled back.
pub async fn chunks_locked_by<F, Fut, T>(
    session: &DatabaseConnection,
    hypertable: &str,
    from: DateTimeUtc,
    to: DateTimeUtc,
    query: F,
) -> Result<(T, LockedChunks), DbErr>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    session.execute_unprepared("BEGIN").await?;
    let output = query().await;
    let locks = LockedChunks::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        r#"
        WITH chunks AS (
            SELECT c.range_start, c.range_end,
                   EXISTS (
                       SELECT 1
                       FROM pg_locks l
                       JOIN pg_class k ON k.oid = l.relation
                       JOIN pg_namespace n ON n.oid = k.relnamespace
                       WHERE l.pid = pg_backend_pid()
                         AND l.locktype = 'relation'
                         AND n.nspname = c.chunk_schema
                         AND k.relname = c.chunk_name
                   ) AS is_locked
            FROM timescaledb_information.chunks c
            WHERE c.hypertable_schema = current_schema()
              AND c.hypertable_name = $1
        )
        SELECT COUNT(*)::bigint AS total,
               COUNT(*) FILTER (WHERE is_locked)::bigint AS locked,
               COUNT(*) FILTER (
                   WHERE is_locked AND (range_end <= $2 OR range_start > $3)
               )::bigint AS outside
        FROM chunks
        "#,
        [hypertable.into(), from.into(), to.into()],
    ))
    .one(session)
    .await;
    // Roll back before looking at the outcome, so a failed read does not
    // leave the session inside the transaction.
    session.execute_unprepared("ROLLBACK").await?;
    let locks = locks?
        .ok_or_else(|| DbErr::RecordNotFound("the chunk lock count returned no row".to_string()))?;
    Ok((output, locks))
}
