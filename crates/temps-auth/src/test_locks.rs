// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Test-only helpers for ordering two transactions on a row lock.
//!
//! A race test holds a lock in one transaction, starts the operation under
//! test, and commits once that operation is waiting. A fixed sleep only hopes
//! it is waiting by then; these ask PostgreSQL.

use std::time::Duration;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

/// How long an operation may take to reach the lock on a loaded machine.
pub(crate) const REACHES_LOCK_WITHIN: Duration = Duration::from_secs(15);

/// The server process behind `holder`, a transaction holding a lock.
pub(crate) async fn backend_pid<C: ConnectionTrait>(holder: &C) -> i32 {
    holder
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid",
        ))
        .await
        .expect("read the holder's backend pid")
        .expect("pg_backend_pid returns a row")
        .try_get("", "pid")
        .expect("pid is an integer")
}

/// Return once a query is blocked by the transaction on server process
/// `holder`; panic if none is within `within`. Only a query that `holder`
/// itself blocks counts, so another test's wait on the same server cannot
/// satisfy it.
pub(crate) async fn wait_until_blocked_by(db: &DatabaseConnection, holder: i32, within: Duration) {
    let blocked = tokio::time::timeout(within, async {
        loop {
            let waiting: i64 = db
                .query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "SELECT count(*) AS waiting FROM pg_stat_activity \
                     WHERE $1 = ANY(pg_blocking_pids(pid))",
                    [holder.into()],
                ))
                .await
                .expect("read the blocked queries")
                .expect("count returns a row")
                .try_get("", "waiting")
                .expect("waiting is an integer");
            if waiting > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        blocked.is_ok(),
        "no query was blocked by server process {holder} within {within:?}: \
         the operation under test never waited on its lock"
    );
}
