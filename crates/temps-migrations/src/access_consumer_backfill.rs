// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Fill `access_consumer_id` on the sessions and grants that existed before
//! `m20261221_000002_access_data_model_references`, in committed batches.
//!
//! Rows written since the migration get the reference from the service code
//! or, for the previous binary, from a trigger, so only older rows are left.
//! Each batch takes the next rows still missing the reference, by primary key,
//! and fills them by primary key (`id = ANY(..)`, an index lookup per row
//! rather than a join that can scan the table); it commits on its own, so a batch holds row locks on at
//! most `BATCH_SIZE` rows for one short transaction, and an interrupted run
//! loses at most one batch of work. The rows left are found through partial
//! indexes that hold only them (`access_sessions_consumer_unfilled` and
//! `access_grants_consumer_unfilled`, built by the post-migration
//! maintenance), so a run after the backfill finished reads one empty index
//! per table and stops.
//!
//! It starts only once the foundation copy is complete (its cursor row is
//! gone), since that copy creates the consumer rows the references point at;
//! until then a run does nothing and reports `foundation_pending`.
//!
//! Until a row is filled, readers derive its consumer from `sandbox_id`, so
//! nothing waits for this to finish.

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};

/// Rows per committed batch.
const BATCH_SIZE: i64 = 5_000;

/// What one run did, for the caller's log line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccessConsumerBackfillSummary {
    /// Batches committed by this run.
    pub batches: u64,
    /// Sessions given their consumer reference by this run.
    pub sessions: i64,
    /// Grants given their consumer reference by this run.
    pub grants: i64,
    /// The run stopped early because its caller asked it to, between batches.
    pub stopped: bool,
    /// The run did nothing because the foundation copy is still under way:
    /// the consumers the references point at may not all exist yet.
    pub foundation_pending: bool,
}

/// The two tables, each with the statement that fills one batch after a key.
const TABLES: [(&str, &str); 2] = [
    (
        "access_sessions",
        r#"
WITH batch AS MATERIALIZED (
 SELECT id FROM access_sessions
 WHERE ($1::text IS NULL OR id > $1) AND access_consumer_id IS NULL AND sandbox_id IS NOT NULL
 ORDER BY id LIMIT $2
), filled AS (
 UPDATE access_sessions s SET access_consumer_id = 'consumer_sandbox_' || s.sandbox_id
 WHERE s.id = ANY (ARRAY(SELECT id FROM batch))
   AND s.access_consumer_id IS NULL AND s.sandbox_id IS NOT NULL
 RETURNING 1
)
SELECT (SELECT max(id) FROM batch) AS last_id, (SELECT count(*) FROM filled) AS filled
"#,
    ),
    (
        "access_grants",
        r#"
WITH batch AS MATERIALIZED (
 SELECT id FROM access_grants
 WHERE ($1::text IS NULL OR id > $1) AND access_consumer_id IS NULL AND sandbox_id IS NOT NULL
 ORDER BY id LIMIT $2
), filled AS (
 UPDATE access_grants g SET access_consumer_id = 'consumer_sandbox_' || g.sandbox_id
 WHERE g.id = ANY (ARRAY(SELECT id FROM batch))
   AND g.access_consumer_id IS NULL AND g.sandbox_id IS NOT NULL
 RETURNING 1
)
SELECT (SELECT max(id) FROM batch) AS last_id, (SELECT count(*) FROM filled) AS filled
"#,
    ),
];

/// Fill the consumer reference of every older session and grant. Returns once
/// both tables have been walked; safe to run on every startup.
pub async fn backfill_access_consumer_references(
    db: &DatabaseConnection,
) -> Result<AccessConsumerBackfillSummary, DbErr> {
    backfill_in_batches(db, BATCH_SIZE, &|| false).await
}

/// Like [`backfill_access_consumer_references`], but checks `stop` before
/// each batch and returns early, with `stopped` set, once it says so. A batch
/// already started always commits or rolls back first, so a caller that
/// waits for this to return knows no write of it is still in flight.
pub async fn backfill_access_consumer_references_until(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<AccessConsumerBackfillSummary, DbErr> {
    backfill_in_batches(db, BATCH_SIZE, stop).await
}

pub(crate) async fn backfill_in_batches(
    db: &DatabaseConnection,
    batch_size: i64,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<AccessConsumerBackfillSummary, DbErr> {
    let mut summary = AccessConsumerBackfillSummary::default();
    if !references_present(db).await? {
        return Ok(summary);
    }
    // A sandbox's consumer row is created by the foundation copy, so filling
    // a reference to one not copied yet would break its foreign key.
    if crate::access_foundation_copy_pending(db).await? {
        summary.foundation_pending = true;
        return Ok(summary);
    }
    for (table, sql) in TABLES {
        // None until a batch has run: '' is a valid key, so no string can
        // stand for "before every key".
        let mut after: Option<String> = None;
        loop {
            if stop() {
                summary.stopped = true;
                return Ok(summary);
            }
            let tx = db.begin().await?;
            tx.execute_unprepared("SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='60s'")
                .await?;
            let row = tx
                .query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    sql,
                    [after.clone().into(), batch_size.into()],
                ))
                .await?
                .ok_or_else(|| {
                    DbErr::Custom(format!(
                        "Filling access consumer references in {table} after id {after:?} returned no row"
                    ))
                })?;
            let last: Option<String> = row.try_get("", "last_id")?;
            let filled: i64 = row.try_get("", "filled")?;
            tx.commit().await?;
            let Some(last) = last else { break };
            summary.batches += 1;
            match table {
                "access_sessions" => summary.sessions += filled,
                _ => summary.grants += filled,
            }
            after = Some(last);
        }
    }
    Ok(summary)
}

/// Older schemas (and a downgraded one) have no reference column.
pub(crate) async fn references_present(db: &DatabaseConnection) -> Result<bool, DbErr> {
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT count(*) = 2 AS present FROM information_schema.columns \
             WHERE table_schema = current_schema() AND column_name = 'access_consumer_id' \
               AND table_name IN ('access_sessions', 'access_grants')",
        ))
        .await?
        .ok_or_else(|| {
            DbErr::Custom("Cannot check for the access consumer reference columns".into())
        })?;
    row.try_get::<bool>("", "present")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each batch reaches the rows it fills through the primary key, never
    /// through a scan of the whole table: a join against the batch let the
    /// planner hash-join a sequential scan of every row, once per batch.
    #[tokio::test]
    async fn a_batch_fills_its_rows_by_key_without_scanning_the_table() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping access consumer batch plans: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            r#"INSERT INTO users(id,name,email) VALUES(9961,'Fixture','consumer-plan@example.com');
               INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at)
                VALUES(9961,'Fixture','repo','owner','/','main','nodejs','consumer-plan',now(),now());
               INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend)
                VALUES(9961,'sbx_consumer_plan','Plan',9961,9961,'running','docker');
               INSERT INTO access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version)
                VALUES('svc_consumer_plan',9961,'Plan','{"v":1}',600,true,'encrypted-fixture',1);
               INSERT INTO access_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,expires_at)
                SELECT 'grant_plan_' || lpad(n::text, 6, '0'),9961,'svc_consumer_plan',9961,1,'{"v":1}',9961,now()+interval '1 hour'
                FROM generate_series(1, 50000) AS n;
               UPDATE access_grants SET access_consumer_id = NULL;
               ANALYZE access_grants;"#,
        )
        .await
        .unwrap();
        let (_, sql) = TABLES[1];
        let plan = db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("EXPLAIN {sql}"),
                [Option::<String>::None.into(), BATCH_SIZE.into()],
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !plan.contains("Seq Scan on access_grants g"),
            "the rows a batch fills are found by key:\n{plan}"
        );
        drop(db);
        test.cleanup().await;
    }
}
