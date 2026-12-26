// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A scheduled backup its trigger already knew could not run.

use super::tests::CapturingNotifier;
use super::*;
use sea_orm::{MockDatabase, MockExecResult};

/// Its rows were inserted as failed: the executor runs nothing and writes
/// neither row again, closes the schedule run, and tells the operator, also
/// when the run could not be closed (the schedule's next trigger does it).
#[tokio::test]
async fn a_refused_backup_is_announced_and_runs_nothing() {
    for closes in [true, false] {
        let mock = MockDatabase::new(DatabaseBackend::Postgres);
        let mock = if closes {
            mock.append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
        } else {
            mock.append_exec_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
        };
        let db = Arc::new(mock.into_connection());
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let executor = BackupExecutorBuilder::new(db.clone())
            .with_notifier(Arc::new(CapturingNotifier(sender)))
            .build();
        let error = executor
            .spawn(SpawnParams {
                backup_id: 7,
                engine: "not_an_engine".to_string(),
                params: serde_json::json!({ REFUSED_PARAM: "worker-3 denies `container_exec`" }),
                max_runtime_secs: 3600,
            })
            .await
            .expect_err("a refused backup does not run");
        assert!(
            matches!(&error, SpawnError::Refused { backup_id: 7, reason } if reason.contains("worker-3")),
            "{error:?}"
        );
        assert!(executor.inner.in_flight.lock().await.is_empty());
        let notification = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("failure notification arrives")
            .expect("notification present");
        assert_eq!(notification.backup_id, 7);
        assert!(notification.error_message.contains("container_exec"));

        drop(executor);
        let log = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].statements()[0].sql.contains("UPDATE schedule_runs"));
    }
}
