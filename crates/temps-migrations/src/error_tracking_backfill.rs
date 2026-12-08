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

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, Statement,
    TransactionTrait,
};

/// Groups numbered per committed batch.
const SHORT_ID_BATCH: i64 = 2_000;
/// Releases rewritten per committed batch.
const RELEASE_BATCH: i32 = 1_000;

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

async fn begin_batch(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    let tx = db.begin().await?;
    tx.execute_unprepared("SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='60s'")
        .await?;
    Ok(tx)
}

/// Number the error groups that have no short ID yet, per project, in
/// `first_seen` order after the project's highest number.
pub async fn backfill_error_group_short_ids(db: &DatabaseConnection) -> Result<(), DbErr> {
    if !table_exists(db, "error_group_short_id_backfill").await? {
        return Ok(());
    }
    loop {
        let next = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT project_id FROM error_groups WHERE short_id_number IS NULL LIMIT 1",
            ))
            .await?;
        let Some(next) = next else { break };
        let project_id: i32 = next.try_get("", "project_id")?;
        while short_id_batch(db, project_id).await? > 0 {}
    }
    db.execute_unprepared("DROP TABLE IF EXISTS error_group_short_id_backfill")
        .await?;
    Ok(())
}

/// Number up to [`SHORT_ID_BATCH`] of a project's unnumbered groups in one
/// committed transaction. Returns how many it numbered.
pub(crate) async fn short_id_batch(db: &DatabaseConnection, project_id: i32) -> Result<u64, DbErr> {
    let tx = begin_batch(db).await?;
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
    if numbered > 0 {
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
    }
    tx.commit().await?;
    Ok(numbered)
}

/// Fill the ordering columns of the releases that existed when the
/// release-order migration ran, and give a release first seen before the
/// first deployment of its commit that deployment's time and id.
pub async fn backfill_error_release_order(db: &DatabaseConnection) -> Result<(), DbErr> {
    if !table_exists(db, "error_release_order_backfill").await? {
        return Ok(());
    }
    while release_order_batch(db).await? {}
    db.execute_unprepared("DROP TABLE IF EXISTS error_release_order_backfill")
        .await?;
    Ok(())
}

/// Rewrite up to [`RELEASE_BATCH`] releases past the cursor in one committed
/// transaction. Returns whether any were left to rewrite.
pub(crate) async fn release_order_batch(db: &DatabaseConnection) -> Result<bool, DbErr> {
    let tx = begin_batch(db).await?;
    let Some(cursor) = tx
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT cursor_id, last_id FROM error_release_order_backfill WHERE singleton FOR UPDATE",
        ))
        .await?
    else {
        tx.commit().await?;
        return Ok(false);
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
        tx.execute_unprepared("DELETE FROM error_release_order_backfill WHERE singleton")
            .await?;
        tx.commit().await?;
        return Ok(false);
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
    Ok(true)
}
