// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Person deletion against a real TimescaleDB: retries after a transient
//! replica failure, and compressed chunks over the decompression limit.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use super::db_tests::{create_event, create_project, create_visitor, test_db};
use super::deletion::{PersonDeletionService, ReplicaPurge};
use super::service::PersonKey;
use super::types::PersonDeletionStatus;
use crate::error::InsightsError;

/// A replica that fails its first `failures` purges, then records each one.
struct FlakyReplica {
    failures: AtomicUsize,
    purged: Mutex<Vec<i32>>,
}

impl FlakyReplica {
    fn new(failures: usize) -> Arc<Self> {
        Arc::new(Self {
            failures: AtomicUsize::new(failures),
            purged: Mutex::new(Vec::new()),
        })
    }

    fn purged(&self) -> Vec<i32> {
        let mut ids = self.purged.lock().unwrap().clone();
        ids.sort_unstable();
        ids
    }
}

#[async_trait]
impl ReplicaPurge for FlakyReplica {
    async fn purge_visitors(
        &self,
        project_id: i32,
        visitor_ids: &[i32],
    ) -> Result<(), InsightsError> {
        let left = self.failures.load(Ordering::SeqCst);
        if left > 0 {
            self.failures.store(left - 1, Ordering::SeqCst);
            return Err(InsightsError::ClickHouse {
                project_id,
                operation: "delete ClickHouse events".into(),
                reason: "connection reset by peer".into(),
            });
        }
        self.purged.lock().unwrap().extend_from_slice(visitor_ids);
        Ok(())
    }
}

async fn count(db: &DatabaseConnection, sql: &str, project_id: i32) -> i64 {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        sql,
        [project_id.into()],
    ))
    .await
    .expect("count")
    .expect("row")
    .try_get::<i64>("", "n")
    .expect("n")
}

async fn make_due(db: &DatabaseConnection, deletion_id: i32) {
    db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE analytics_person_deletions SET retry_after = now() - interval '1 second' WHERE id = $1",
        [deletion_id.into()],
    ))
    .await
    .expect("make due");
}

#[tokio::test]
async fn a_transient_replica_failure_backs_off_then_completes_the_job() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let (project_id, env) = create_project(&db, "deletion-retry").await;
    let laptop = create_visitor(&db, project_id, env, "laptop", Some("u-1"), None, 3).await;
    let phone = create_visitor(&db, project_id, env, "phone", Some("u-1"), None, 3).await;
    for visitor in [laptop, phone] {
        create_event(
            &db,
            project_id,
            env,
            visitor,
            "page_view",
            None,
            "/",
            "Firefox",
            2,
        )
        .await;
    }
    let replica = FlakyReplica::new(1);
    let deletions = PersonDeletionService::with_replica(
        db.clone(),
        Some(replica.clone() as Arc<dyn ReplicaPurge>),
    );
    let queued = deletions
        .request(project_id, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");

    // First pass: PostgreSQL commits, the replica purge fails.
    let first = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(!first.completed);
    let after_failure = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(after_failure.status, PersonDeletionStatus::Pending);
    assert_eq!(after_failure.attempts, 1);
    assert_eq!(after_failure.visitors_deleted, 2, "{after_failure:?}");
    assert_eq!(after_failure.replica_visitors_pending, 2);
    assert!(after_failure
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("connection reset")));
    let retry_after = after_failure.retry_after.expect("a backoff is set");
    assert!(retry_after > chrono::Utc::now() + chrono::Duration::seconds(20));
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM visitor WHERE project_id = $1",
            project_id
        )
        .await,
        0
    );

    // Backing off: an immediate pass does not take the job again.
    assert!(deletions.run_pass().await.expect("pass").is_none());

    // Once due, the owed purge runs and the job completes.
    make_due(&db, queued.id).await;
    let second = deletions.run_pass().await.expect("pass").expect("claimed");
    assert!(second.completed);
    let done = deletions.get(project_id, queued.id).await.expect("status");
    assert_eq!(done.status, PersonDeletionStatus::Completed, "{done:?}");
    assert_eq!(done.attempts, 2);
    assert_eq!(done.replica_visitors_pending, 0);
    assert_eq!(done.retry_after, None);
    assert_eq!(done.last_error, None);
    let mut expected = vec![laptop, phone];
    expected.sort_unstable();
    assert_eq!(replica.purged(), expected);
}

#[tokio::test]
async fn a_batch_over_the_decompression_limit_is_halved_and_completes() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let supported = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT COUNT(*)::bigint AS n FROM pg_settings \
             WHERE name = 'timescaledb.max_tuples_decompressed_per_dml_transaction'"
                .to_string(),
        ))
        .await
        .expect("settings")
        .expect("row")
        .try_get::<i64>("", "n")
        .expect("n");
    if supported == 0 {
        println!("TimescaleDB has no decompression limit setting, skipping");
        return;
    }
    let (project_id, env) = create_project(&db, "deletion-compressed").await;
    let mut visitors = Vec::new();
    for key in ["a", "b", "c", "d"] {
        let id = create_visitor(&db, project_id, env, key, Some("u-1"), None, 30).await;
        visitors.push(id);
        // Ten days old: inside a chunk old enough to compress.
        for _ in 0..3 {
            create_event(
                &db,
                project_id,
                env,
                id,
                "page_view",
                None,
                "/",
                "Firefox",
                240,
            )
            .await;
        }
    }
    db.execute_unprepared(
        "SELECT compress_chunk(c, if_not_compressed => true) \
         FROM show_chunks('events', older_than => now() - interval '7 days') c",
    )
    .await
    .expect("compress");

    let deletions = PersonDeletionService::new(db.clone(), None).with_decompression_limit(1);
    let queued = deletions
        .request(project_id, &PersonKey::User("u-1".into()), None)
        .await
        .expect("request");
    let report = deletions.run_pass().await.expect("pass").expect("claimed");
    let done = deletions.get(project_id, queued.id).await.expect("status");
    assert!(report.completed, "{done:?}");
    assert!(report.batch_halvings >= 1, "{report:?}");
    assert_eq!(done.status, PersonDeletionStatus::Completed);
    assert_eq!(done.visitors_deleted, 4);
    assert_eq!(done.events_deleted, 12);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*)::bigint AS n FROM events WHERE project_id = $1",
            project_id
        )
        .await,
        0
    );
}
