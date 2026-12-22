// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Copy the access data that predates
//! `m20261221_000001_access_data_model_foundation` into its tables, in
//! committed, resumable batches.
//!
//! The migration creates the tables and the triggers that record every write
//! made since, and leaves a cursor in `access_foundation_backfill`. This walks
//! the four source tables in turn, by primary key: sandboxes (their
//! consumers), access services (their current revision and the older ones
//! their grants recorded), bundles (likewise, from their sessions) and vaults
//! (their members). Each batch takes the next parent rows, copies what they
//! hold, moves the cursor and commits, so an interrupted run loses at most
//! one batch and resumes where it stopped. Once the last table is walked the
//! cursor row is deleted, and every later run is a single read.
//!
//! Every insert skips a row that is already there, so a batch the triggers
//! got to first, or one run twice, changes nothing. A batch takes its parent
//! rows `NOWAIT` (sandboxes in `KEY SHARE` mode, so only a deletion stops it;
//! the others in `SHARE` mode, so it reads each row as it now is and no edit
//! lands between the read and the commit). A batch that meets a write in
//! progress fails at once and is retried by its caller: it never waits for a
//! writer while holding rows, so it cannot deadlock with one, and a writer
//! waits for at most one batch.
//!
//! The older revisions are found with one pass over the batch's grants or
//! sessions ([`service_sources_among`], [`bundle_sources_among`]), never a
//! lookup per revision. Grants and sessions deleted since the upgrade are
//! kept for the backfill and read with the current ones, so a deletion does
//! not change what it recovers; it empties them when it finishes.

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};

use crate::migration::m20261221_000001_access_data_model_foundation::{
    bundle_sources_among, service_sources_among, GRANTS_SINCE_UPGRADE, SESSIONS_SINCE_UPGRADE,
};

/// Parent rows per committed batch.
const BATCH_SIZE: i64 = 1_000;

/// What one run did, for the caller's log line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccessFoundationBackfillSummary {
    /// Batches committed by this run.
    pub batches: u64,
    /// Rows written by this run, across the five tables.
    pub rows: i64,
    /// Whether everything that predates the migration has been copied.
    pub complete: bool,
    /// The run stopped early because its caller asked it to, between batches.
    pub stopped: bool,
}

/// The walk, in order: each phase, the next one, and its batch statement.
/// A statement takes the last key copied (NULL at the start) and the batch
/// size, and returns the last key of its batch (none once the table is
/// walked) and the rows it wrote.
fn phases() -> [(&'static str, Option<&'static str>, String); 4] {
    [
        (
            "consumers",
            Some("services"),
            r#"
WITH batch AS MATERIALIZED (
 SELECT id, created_at FROM sandboxes
 WHERE ($1::text IS NULL OR id > $1::integer) ORDER BY id LIMIT $2
 FOR KEY SHARE NOWAIT
), consumers AS (
 INSERT INTO access_consumers(id, kind, sandbox_id, created_at)
 SELECT 'consumer_sandbox_' || id, 'sandbox', id, created_at FROM batch
 ON CONFLICT DO NOTHING RETURNING 1
)
SELECT (SELECT max(id)::text FROM batch) AS last_key, (SELECT count(*) FROM consumers) AS written
"#
            .to_string(),
        ),
        (
            "services",
            Some("bundles"),
            format!(
                r#"
WITH batch AS MATERIALIZED (
 SELECT id, version, policy, max_ttl_seconds, updated_at FROM sandbox_access_services
 WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2
 FOR SHARE NOWAIT
), current_revisions AS (
 INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recorded_at)
 SELECT id, version, policy, max_ttl_seconds, updated_at FROM batch
 ON CONFLICT DO NOTHING RETURNING 1
), recovered_revisions AS (
 INSERT INTO access_service_revisions(service_id, revision, policy, max_ttl_seconds, recovered, recorded_at)
 SELECT service_id, service_version, policy_snapshot, NULL, true, created_at
 FROM ({sources}) source
 ON CONFLICT DO NOTHING RETURNING 1
)
SELECT (SELECT max(id) FROM batch) AS last_key,
       (SELECT count(*) FROM current_revisions) + (SELECT count(*) FROM recovered_revisions) AS written
"#,
                sources = service_sources_among("batch", GRANTS_SINCE_UPGRADE)
            ),
        ),
        (
            "bundles",
            Some("vaults"),
            format!(
                r#"
WITH batch AS MATERIALIZED (
 SELECT id, version, vault_id, name, ttl_seconds, service_ids, updated_at FROM access_bundles
 WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2
 FOR SHARE NOWAIT
), current_revisions AS (
 INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recorded_at)
 SELECT id, version, vault_id, name, ttl_seconds, updated_at FROM batch
 ON CONFLICT DO NOTHING RETURNING bundle_id
), current_services AS (
 INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
 SELECT b.id, b.version, service_id
 FROM batch b JOIN current_revisions c ON c.bundle_id = b.id,
      unnest(ARRAY(SELECT m FROM unnest(b.service_ids) AS m WHERE m IS NOT NULL)) AS service_id
 ON CONFLICT DO NOTHING RETURNING 1
), sources AS MATERIALIZED (
 {sources}
), recovered_revisions AS (
 INSERT INTO access_bundle_revisions(bundle_id, revision, vault_id, name, ttl_seconds, recovered, services_known, recorded_at)
 SELECT bundle_id, bundle_version, vault_id, bundle_name, NULL, true, services_known, created_at
 FROM sources
 ON CONFLICT DO NOTHING RETURNING bundle_id, revision
), recovered_services AS (
 INSERT INTO access_bundle_revision_services(bundle_id, revision, service_id)
 SELECT DISTINCT r.bundle_id, r.revision, g.service_id
 FROM recovered_revisions r
 JOIN sources s ON s.bundle_id = r.bundle_id AND s.bundle_version = r.revision
 CROSS JOIN LATERAL (
  SELECT service_id FROM sandbox_service_grants WHERE id = ANY (s.grant_ids)
  UNION ALL SELECT service_id FROM access_foundation_deleted_grants WHERE id = ANY (s.grant_ids)
 ) g
 WHERE s.services_known
 ON CONFLICT DO NOTHING RETURNING 1
)
SELECT (SELECT max(id) FROM batch) AS last_key,
       (SELECT count(*) FROM current_revisions) + (SELECT count(*) FROM current_services)
       + (SELECT count(*) FROM recovered_revisions) + (SELECT count(*) FROM recovered_services) AS written
"#,
                sources = bundle_sources_among(
                    "batch",
                    SESSIONS_SINCE_UPGRADE,
                    &["sandbox_service_grants", "access_foundation_deleted_grants"]
                )
            ),
        ),
        (
            "vaults",
            None,
            r#"
WITH batch AS MATERIALIZED (
 SELECT id, service_ids FROM access_vaults
 WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2
 FOR SHARE NOWAIT
), members AS (
 INSERT INTO access_vault_services(vault_id, service_id)
 SELECT b.id, service_id FROM batch b, unnest(ARRAY(SELECT m FROM unnest(b.service_ids) AS m WHERE m IS NOT NULL)) AS service_id
 ON CONFLICT DO NOTHING RETURNING 1
)
SELECT (SELECT max(id) FROM batch) AS last_key, (SELECT count(*) FROM members) AS written
"#
            .to_string(),
        ),
    ]
}

/// Copy everything that predates the foundation migration, resuming a
/// previous run. Returns once it is all copied; a no-op when already
/// complete or when the schema has no foundation tables.
pub async fn backfill_access_foundation(
    db: &DatabaseConnection,
) -> Result<AccessFoundationBackfillSummary, DbErr> {
    backfill_in_batches(db, BATCH_SIZE, &|| false).await
}

/// Like [`backfill_access_foundation`], but checks `stop` before each batch
/// and returns early, with `stopped` set, once it says so. A batch already
/// started always commits or rolls back first, so a caller that waits for
/// this to return knows no write of it is still in flight.
pub async fn backfill_access_foundation_until(
    db: &DatabaseConnection,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<AccessFoundationBackfillSummary, DbErr> {
    backfill_in_batches(db, BATCH_SIZE, stop).await
}

pub(crate) async fn backfill_in_batches(
    db: &DatabaseConnection,
    batch_size: i64,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> Result<AccessFoundationBackfillSummary, DbErr> {
    let mut summary = AccessFoundationBackfillSummary::default();
    if !cursor_table_present(db).await? {
        summary.complete = true;
        return Ok(summary);
    }
    let phases = phases();
    loop {
        if stop() {
            summary.stopped = true;
            return Ok(summary);
        }
        let tx = db.begin().await?;
        tx.execute_unprepared("SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='60s'")
            .await?;
        let cursor = tx
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT phase, after_key FROM access_foundation_backfill WHERE singleton FOR UPDATE",
            ))
            .await?;
        let Some(cursor) = cursor else {
            // A deletion that read the cursor just before the last batch
            // removed it may have kept rows after that batch emptied them.
            tx.execute_unprepared(
                "DELETE FROM access_foundation_deleted_grants;
                 DELETE FROM access_foundation_deleted_sessions",
            )
            .await?;
            tx.commit().await?;
            summary.complete = true;
            return Ok(summary);
        };
        let phase: String = cursor.try_get("", "phase")?;
        // None until the phase has copied a batch: a key can be '' or -1.
        let after: Option<String> = cursor.try_get("", "after_key")?;
        let Some((_, next, sql)) = phases.iter().find(|(name, _, _)| *name == phase) else {
            return Err(DbErr::Custom(format!(
                "The access data model backfill cursor is in unknown phase {phase:?}"
            )));
        };
        let row = tx
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                [after.clone().into(), batch_size.into()],
            ))
            .await?
            .ok_or_else(|| {
                DbErr::Custom(format!(
                    "The access data model backfill batch of {phase} after key {after:?} returned no row"
                ))
            })?;
        let last: Option<String> = row.try_get("", "last_key")?;
        let written: i64 = row.try_get("", "written")?;
        let finished = last.is_none() && next.is_none();
        match (&last, next) {
            (Some(key), _) => {
                tx.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "UPDATE access_foundation_backfill SET after_key = $1 WHERE singleton",
                    [key.clone().into()],
                ))
                .await?;
            }
            (None, Some(next)) => {
                tx.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "UPDATE access_foundation_backfill SET phase = $1, after_key = NULL WHERE singleton",
                    [(*next).into()],
                ))
                .await?;
            }
            (None, None) => {
                tx.execute_unprepared(
                    "DELETE FROM access_foundation_backfill WHERE singleton;
                     DELETE FROM access_foundation_deleted_grants;
                     DELETE FROM access_foundation_deleted_sessions",
                )
                .await?;
            }
        }
        tx.commit().await?;
        if last.is_some() {
            summary.batches += 1;
            summary.rows += written;
        }
        if finished {
            summary.complete = true;
            return Ok(summary);
        }
    }
}

/// Whether the copy of what predates the foundation migration is still under
/// way: its cursor row exists. False once complete, and on a schema without
/// the foundation tables. Anything that relies on the copied rows (phase 2's
/// consumer references and their validation) waits until this is false.
pub async fn access_foundation_copy_pending(db: &DatabaseConnection) -> Result<bool, DbErr> {
    if !cursor_table_present(db).await? {
        return Ok(false);
    }
    bounded_flag(
        db,
        "SELECT EXISTS (SELECT 1 FROM access_foundation_backfill) AS flag",
        "read the access data model backfill cursor",
    )
    .await
}

/// Older schemas (and a downgraded one) have no foundation tables.
async fn cursor_table_present(db: &DatabaseConnection) -> Result<bool, DbErr> {
    bounded_flag(
        db,
        "SELECT to_regclass(quote_ident(current_schema()) || '.access_foundation_backfill') IS NOT NULL AS flag",
        "check for the access data model backfill cursor table",
    )
    .await
}

/// One boolean read (`flag`) outside a batch, bounded by the same lock and
/// statement timeouts as a batch: a caller that stops between batches waits
/// for this read too, so it must not wait on a table another session holds,
/// such as one a migration or downgrade has locked.
pub(crate) async fn bounded_flag(
    db: &DatabaseConnection,
    sql: &str,
    operation: &str,
) -> Result<bool, DbErr> {
    let tx = db.begin().await?;
    tx.execute_unprepared("SET LOCAL lock_timeout='5s'; SET LOCAL statement_timeout='60s'")
        .await?;
    let flag = tx
        .query_one(Statement::from_string(DatabaseBackend::Postgres, sql))
        .await?
        .ok_or_else(|| DbErr::Custom(format!("Cannot {operation}: the read returned no row")))?
        .try_get::<bool>("", "flag")?;
    tx.commit().await?;
    Ok(flag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::m20261221_000001_access_data_model_foundation::Migration;
    use sea_orm_migration::{MigrationTrait, SchemaManager};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Seven sandboxes; eleven services at versions 1 to 4, with two grants
    /// (different snapshots, different dates) of every older version; nine
    /// bundles at versions 1 to 3 with three sessions of every older version,
    /// some naming grants that are gone (every session of bundle 3 does);
    /// five vaults.
    const FIXTURE: &str = r#"
INSERT INTO users(id,name,email) VALUES(9951,'Fixture','access-backfill-fixture@example.com');
INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at)
 VALUES(9951,'Fixture','repo','owner','/','main','nodejs','access-backfill-fixture',now(),now());
INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend,created_at)
 SELECT 9950 + n, 'sbx_backfill_' || n, 'S' || n, 9951, 9951, 'running', 'docker',
        timestamptz '2026-01-01' + n * interval '1 hour'
 FROM generate_series(1, 7) n;
INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version,updated_at)
 SELECT 'svc_f_' || lpad(n::text, 2, '0'), 9951, 'F' || n, jsonb_build_object('v', 1 + n % 4), 60 * n,
        true, 'encrypted-fixture', 1 + n % 4, timestamptz '2026-01-01' + n * interval '1 minute'
 FROM generate_series(1, 11) n;
INSERT INTO sandbox_service_grants(id,project_id,service_id,sandbox_id,service_version,policy_snapshot,created_by,created_at,expires_at)
 SELECT 'grant_f_' || n || '_' || v || '_' || k, 9951, 'svc_f_' || lpad(n::text, 2, '0'),
        9951 + (n + v + k) % 7, v, jsonb_build_object('v', v, 'k', k), 9951,
        timestamptz '2026-01-02' + (n * 10 + v * 3 + k) * interval '1 minute',
        timestamptz '2026-01-02' + (n * 10 + v * 3 + k) * interval '1 minute' + interval '1 hour'
 FROM generate_series(1, 11) n, generate_series(1, 3) v, generate_series(1, 2) k
 WHERE v < 1 + n % 4;
INSERT INTO access_vaults(id,project_id,name,service_ids)
 SELECT 'vault_f_' || n, 9951, 'V' || n,
        ARRAY(SELECT 'svc_f_' || lpad(m::text, 2, '0') FROM generate_series(1, 11) m WHERE m % 5 = n % 5)
 FROM generate_series(1, 5) n;
INSERT INTO access_bundles(id,project_id,vault_id,name,service_ids,ttl_seconds,version,updated_at)
 SELECT 'bundle_f_' || n, 9951, 'vault_f_' || (1 + n % 5), 'B' || n,
        ARRAY['svc_f_' || lpad((1 + n % 11)::text, 2, '0'), 'svc_f_' || lpad((1 + (n + 3) % 11)::text, 2, '0')],
        60 * n, 1 + n % 3, timestamptz '2026-01-01' + n * interval '1 second'
 FROM generate_series(1, 9) n;
INSERT INTO access_sessions(id,project_id,vault_id,bundle_id,bundle_name,bundle_version,consumer_kind,consumer_id,sandbox_id,created_by,consent,grant_ids,created_at,expires_at)
 SELECT 'session_f_' || n || '_' || v || '_' || k, 9951, 'vault_f_' || (1 + n % 5), 'bundle_f_' || n,
        'B' || n || ' v' || v || ' s' || k, v, 'sandbox', 'sbx_backfill_' || (1 + k), 9951 + k, 9951, '{}',
        CASE WHEN n = 3 OR (k = 1 AND n % 2 = 0)
             THEN ARRAY['grant_f_' || (1 + n % 11) || '_1_1', 'grant_gone_' || n]
             ELSE ARRAY['grant_f_' || (1 + n % 11) || '_1_' || k, 'grant_f_' || (1 + (n + k) % 11) || '_1_2'] END,
        timestamptz '2026-01-03' + (n * 10 + v * 3 + k) * interval '1 minute',
        timestamptz '2026-01-03' + (n * 10 + v * 3 + k) * interval '1 minute' + interval '1 hour'
 FROM generate_series(1, 9) n, generate_series(1, 2) v, generate_series(1, 3) k
 WHERE v < 1 + n % 3;
"#;

    /// Every row of the five tables, every column.
    const EVERYTHING: &str = r#"
SELECT 'consumer ' || id || ' ' || sandbox_id || ' ' || created_at FROM access_consumers WHERE sandbox_id > 9950
UNION ALL SELECT 'service ' || service_id || ' ' || revision || ' ' || policy::text || ' '
  || coalesce(max_ttl_seconds::text, '?') || ' ' || recovered::text || ' ' || recorded_at
  FROM access_service_revisions
UNION ALL SELECT 'bundle ' || bundle_id || ' ' || revision || ' ' || vault_id || ' ' || name || ' '
  || coalesce(ttl_seconds::text, '?') || ' ' || recovered::text || ' ' || services_known::text || ' ' || recorded_at
  FROM access_bundle_revisions
UNION ALL SELECT 'bundle service ' || bundle_id || ' ' || revision || ' ' || service_id
  FROM access_bundle_revision_services
UNION ALL SELECT 'member ' || vault_id || ' ' || service_id || ' ' || coalesce(added_at::text, '?')
  FROM access_vault_services
ORDER BY 1
"#;

    async fn rows<C: ConnectionTrait>(db: &C, sql: &str) -> Vec<String> {
        db.query_all(Statement::from_string(DatabaseBackend::Postgres, sql))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get_by_index::<String>(0).unwrap())
            .collect()
    }

    /// Undo the foundation and apply it again: empty tables, a fresh cursor.
    async fn reapply(db: &DatabaseConnection) {
        let manager = SchemaManager::new(db);
        Migration.down(&manager).await.unwrap();
        Migration.up(&manager).await.unwrap();
    }

    async fn fixture_database() -> Option<temps_test_utils::TestDatabase> {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            return None;
        }
        let test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection();
        // Phase 2 references these tables, so it comes off first.
        crate::migration::m20261221_000003_vault_agent_keys::roll_back_if_applied(
            &SchemaManager::new(db),
        )
        .await
        .unwrap();
        crate::migration::m20261221_000002_access_data_model_references::Migration
            .down(&SchemaManager::new(db))
            .await
            .unwrap();
        Migration.down(&SchemaManager::new(db)).await.unwrap();
        db.execute_unprepared(FIXTURE).await.unwrap();
        Migration.up(&SchemaManager::new(db)).await.unwrap();
        Some(test)
    }

    /// Small batches, and a run stopped part way and resumed with another
    /// batch size, copy exactly what one batch per table copies.
    #[tokio::test]
    async fn batches_of_any_size_copy_what_one_batch_does() {
        let Some(mut test) = fixture_database().await else {
            eprintln!("Skipping the access data model backfill batches: database unavailable");
            return;
        };
        let db = test.connection();

        let one = backfill_in_batches(db, 1_000_000, &|| false).await.unwrap();
        assert!(one.complete && !one.stopped, "{one:?}");
        assert_eq!(one.batches, 4, "one batch per table: {one:?}");
        let expected = rows(db, EVERYTHING).await;
        let count = |prefix: &str| {
            expected
                .iter()
                .filter(|row| row.starts_with(prefix))
                .count()
        };
        assert_eq!(count("consumer "), 7);
        assert!(
            expected
                .iter()
                .any(|row| row.starts_with("bundle ") && row.contains(" true false ")),
            "a recovered bundle revision with unknown services: {expected:#?}"
        );
        assert!(
            expected
                .iter()
                .any(|row| row.starts_with("bundle ") && row.contains(" true true ")),
            "a recovered bundle revision with its services: {expected:#?}"
        );
        assert!(expected
            .iter()
            .any(|row| row.starts_with("service ") && row.contains(" ? true ")));
        assert!(count("member ") > 0 && count("bundle service ") > 0);

        // Nothing was written since: the downgrade accepts what was copied.
        reapply(db).await;
        let single = backfill_in_batches(db, 1, &|| false).await.unwrap();
        assert!(single.complete);
        assert_eq!(single.rows, one.rows);
        assert_eq!(rows(db, EVERYTHING).await, expected, "one row per batch");

        reapply(db).await;
        let checks = AtomicUsize::new(0);
        let after_four = || checks.fetch_add(1, Ordering::SeqCst) >= 4;
        let stopped = backfill_in_batches(db, 3, &after_four).await.unwrap();
        assert!(stopped.stopped && !stopped.complete, "{stopped:?}");
        assert_eq!(
            rows(db, "SELECT phase FROM access_foundation_backfill")
                .await
                .len(),
            1,
            "the cursor stays until the end"
        );
        let resumed = backfill_in_batches(db, 2, &|| false).await.unwrap();
        assert!(resumed.complete);
        assert_eq!(
            stopped.rows + resumed.rows,
            one.rows,
            "nothing copied twice"
        );
        assert_eq!(rows(db, EVERYTHING).await, expected, "stopped and resumed");

        // Done stays done.
        let again = backfill_in_batches(db, 2, &|| false).await.unwrap();
        assert_eq!((again.batches, again.rows, again.complete), (0, 0, true));
        test.cleanup().await;
    }

    /// The copy finishing is reported as complete even when its caller asks
    /// it to stop right after the last commit.
    #[tokio::test]
    async fn the_last_batch_reports_the_copy_complete() {
        let Some(mut test) = fixture_database().await else {
            eprintln!("Skipping the access data model backfill end: database unavailable");
            return;
        };
        let db = test.connection();
        // One batch per table and one per phase change, the last deleting the
        // cursor: the ninth check comes after that commit.
        let checks = AtomicUsize::new(0);
        let after_eight = || checks.fetch_add(1, Ordering::SeqCst) >= 8;
        let summary = backfill_in_batches(db, 1_000_000, &after_eight)
            .await
            .unwrap();
        assert!(summary.complete && !summary.stopped, "{summary:?}");
        assert!(rows(db, "SELECT phase FROM access_foundation_backfill")
            .await
            .is_empty());
        test.cleanup().await;
    }

    /// A sandbox deleted before the copy reaches its grants and sessions (the
    /// deletion cascades them away) leaves what the copy would have recovered
    /// from them, whether the copy has not started or is part way through
    /// the bundles.
    #[tokio::test]
    async fn a_deletion_before_the_copy_reaches_its_rows_keeps_what_they_recover() {
        for stop_after in [0, 14] {
            let Some(mut test) = fixture_database().await else {
                eprintln!("Skipping the access data model deletion capture: database unavailable");
                return;
            };
            let db = test.connection();
            // What the copy recovers, with the sandbox deleted after it.
            backfill_in_batches(db, 1_000_000, &|| false).await.unwrap();
            let after = db.begin().await.unwrap();
            after
                .execute_unprepared("DELETE FROM sandboxes WHERE id = 9952")
                .await
                .unwrap();
            let expected = rows(&after, EVERYTHING).await;
            after.rollback().await.unwrap();
            assert!(
                expected
                    .iter()
                    .any(|row| row.starts_with("service svc_f_06 1 {\"k\": 1")),
                "svc_f_06 version 1 is recovered from a grant of the sandbox: {expected:#?}"
            );
            reapply(db).await;

            let checks = AtomicUsize::new(0);
            let stop = || checks.fetch_add(1, Ordering::SeqCst) >= stop_after;
            backfill_in_batches(db, 2, &stop).await.unwrap();
            if stop_after > 0 {
                assert_eq!(
                    rows(
                        db,
                        "SELECT phase || ' ' || coalesce(after_key, '(none)') FROM access_foundation_backfill"
                    )
                    .await,
                    ["bundles bundle_f_4"],
                    "part way through the bundles"
                );
            }
            db.execute_unprepared("DELETE FROM sandboxes WHERE id = 9952")
                .await
                .unwrap();
            // A downgrade now would drop what the backfill still needs.
            let refused = Migration
                .down(&SchemaManager::new(db))
                .await
                .expect_err("deleted sources are kept for the backfill");
            assert!(
                refused
                    .to_string()
                    .contains("deleted before its backfill finished"),
                "{refused}"
            );
            backfill_in_batches(db, 2, &|| false).await.unwrap();
            assert_eq!(
                rows(db, EVERYTHING).await,
                expected,
                "stopped after {stop_after}"
            );
            assert!(
                rows(
                    db,
                    "SELECT id FROM access_foundation_deleted_grants \
                     UNION ALL SELECT id FROM access_foundation_deleted_sessions"
                )
                .await
                .is_empty(),
                "emptied when the backfill finishes"
            );
            test.cleanup().await;
        }
    }

    /// The first batch of each phase has no lower bound, so a key that is
    /// the empty string or -1 is copied too.
    #[tokio::test]
    async fn the_lowest_possible_keys_are_copied() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping the access data model backfill keys: database unavailable");
            return;
        }
        let mut test = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = test.connection();
        // Phase 2 references these tables, so it comes off first.
        crate::migration::m20261221_000003_vault_agent_keys::roll_back_if_applied(
            &SchemaManager::new(db),
        )
        .await
        .unwrap();
        crate::migration::m20261221_000002_access_data_model_references::Migration
            .down(&SchemaManager::new(db))
            .await
            .unwrap();
        Migration.down(&SchemaManager::new(db)).await.unwrap();
        db.execute_unprepared(FIXTURE).await.unwrap();
        db.execute_unprepared(
            r#"INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend)
                 VALUES (-1,'sbx_backfill_low','Low',9951,9951,'running','docker');
               INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds,enabled,credential_encrypted,version)
                 VALUES ('',9951,'Empty','{"v":1}',60,true,'encrypted-fixture',1);
               INSERT INTO access_vaults(id,project_id,name,service_ids) VALUES ('',9951,'Empty',ARRAY['']);
               INSERT INTO access_bundles(id,project_id,vault_id,name,service_ids,ttl_seconds,version)
                 VALUES ('',9951,'','Empty',ARRAY[''],60,1)"#,
        )
        .await
        .unwrap();
        Migration.up(&SchemaManager::new(db)).await.unwrap();
        backfill_in_batches(db, 2, &|| false).await.unwrap();
        assert_eq!(
            rows(
                db,
                "SELECT 'consumer ' || id FROM access_consumers WHERE sandbox_id = -1 \
                 UNION ALL SELECT 'service ' || revision FROM access_service_revisions WHERE service_id = '' \
                 UNION ALL SELECT 'bundle ' || revision FROM access_bundle_revisions WHERE bundle_id = '' \
                 UNION ALL SELECT 'member ' || service_id FROM access_vault_services WHERE vault_id = '' \
                 ORDER BY 1"
            )
            .await,
            ["bundle 1", "consumer consumer_sandbox_-1", "member ", "service 1"]
        );
        test.cleanup().await;
    }

    /// A deletion never waits for a batch in progress, even one that holds
    /// the cursor, and rows kept after the backfill finished are emptied by
    /// the next run and do not hold off a downgrade.
    #[tokio::test]
    async fn a_deletion_does_not_wait_for_a_batch() {
        let Some(mut test) = fixture_database().await else {
            eprintln!("Skipping the access data model deletion wait: database unavailable");
            return;
        };
        let db = test.connection();
        let batch = db.begin().await.unwrap();
        batch
            .execute_unprepared(
                "SELECT 1 FROM access_foundation_backfill WHERE singleton FOR UPDATE",
            )
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            db.execute_unprepared("DELETE FROM sandboxes WHERE id = 9952"),
        )
        .await
        .expect("the deletion does not wait for the batch")
        .unwrap();
        batch.rollback().await.unwrap();
        backfill_in_batches(db, 1_000_000, &|| false).await.unwrap();

        // A row kept by a deletion that raced the last batch.
        db.execute_unprepared(
            "INSERT INTO access_foundation_deleted_grants(id, service_id, service_version, policy_snapshot, created_at) \
             VALUES ('grant_late', 'svc_f_01', 1, '{}', now())",
        )
        .await
        .unwrap();
        let again = backfill_in_batches(db, 1_000_000, &|| false).await.unwrap();
        assert!(again.complete);
        assert!(rows(db, "SELECT id FROM access_foundation_deleted_grants")
            .await
            .is_empty());
        test.cleanup().await;
    }

    /// A batch never waits for a writer while holding rows: it fails at once
    /// and a later run picks up where it stopped.
    #[tokio::test]
    async fn a_batch_that_meets_a_write_fails_at_once_and_resumes() {
        let Some(mut test) = fixture_database().await else {
            eprintln!("Skipping the access data model backfill lock: database unavailable");
            return;
        };
        let db = test.connection();
        let writer = db.begin().await.unwrap();
        writer
            .execute_unprepared(
                "UPDATE sandbox_access_services SET name = name WHERE id = 'svc_f_03'",
            )
            .await
            .unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            backfill_in_batches(db, 1_000_000, &|| false),
        )
        .await
        .expect("the batch does not wait for the writer")
        .expect_err("a service row is being written");
        assert!(
            error.to_string().contains("could not obtain lock"),
            "{error}"
        );
        writer.commit().await.unwrap();

        assert_eq!(
            rows(db, "SELECT phase FROM access_foundation_backfill").await,
            ["services"],
            "the consumers were committed before the services batch failed"
        );
        let summary = backfill_in_batches(db, 1_000_000, &|| false).await.unwrap();
        assert!(summary.complete);
        let copied = rows(db, EVERYTHING).await;
        reapply(db).await;
        backfill_in_batches(db, 1_000_000, &|| false).await.unwrap();
        assert_eq!(rows(db, EVERYTHING).await, copied);
        test.cleanup().await;
    }

    /// The read that says whether the copy is still under way does not wait
    /// for a session that holds the cursor table, such as a migration or a
    /// downgrade: a caller that stops between batches waits for it too.
    #[tokio::test]
    async fn the_pending_check_does_not_wait_on_a_held_cursor_table() {
        let Some(mut test) = fixture_database().await else {
            eprintln!("Skipping the access data model pending check: database unavailable");
            return;
        };
        let db = test.connection();
        let holder = db.begin().await.unwrap();
        holder
            .execute_unprepared("LOCK TABLE access_foundation_backfill IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            access_foundation_copy_pending(db),
        )
        .await
        .expect("the read gives up on its lock timeout")
        .expect_err("the cursor table is held");
        assert!(error.to_string().contains("lock timeout"), "{error}");
        holder.rollback().await.unwrap();
        assert!(access_foundation_copy_pending(db).await.unwrap());
        test.cleanup().await;
    }

    /// An upgrade whose backfill has not finished can be undone, and a
    /// schema without the foundation has nothing to copy.
    #[tokio::test]
    async fn an_unfinished_backfill_can_be_downgraded() {
        let Some(mut test) = fixture_database().await else {
            eprintln!("Skipping the access data model backfill downgrade: database unavailable");
            return;
        };
        let db = test.connection();
        let checks = AtomicUsize::new(0);
        let after_two = || checks.fetch_add(1, Ordering::SeqCst) >= 2;
        let stopped = backfill_in_batches(db, 2, &after_two).await.unwrap();
        assert!(stopped.stopped && stopped.batches == 2, "{stopped:?}");

        Migration.down(&SchemaManager::new(db)).await.unwrap();
        let none = backfill_access_foundation(db).await.unwrap();
        assert_eq!((none.batches, none.complete), (0, true));
        test.cleanup().await;
    }
}
