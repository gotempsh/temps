// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cancellation + schedule-completion SQL helpers shared by the executor and
//! `BackupService`.
//!
//! What's here:
//! - `fail_live_backup` atomically fails a live `backups` row and its
//!   `external_service_backups` child rows.
//! - `cancel_backup` applies that with a caller-provided reason and closes
//!   the parent schedule run.
//! - `cancel_schedule_run` cancels every non-terminal child of a
//!   `schedule_runs` row by iterating `cancel_backup`.
//! - `mark_schedule_run_finished_if_done` closes a `schedule_runs` row when
//!   all its children have reached terminal state.
//!
//! Historical note: this file once hosted the queue-based BackupRunner's
//! claim/lease/step-persist machinery. After the migration to the in-process
//! `BackupExecutor` the runner went away; these helpers survive because
//! they operate on the `backups` and `schedule_runs` tables, which are
//! orthogonal to the runner's execution model.

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, Value as SValue};
use thiserror::Error;

/// Errors returned by the SQL helpers in this module. Kept as a small,
/// queue-flavour-free enum now that the runner is gone.
#[derive(Debug, Error)]
pub enum BackupQueueError {
    #[error("Database error during {operation}: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
}

/// Atomically fail a live backup and its `external_service_backups` child
/// rows. Returns whether the parent changed, which also holds for backup types
/// that have no child row; `false` means it was already terminal.
pub(crate) async fn fail_live_backup(
    db: &DatabaseConnection,
    backup_id: i32,
    reason: &str,
) -> Result<bool, sea_orm::DbErr> {
    let sql = r#"
WITH updated_backup AS (
    UPDATE backups
       SET state         = 'failed',
           error_message = $1,
           finished_at   = COALESCE(finished_at, NOW())
     WHERE id            = $2
       AND state IN ('pending', 'running')
     RETURNING id
), updated_children AS (
    UPDATE external_service_backups
       SET state         = 'failed',
           error_message = $1,
           finished_at   = COALESCE(finished_at, NOW())
     WHERE backup_id IN (SELECT id FROM updated_backup)
       AND state IN ('pending', 'running')
)
SELECT id FROM updated_backup
    "#;
    let transitioned = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            vec![SValue::from(reason.to_owned()), SValue::from(backup_id)],
        ))
        .await?;
    Ok(transitioned.is_some())
}

/// What a cancellation changed. The changes are committed one by one, so a
/// later step that fails is reported next to what was already done.
#[derive(Debug, Default)]
pub struct Cancellation {
    /// The backups this call failed, in order.
    pub backups: Vec<i32>,
    /// Whether this call closed the schedule run.
    pub run_closed: bool,
    /// The step that failed after something had already changed.
    pub failure: Option<BackupQueueError>,
}

/// Cancel one backup and its child rows. Idempotent: changes nothing if the
/// backup was already terminal. After flipping rows, calls
/// `mark_schedule_run_finished_if_done` so the parent `schedule_runs` row
/// closes when this was the last live child. An error means nothing changed.
pub async fn cancel_backup(
    db: &DatabaseConnection,
    backup_id: i32,
    reason: &str,
) -> Result<Cancellation, BackupQueueError> {
    let transitioned =
        fail_live_backup(db, backup_id, reason)
            .await
            .map_err(|e| BackupQueueError::Database {
                operation: "cancel_backup:update_backup",
                source: e,
            })?;

    let closed = mark_schedule_run_finished_if_done(db, backup_id).await;
    if !transitioned {
        return closed.map(|run_closed| Cancellation {
            run_closed,
            ..Default::default()
        });
    }
    let (run_closed, failure) = match closed {
        Ok(run_closed) => (run_closed, None),
        Err(error) => (false, Some(error)),
    };
    Ok(Cancellation {
        backups: vec![backup_id],
        run_closed,
        failure,
    })
}

/// Cancel every non-terminal backup belonging to a `schedule_runs` row.
/// Stops at the first step that fails. An error means nothing changed.
pub async fn cancel_schedule_run(
    db: &DatabaseConnection,
    schedule_run_id: i64,
    reason: &str,
) -> Result<Cancellation, BackupQueueError> {
    use sea_orm::FromQueryResult;

    #[derive(FromQueryResult)]
    struct BackupId {
        id: i32,
    }

    let select_sql = r#"
SELECT id FROM backups
 WHERE schedule_run_id = $1
   AND state IN ('pending', 'running')
    "#;

    let rows = BackupId::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        select_sql,
        vec![SValue::from(schedule_run_id)],
    ))
    .all(db)
    .await
    .map_err(|e| BackupQueueError::Database {
        operation: "cancel_schedule_run:select",
        source: e,
    })?;

    // A run with none live (cancelled before its fan-out created any, or
    // after the last one ended) is closed here, or it never would be. A run
    // with live children is closed by the last `cancel_backup` below; closing
    // it again here could fail after every child was already failed, and the
    // caller would then never signal the engines to stop.
    if rows.is_empty() {
        return Ok(Cancellation {
            run_closed: finish_schedule_run_if_done(db, schedule_run_id).await?,
            ..Default::default()
        });
    }
    let mut cancellation = Cancellation::default();
    for row in rows {
        match cancel_backup(db, row.id, reason).await {
            Ok(child) => {
                cancellation.backups.extend(child.backups);
                cancellation.run_closed |= child.run_closed;
                cancellation.failure = child.failure;
            }
            Err(error) if cancellation.backups.is_empty() && !cancellation.run_closed => {
                return Err(error)
            }
            Err(error) => cancellation.failure = Some(error),
        }
        if cancellation.failure.is_some() {
            break;
        }
    }
    Ok(cancellation)
}

/// Close `schedule_run_id` when none of its backups is live. No-op when it is
/// already closed or a backup still runs. Returns whether this call closed it.
pub async fn finish_schedule_run_if_done(
    db: &DatabaseConnection,
    schedule_run_id: i64,
) -> Result<bool, BackupQueueError> {
    let sql = r#"
UPDATE schedule_runs sr
   SET finished_at = NOW()
 WHERE sr.id = $1
   AND sr.finished_at IS NULL
   AND NOT EXISTS (
       SELECT 1
         FROM backups b
        WHERE b.schedule_run_id = sr.id
          AND b.state IN ('pending', 'running')
   )
    "#;
    let closed = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            vec![SValue::from(schedule_run_id)],
        ))
        .await
        .map_err(|e| BackupQueueError::Database {
            operation: "finish_schedule_run_if_done",
            source: e,
        })?;
    Ok(closed.rows_affected() > 0)
}

/// Close the parent `schedule_runs` row when all children have reached a
/// terminal state. No-op when the backup has no `schedule_run_id`, when the
/// `schedule_runs` row is already finished, or when a sibling is still live.
/// Returns whether this call closed it.
pub async fn mark_schedule_run_finished_if_done(
    db: &DatabaseConnection,
    backup_id: i32,
) -> Result<bool, BackupQueueError> {
    let sql = r#"
UPDATE schedule_runs sr
   SET finished_at = NOW()
 WHERE sr.id = (
     SELECT b.schedule_run_id
       FROM backups b
      WHERE b.id = $1
        AND b.schedule_run_id IS NOT NULL
   )
   AND sr.finished_at IS NULL
   AND NOT EXISTS (
       SELECT 1
         FROM backups b2
        WHERE b2.schedule_run_id = sr.id
          AND b2.state IN ('pending', 'running')
   )
    "#;

    let closed = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            vec![SValue::from(backup_id)],
        ))
        .await
        .map_err(|e| BackupQueueError::Database {
            operation: "mark_schedule_run_finished_if_done",
            source: e,
        })?;

    Ok(closed.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sea_orm::{DbErr, MockDatabase, MockExecResult, Transaction, Values};

    use super::*;

    fn exec(rows_affected: u64) -> MockExecResult {
        MockExecResult {
            last_insert_id: 0,
            rows_affected,
        }
    }

    /// Every statement the mock saw, in order, with the BEGIN/COMMIT markers
    /// of a transaction left out.
    fn statements(log: &[Transaction]) -> Vec<(String, Option<Values>)> {
        log.iter()
            .flat_map(|txn| txn.statements().iter())
            .filter(|stmt| !matches!(stmt.sql.as_str(), "BEGIN" | "COMMIT" | "ROLLBACK"))
            .map(|stmt| (stmt.sql.clone(), stmt.values.clone()))
            .collect()
    }

    fn transitioned(backup_id: i32) -> Vec<BTreeMap<&'static str, SValue>> {
        vec![BTreeMap::from([("id", SValue::from(backup_id))])]
    }

    #[tokio::test]
    async fn cancel_backup_fails_the_live_row_then_closes_its_schedule_run() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([transitioned(42)])
            .append_exec_results([exec(1)])
            .into_connection();

        let flipped = cancel_backup(&db, 42, "cancelled by user 7")
            .await
            .expect("cancel succeeds");

        assert_eq!(flipped.backups, [42]);
        assert!(flipped.run_closed);
        let statements = statements(&db.into_transaction_log());
        assert_eq!(statements.len(), 2, "{statements:?}");
        assert!(statements[0].0.contains("UPDATE backups"), "{statements:?}");
        assert!(
            statements[0].0.contains("UPDATE external_service_backups"),
            "the child rows change in the same statement: {statements:?}"
        );
        assert_eq!(
            statements[0].1,
            Some(Values(vec![
                SValue::from("cancelled by user 7".to_owned()),
                SValue::from(42),
            ]))
        );
        assert!(
            statements[1].0.contains("UPDATE schedule_runs"),
            "{statements:?}"
        );
        assert_eq!(statements[1].1, Some(Values(vec![SValue::from(42)])));
    }

    #[tokio::test]
    async fn cancel_backup_reports_nothing_flipped_for_a_terminal_backup() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<&str, SValue>>::new()])
            .append_exec_results([exec(0)])
            .into_connection();

        let flipped = cancel_backup(&db, 42, "cancelled by user 7")
            .await
            .expect("cancelling a finished backup is idempotent");

        assert!(flipped.backups.is_empty() && !flipped.run_closed);
    }

    /// A cancelled backup leaves no live row in either table, and a backup type
    /// without a child row still reports the cancel.
    #[tokio::test]
    async fn cancel_backup_fails_the_parent_and_child_rows() {
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        use temps_entities::{backups, external_service_backups};

        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Docker/TestDatabase unavailable; skipping cancel test: {error}");
                return;
            }
        };
        let db = test_db.connection_arc();
        let (backup, child) =
            crate::execution::executor::tests::setup_real_backup_pair(db.as_ref()).await;
        let mut running: external_service_backups::ActiveModel = child.clone().into();
        running.state = Set("running".to_string());
        running.update(db.as_ref()).await.expect("child running");

        let flipped = cancel_backup(db.as_ref(), backup.id, "cancelled by user 7")
            .await
            .expect("cancel succeeds");

        assert_eq!(flipped.backups, [backup.id]);
        let parent = backups::Entity::find_by_id(backup.id)
            .one(db.as_ref())
            .await
            .expect("query parent")
            .expect("parent exists");
        let cancelled_child = external_service_backups::Entity::find_by_id(child.id)
            .one(db.as_ref())
            .await
            .expect("query child")
            .expect("child exists");
        assert_eq!(parent.state, "failed");
        assert_eq!(cancelled_child.state, "failed");
        assert_eq!(
            cancelled_child.error_message.as_deref(),
            Some("cancelled by user 7")
        );
        assert!(cancelled_child.finished_at.is_some());

        let again = cancel_backup(db.as_ref(), backup.id, "second cancel")
            .await
            .expect("idempotent");
        assert!(again.backups.is_empty());

        external_service_backups::Entity::delete_by_id(child.id)
            .exec(db.as_ref())
            .await
            .expect("remove child");
        let mut live: backups::ActiveModel = parent.into();
        live.state = Set("running".to_string());
        live.update(db.as_ref()).await.expect("reset fixture");
        let parent_only = cancel_backup(db.as_ref(), backup.id, "parent only")
            .await
            .expect("cancel a backup with no child row");
        assert_eq!(parent_only.backups, [backup.id]);
    }

    #[tokio::test]
    async fn cancel_backup_names_the_failed_step_on_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection();

        let error = cancel_backup(&db, 42, "cancelled by user 7")
            .await
            .expect_err("the update fails");

        let BackupQueueError::Database { operation, .. } = &error;
        assert_eq!(*operation, "cancel_backup:update_backup");
        assert!(error.to_string().contains("connection reset"), "{error}");
    }

    #[tokio::test]
    async fn cancel_schedule_run_cancels_every_live_child() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                BTreeMap::from([("id", SValue::from(7))]),
                BTreeMap::from([("id", SValue::from(9))]),
            ]])
            // Per child: the backup update, then the schedule-run close.
            .append_query_results([transitioned(7), transitioned(9)])
            .append_exec_results([exec(0), exec(1)])
            .into_connection();

        let cancelled = cancel_schedule_run(&db, 55, "schedule run cancelled")
            .await
            .expect("cancel succeeds");

        assert_eq!(cancelled.backups, [7, 9]);
        assert!(cancelled.run_closed && cancelled.failure.is_none());
        let statements = statements(&db.into_transaction_log());
        // The last child's own close ends the run: no extra close follows,
        // so a failure there cannot stop the caller signalling the engines.
        assert_eq!(statements.len(), 5, "{statements:?}");
        assert!(
            !statements
                .iter()
                .any(|(sql, _)| sql.contains("WHERE sr.id = $1")),
            "{statements:?}"
        );
        assert!(statements[0].0.contains("SELECT id FROM backups"));
        assert_eq!(statements[0].1, Some(Values(vec![SValue::from(55i64)])));
        let cancelled_ids: Vec<_> = statements
            .iter()
            .filter(|(sql, _)| sql.contains("UPDATE backups"))
            .filter_map(|(_, values)| values.as_ref().and_then(|v| v.0.get(1).cloned()))
            .collect();
        assert_eq!(cancelled_ids, vec![SValue::from(7), SValue::from(9)]);
    }

    /// A run cancelled before its fan-out created a backup (or after the last
    /// one ended) has no child to close it: it is closed itself, by its id.
    #[tokio::test]
    async fn cancel_schedule_run_closes_a_run_with_no_live_backup() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<&'static str, SValue>>::new()])
            .append_exec_results([exec(1)])
            .into_connection();

        let cancelled = cancel_schedule_run(&db, 55, "schedule run cancelled")
            .await
            .expect("cancel succeeds");

        assert!(cancelled.backups.is_empty() && cancelled.run_closed);
        let statements = statements(&db.into_transaction_log());
        assert_eq!(statements.len(), 2, "{statements:?}");
        let (sql, values) = &statements[1];
        assert!(sql.contains("UPDATE schedule_runs"), "{sql}");
        assert!(sql.contains("SET finished_at = NOW()"), "{sql}");
        assert!(sql.contains("sr.finished_at IS NULL"), "{sql}");
        assert!(sql.contains("b.state IN ('pending', 'running')"), "{sql}");
        assert_eq!(values, &Some(Values(vec![SValue::from(55i64)])));
    }

    /// The first backup is already failed when the second cannot be: the
    /// caller learns both.
    #[tokio::test]
    async fn cancel_schedule_run_reports_what_it_did_before_a_step_failed() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                BTreeMap::from([("id", SValue::from(7))]),
                BTreeMap::from([("id", SValue::from(9))]),
            ]])
            .append_query_results([transitioned(7)])
            .append_query_errors([DbErr::Custom("connection reset".to_string())])
            .append_exec_results([exec(0)])
            .into_connection();

        let cancelled = cancel_schedule_run(&db, 55, "schedule run cancelled")
            .await
            .expect("something was cancelled");

        assert_eq!(cancelled.backups, [7]);
        assert!(!cancelled.run_closed);
        let Some(BackupQueueError::Database { operation, .. }) = &cancelled.failure else {
            panic!("the failed step is reported: {cancelled:?}");
        };
        assert_eq!(*operation, "cancel_backup:update_backup");
    }

    #[tokio::test]
    async fn cancel_backup_reports_the_cancelled_backup_when_its_run_cannot_be_closed() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([transitioned(42)])
            .append_exec_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection();

        let cancelled = cancel_backup(&db, 42, "cancelled by user 7")
            .await
            .expect("the backup was cancelled");

        assert_eq!(cancelled.backups, [42]);
        assert!(cancelled.failure.is_some());
    }

    #[tokio::test]
    async fn finish_schedule_run_if_done_names_the_operation_on_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection();

        let error = finish_schedule_run_if_done(&db, 55)
            .await
            .expect_err("the update fails");

        let BackupQueueError::Database { operation, .. } = &error;
        assert_eq!(*operation, "finish_schedule_run_if_done");
    }

    #[tokio::test]
    async fn cancel_schedule_run_names_the_failed_step_on_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("relation does not exist".to_string())])
            .into_connection();

        let error = cancel_schedule_run(&db, 55, "schedule run cancelled")
            .await
            .expect_err("the select fails");

        let BackupQueueError::Database { operation, .. } = &error;
        assert_eq!(*operation, "cancel_schedule_run:select");
    }

    #[tokio::test]
    async fn mark_schedule_run_finished_if_done_names_the_operation_on_a_database_error() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_exec_errors([DbErr::Custom("connection reset".to_string())])
            .into_connection();

        let error = mark_schedule_run_finished_if_done(&db, 42)
            .await
            .expect_err("the update fails");

        let BackupQueueError::Database { operation, .. } = &error;
        assert_eq!(*operation, "mark_schedule_run_finished_if_done");
    }
}
