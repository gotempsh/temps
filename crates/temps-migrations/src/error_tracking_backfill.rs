// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Error-tracking data upgrades that run after `Migrator::up` commits, in
//! short committed batches, instead of inside a migration's transaction
//! where `ALTER TABLE` would hold its exclusive lock on the table for the
//! whole rewrite and stop every other server from reading or writing errors.
//!
//! Each upgrade is marked pending by a one-row table its migration creates
//! (`m20261209_000001_error_group_short_ids`,
//! `m20261209_000003_error_release_order`) and dropped once the work is
//! done, so every later boot checks one catalog entry and returns. An
//! interrupted run resumes where its last committed batch stopped.
//!
//! Several servers may boot against one database at once. Every batch takes
//! a transaction-scoped advisory lock for its upgrade before it reads the
//! marker, and the marker is dropped only in a batch holding that lock, so
//! no batch reads a marker another server is dropping. A server that finds
//! the lock taken leaves the rest of the upgrade to the server holding it
//! rather than waiting on it.

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, Statement,
    TransactionTrait,
};
use tracing::warn;

/// Groups numbered per committed batch.
const SHORT_ID_BATCH: i64 = 2_000;
/// Releases rewritten per committed batch.
const RELEASE_BATCH: i32 = 1_000;

/// Advisory lock keys, one per upgrade (`hashtext` of a fixed name, so two
/// binaries agree on them).
const SHORT_ID_LOCK: &str = "temps:error-group-short-id-backfill";
const RELEASE_ORDER_LOCK: &str = "temps:error-release-order-backfill";

/// The temporary index the short ID backfill reads unnumbered groups through,
/// in the order it numbers them.
pub const UNNUMBERED_GROUPS_INDEX: &str = "idx_error_groups_unnumbered";

/// What one committed batch found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum Batch {
    /// It did some of the work; run another.
    Progressed,
    /// Nothing was left; the marker is gone.
    Finished,
    /// Another server holds this upgrade's lock and carries on with it.
    Busy,
}

/// Finish every pending error-tracking backfill.
pub async fn backfill_error_tracking(db: &DatabaseConnection) -> Result<(), DbErr> {
    backfill_error_group_short_ids(db).await?;
    backfill_error_release_order(db).await
}

async fn table_exists(db: &DatabaseConnection, table: &str) -> Result<bool, DbErr> {
    let row = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT to_regclass(quote_ident(current_schema()) || '.' || $1) IS NOT NULL AS present",
            [table.into()],
        ))
        .await?
        .ok_or_else(|| DbErr::Custom(format!("Cannot check whether table {table} exists")))?;
    row.try_get("", "present")
}

/// Begin a batch holding `lock`, or `None` when another server holds it.
async fn begin_batch(
    db: &DatabaseConnection,
    lock: &str,
) -> Result<Option<DatabaseTransaction>, DbErr> {
    let tx = db.begin().await?;
    tx.execute_unprepared("SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='60s'")
        .await?;
    let locked: bool = tx
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_try_advisory_xact_lock(hashtext($1)) AS locked",
            [lock.into()],
        ))
        .await?
        .ok_or_else(|| DbErr::Custom(format!("Taking the advisory lock {lock} returned no row")))?
        .try_get("", "locked")?;
    if !locked {
        tx.rollback().await?;
        return Ok(None);
    }
    Ok(Some(tx))
}

/// Whether `table` exists, read inside a batch holding its upgrade's lock.
async fn marker_present(tx: &DatabaseTransaction, table: &str) -> Result<bool, DbErr> {
    let row = tx
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT to_regclass(quote_ident(current_schema()) || '.' || $1) IS NOT NULL AS present",
            [table.into()],
        ))
        .await?
        .ok_or_else(|| DbErr::Custom(format!("Cannot check whether table {table} exists")))?;
    row.try_get("", "present")
}

/// Number the error groups that have no short ID yet, per project, in
/// `first_seen` order after the project's highest number.
pub async fn backfill_error_group_short_ids(db: &DatabaseConnection) -> Result<(), DbErr> {
    if !table_exists(db, "error_group_short_id_backfill").await? {
        return Ok(());
    }
    index_unnumbered_error_groups(db).await;
    let mut last = short_id_batch(db).await?;
    while last == Batch::Progressed {
        last = short_id_batch(db).await?;
    }
    if last == Batch::Finished {
        // Empty by now, and dropped without blocking writes. Best effort: a
        // leftover partial index over no rows costs nothing.
        let statement = format!("DROP INDEX CONCURRENTLY IF EXISTS {UNNUMBERED_GROUPS_INDEX}");
        if let Err(error) = db.execute_unprepared(&statement).await {
            warn!(
                index = UNNUMBERED_GROUPS_INDEX,
                %error,
                "Could not drop the index used to number existing error groups"
            );
        }
    }
    Ok(())
}

/// Build [`UNNUMBERED_GROUPS_INDEX`] without blocking writes, so each batch
/// reads its next groups in order instead of scanning and sorting every
/// remaining group of the project. Best effort: without it the backfill is
/// slower, not wrong, so a failed build (another server building it at the
/// same moment, a lock timeout) is logged and the backfill goes on.
#[doc(hidden)]
pub async fn index_unnumbered_error_groups(db: &DatabaseConnection) {
    let statement = format!(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS {UNNUMBERED_GROUPS_INDEX} \
         ON error_groups (project_id, first_seen, id) WHERE short_id_number IS NULL"
    );
    if let Err(error) = db.execute_unprepared(&statement).await {
        warn!(
            index = UNNUMBERED_GROUPS_INDEX,
            %error,
            "Could not build the index for numbering existing error groups; numbering them without it"
        );
    }
}

/// Number up to [`SHORT_ID_BATCH`] unnumbered groups of one project in one
/// committed transaction. When none is left it drops the marker.
#[doc(hidden)]
pub async fn short_id_batch(db: &DatabaseConnection) -> Result<Batch, DbErr> {
    let Some(tx) = begin_batch(db, SHORT_ID_LOCK).await? else {
        return Ok(Batch::Busy);
    };
    if !marker_present(&tx, "error_group_short_id_backfill").await? {
        tx.commit().await?;
        return Ok(Batch::Finished);
    }
    let next = tx
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT project_id FROM error_groups WHERE short_id_number IS NULL LIMIT 1",
        ))
        .await?;
    let Some(next) = next else {
        tx.execute_unprepared("DROP TABLE error_group_short_id_backfill")
            .await?;
        tx.commit().await?;
        return Ok(Batch::Finished);
    };
    let project_id: i32 = next.try_get("", "project_id")?;
    // Lock the project's counter row, the row the insert trigger increments,
    // so a group created during this batch waits for it and then takes the
    // next number after the ones handed out here. Every number comes from
    // this counter, so it is never below the project's highest number.
    let base: i32 = tx
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO error_group_short_id_counters (project_id, last_number) VALUES ($1, 0) \
             ON CONFLICT (project_id) DO UPDATE \
                 SET last_number = error_group_short_id_counters.last_number \
             RETURNING last_number",
            [project_id.into()],
        ))
        .await?
        .ok_or_else(|| {
            DbErr::Custom(format!(
                "Locking the short ID counter of project {project_id} returned no row"
            ))
        })?
        .try_get("", "last_number")?;
    let numbered = tx
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "UPDATE error_groups g SET short_id_number = $2 + numbered.n \
             FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY first_seen, id) AS n \
                   FROM (SELECT id, first_seen FROM error_groups \
                         WHERE project_id = $1 AND short_id_number IS NULL \
                         ORDER BY first_seen, id LIMIT $3) batch) numbered \
             WHERE g.id = numbered.id",
            [project_id.into(), base.into(), SHORT_ID_BATCH.into()],
        ))
        .await?
        .rows_affected();
    let last = i64::try_from(numbered)
        .ok()
        .and_then(|numbered| i32::try_from(i64::from(base) + numbered).ok())
        .ok_or_else(|| {
            DbErr::Custom(format!(
                "Short IDs of project {project_id} would pass the largest number after {base}"
            ))
        })?;
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_group_short_id_counters SET last_number = $2 WHERE project_id = $1",
        [project_id.into(), last.into()],
    ))
    .await?;
    tx.commit().await?;
    Ok(Batch::Progressed)
}

/// Fill the ordering columns of the releases that existed when the
/// release-order migration ran, and give a release first seen before the
/// first deployment of its commit that deployment's time and id.
pub async fn backfill_error_release_order(db: &DatabaseConnection) -> Result<(), DbErr> {
    if !table_exists(db, "error_release_order_backfill").await? {
        return Ok(());
    }
    while release_order_batch(db).await? == Batch::Progressed {}
    Ok(())
}

/// Rewrite up to [`RELEASE_BATCH`] releases past the cursor in one committed
/// transaction. When none is left it drops the cursor table.
#[doc(hidden)]
pub async fn release_order_batch(db: &DatabaseConnection) -> Result<Batch, DbErr> {
    let Some(tx) = begin_batch(db, RELEASE_ORDER_LOCK).await? else {
        return Ok(Batch::Busy);
    };
    if !marker_present(&tx, "error_release_order_backfill").await? {
        tx.commit().await?;
        return Ok(Batch::Finished);
    }
    let Some(cursor) = tx
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT cursor_id, last_id FROM error_release_order_backfill WHERE singleton",
        ))
        .await?
    else {
        tx.execute_unprepared("DROP TABLE error_release_order_backfill")
            .await?;
        tx.commit().await?;
        return Ok(Batch::Finished);
    };
    let from: i32 = cursor.try_get("", "cursor_id")?;
    let last: i32 = cursor.try_get("", "last_id")?;
    let upto: Option<i32> = tx
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT MAX(id) AS upto FROM (SELECT id FROM error_releases \
             WHERE id > $1 AND id <= $2 ORDER BY id LIMIT $3) batch",
            [from.into(), last.into(), RELEASE_BATCH.into()],
        ))
        .await?
        .map(|row| row.try_get("", "upto"))
        .transpose()?
        .flatten();
    let Some(upto) = upto else {
        tx.execute_unprepared("DROP TABLE error_release_order_backfill")
            .await?;
        tx.commit().await?;
        return Ok(Batch::Finished);
    };
    // The deployment time first, while the row is not marked yet: once the
    // trigger below marks it as ordered by its deployment, nothing adopts
    // the deployment's time any more.
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_releases f SET (released_at, deployment_id) = ( \
             SELECT d.created_at, d.id FROM deployments d \
             WHERE d.project_id = f.project_id AND d.commit_sha = f.version \
             ORDER BY d.created_at, d.id LIMIT 1) \
         WHERE f.id > $1 AND f.id <= $2 AND NOT f.ordered_by_deployment \
           AND EXISTS (SELECT 1 FROM deployments d \
                       WHERE d.project_id = f.project_id AND d.commit_sha = f.version)",
        [from.into(), upto.into()],
    ))
    .await?;
    // Rewriting `version` runs the trigger that fills the ordering columns.
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_releases SET version = version WHERE id > $1 AND id <= $2",
        [from.into(), upto.into()],
    ))
    .await?;
    tx.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE error_release_order_backfill SET cursor_id = $1 WHERE singleton",
        [upto.into()],
    ))
    .await?;
    tx.commit().await?;
    Ok(Batch::Progressed)
}
