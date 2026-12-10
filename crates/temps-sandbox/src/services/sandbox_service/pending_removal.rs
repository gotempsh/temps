// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Finishing sandboxes left `removal_pending`.
//!
//! A destroy moves the row to `removal_pending` before it asks the provider
//! to remove anything, and only marking the row destroyed clears it. A row
//! stays there when the removal could not be confirmed (a worker that did
//! not answer in time, and may still carry the removal out) or when the
//! removal succeeded but marking the row destroyed failed. Such a row can no
//! longer be extended, resumed or woken; this pass retries the removal,
//! which is idempotent (a container already gone counts as removed), and
//! marks the row destroyed once the container is confirmed gone. A row whose
//! node never answers again stays `removal_pending`, keeps counting against
//! that node, and is cleared by evicting the node.

use super::*;
use sea_orm::{QueryOrder, QuerySelect};

/// Most pending removals one pass retries, so a worker that is down cannot
/// hold the loop for long. The rest wait for the next pass.
pub(crate) const PENDING_REMOVAL_BATCH: u64 = 25;

/// How long retrying one removal on a worker may take.
const PENDING_REMOVAL_WORKER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// What one pass over pending removals did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingRemovalPass {
    /// Rows whose container was confirmed gone and that are now destroyed.
    pub finished: usize,
    /// Rows left `removal_pending` for a later pass: their node did not
    /// answer, the removal failed, or marking the row failed again.
    pub still_pending: usize,
}

impl SandboxService {
    /// Retry the removal of up to [`PENDING_REMOVAL_BATCH`] rows left
    /// `removal_pending`, oldest first, and mark destroyed each one whose
    /// container is confirmed gone. Agent-run sandboxes are left to their
    /// run, which never uses this state.
    pub async fn finish_pending_removals(&self) -> Result<PendingRemovalPass, SandboxError> {
        let rows = sandboxes::Entity::find()
            .filter(sandboxes::Column::Status.eq(row_status::REMOVAL_PENDING))
            .filter(sandboxes::Column::AgentRunId.is_null())
            .order_by_asc(sandboxes::Column::LastActivityAt)
            .order_by_asc(sandboxes::Column::Id)
            .limit(PENDING_REMOVAL_BATCH)
            .all(self.db.as_ref())
            .await?;
        let mut pass = PendingRemovalPass::default();
        for row in rows {
            if self.finish_pending_removal(row).await {
                pass.finished += 1;
            } else {
                pass.still_pending += 1;
            }
        }
        if pass.finished > 0 || pass.still_pending > 0 {
            tracing::info!(
                finished = pass.finished,
                still_pending = pass.still_pending,
                "Finished sandbox removals left pending by an earlier destroy"
            );
        }
        Ok(pass)
    }

    /// Finish one listed row, unless it changed since it was listed. Holds
    /// the sandbox's start lock, like the retention, so nothing else acts on
    /// it meanwhile.
    async fn finish_pending_removal(&self, listed: sandboxes::Model) -> bool {
        let _start = self.lock_start(&listed.public_id).await;
        let current = match sandboxes::Entity::find_by_id(listed.id)
            .one(self.db.as_ref())
            .await
        {
            Ok(Some(row)) if row.status == row_status::REMOVAL_PENDING => row,
            Ok(_) => return false,
            Err(error) => {
                tracing::warn!(
                    sandbox_id = %listed.public_id,
                    error = %error,
                    "Pending sandbox removal: could not re-read the sandbox; trying it next pass"
                );
                return false;
            }
        };
        let public_id = current.public_id.clone();
        match self
            .destroy_row(
                current,
                false,
                DestroyMode::FinishRemoval {
                    worker_deadline: PENDING_REMOVAL_WORKER_DEADLINE,
                },
            )
            .await
        {
            Ok(_) => {
                tracing::info!(
                    sandbox_id = %public_id,
                    "Finished removing a sandbox left removal_pending"
                );
                true
            }
            Err(error) => {
                tracing::warn!(
                    sandbox_id = %public_id,
                    error = %error,
                    "Pending sandbox removal: could not finish it; trying it next pass"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    use std::sync::atomic::{AtomicBool, Ordering};
    use temps_test_utils::TestDatabase;

    const OWNER: i32 = 1;

    async fn database() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => {
                db.connection()
                    .execute_unprepared(&format!(
                        "INSERT INTO users (id, name, email) \
                         VALUES ({OWNER}, 'Owner', 'owner@example.com')"
                    ))
                    .await
                    .expect("seed user");
                Some(db)
            }
            // Skipped only without any database to run on; a configured
            // external database that fails to prepare fails the test.
            Err(error)
                if !temps_test_utils::external_database_configured()
                    && !temps_test_utils::docker_available().await =>
            {
                eprintln!("Docker unavailable, skipping pending-removal test: {error}");
                None
            }
            Err(error) => panic!("the test database could not be prepared: {error}"),
        }
    }

    /// A stopped ephemeral sandbox, stopped `stopped_days_ago` days ago.
    async fn insert(db: &TestDatabase, id: i32, status: &str, stopped_days_ago: i32) -> String {
        let public_id = format!("sbx_{id:016x}");
        db.connection()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO sandboxes (id, public_id, name, user_id, status, lifecycle, \
                 backend, timeout_secs, created_at, last_activity_at, expires_at) \
                 VALUES ($1, $2, $3, $4, $5, 'ephemeral', 'docker', 3000, \
                 now() - make_interval(days => $6) - interval '1 hour', \
                 now() - make_interval(days => $6), now() - make_interval(days => $6))",
                [
                    id.into(),
                    public_id.clone().into(),
                    format!("temps-sandbox-{id:016x}").into(),
                    OWNER.into(),
                    status.into(),
                    stopped_days_ago.into(),
                ],
            ))
            .await
            .expect("insert sandbox");
        public_id
    }

    async fn status_of(db: &TestDatabase, public_id: &str) -> String {
        sandboxes::Entity::find()
            .filter(sandboxes::Column::PublicId.eq(public_id))
            .one(db.connection())
            .await
            .expect("query")
            .expect("row")
            .status
    }

    async fn row_of(db: &TestDatabase, public_id: &str) -> sandboxes::Model {
        sandboxes::Entity::find()
            .filter(sandboxes::Column::PublicId.eq(public_id))
            .one(db.connection())
            .await
            .expect("query")
            .expect("row")
    }

    /// Make marking sandbox `id` destroyed fail, as a database write that
    /// fails after the container was removed would.
    async fn refuse_marking_destroyed(db: &TestDatabase, id: i32) {
        db.connection()
            .execute_unprepared(&format!(
                "CREATE FUNCTION refuse_destroyed() RETURNS trigger AS $$ \
                 BEGIN RAISE EXCEPTION 'simulated failure marking sandbox destroyed'; END; \
                 $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_destroyed BEFORE UPDATE ON sandboxes FOR EACH ROW \
                 WHEN (NEW.id = {id} AND NEW.status = 'destroyed') \
                 EXECUTE FUNCTION refuse_destroyed();"
            ))
            .await
            .expect("install the failing trigger");
    }

    async fn allow_marking_destroyed(db: &TestDatabase) {
        db.connection()
            .execute_unprepared(
                "DROP TRIGGER refuse_destroyed ON sandboxes; DROP FUNCTION refuse_destroyed();",
            )
            .await
            .expect("drop the failing trigger");
    }

    async fn worker_node(db: &TestDatabase) -> i32 {
        db.connection()
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
                 labels, capacity) VALUES ('worker-slow', 'x', 'https://127.0.0.1:9', \
                 '10.0.0.9', 'worker', 'online', '{}', '{}') RETURNING id",
            ))
            .await
            .expect("insert node")
            .expect("node id")
            .try_get::<i32>("", "id")
            .expect("id")
    }

    /// A worker that does not answer while `slow` is set (each call outlasts
    /// any test deadline), and answers normally afterwards.
    struct SlowWorker {
        slow: AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::services::registry::SandboxNodeLookup for SlowWorker {
        async fn node_of(
            &self,
            _sandbox_id: i32,
        ) -> Result<Option<i32>, temps_agent_core::error::AgentError> {
            if self.slow.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
            Ok(None)
        }
    }

    /// The removal succeeds, marking the row destroyed fails: the row is
    /// `removal_pending` (not `stopped`), an extension is refused instead
    /// of reporting success, and the next pass marks it destroyed.
    #[tokio::test]
    async fn a_removal_whose_row_could_not_be_marked_is_finished_later() {
        let Some(db) = database().await else {
            return;
        };
        let public_id = insert(&db, 1, "stopped", 30).await;
        refuse_marking_destroyed(&db, 1).await;
        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());

        let destroyed = service
            .destroy_stopped_before(Utc::now() - chrono::Duration::days(7), None)
            .await
            .expect("retention pass");
        assert_eq!(destroyed.destroyed, 0, "{destroyed:?}");
        assert_eq!(destroyed.skipped, 1, "{destroyed:?}");
        assert_eq!(
            status_of(&db, &public_id).await,
            row_status::REMOVAL_PENDING
        );

        let extend = service
            .extend_timeout(&public_id, SandboxCaller::Creator(OWNER), 600)
            .await;
        assert!(
            matches!(
                &extend,
                Err(SandboxError::InvalidState { state, .. }) if state == row_status::REMOVAL_PENDING
            ),
            "an extension must be refused while the removal is pending: {extend:?}"
        );
        let resume = service
            .resume_sandbox(&public_id, SandboxCaller::Creator(OWNER))
            .await;
        assert!(
            matches!(&resume, Err(SandboxError::InvalidState { .. })),
            "{resume:?}"
        );

        // Still failing: the row stays pending, nothing is lost.
        let pass = service.finish_pending_removals().await.expect("pass");
        assert_eq!(
            pass,
            PendingRemovalPass {
                finished: 0,
                still_pending: 1
            }
        );
        assert_eq!(
            status_of(&db, &public_id).await,
            row_status::REMOVAL_PENDING
        );

        allow_marking_destroyed(&db).await;
        let pass = service.finish_pending_removals().await.expect("pass");
        assert_eq!(
            pass,
            PendingRemovalPass {
                finished: 1,
                still_pending: 0
            }
        );
        assert_eq!(status_of(&db, &public_id).await, row_status::DESTROYED);
        assert_eq!(
            service.finish_pending_removals().await.expect("pass"),
            PendingRemovalPass::default()
        );
    }

    /// The worker does not answer within the retention's deadline (its
    /// removal may still land later): the row is `removal_pending`, an
    /// extension is refused and does not take the sandbox out of reach, and
    /// once the worker answers the next pass marks it destroyed.
    #[tokio::test]
    async fn a_removal_that_timed_out_on_a_worker_is_finished_later() {
        let Some(db) = database().await else {
            return;
        };
        let worker = worker_node(&db).await;
        let public_id = insert(&db, 2, "stopped", 30).await;
        db.connection()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE sandboxes SET node_id = $1 WHERE id = 2",
                [worker.into()],
            ))
            .await
            .expect("place on the worker");
        let lookup = Arc::new(SlowWorker {
            slow: AtomicBool::new(true),
        });
        let service = super::super::tests::preview_test_service_with_db_and_nodes(
            db.connection_arc(),
            lookup.clone(),
        );
        let stopped_at = row_of(&db, &public_id).await.last_activity_at;

        let outcome = service
            .destroy_row(
                row_of(&db, &public_id).await,
                false,
                DestroyMode::Retention {
                    worker_deadline: std::time::Duration::from_millis(50),
                },
            )
            .await;
        assert!(
            matches!(outcome, Err(SandboxError::NodeUnreachable { .. })),
            "{outcome:?}"
        );
        assert_eq!(
            status_of(&db, &public_id).await,
            row_status::REMOVAL_PENDING
        );

        let extend = service
            .extend_timeout(&public_id, SandboxCaller::Creator(OWNER), 600)
            .await;
        assert!(
            matches!(&extend, Err(SandboxError::InvalidState { .. })),
            "{extend:?}"
        );
        assert_eq!(
            row_of(&db, &public_id).await.last_activity_at,
            stopped_at,
            "a refused extension must not reset the sandbox's activity"
        );

        // The worker answers again (its removal may have landed meanwhile;
        // removing again is a no-op): the next pass finishes the row.
        lookup.slow.store(false, Ordering::SeqCst);
        let pass = service.finish_pending_removals().await.expect("pass");
        assert_eq!(
            pass,
            PendingRemovalPass {
                finished: 1,
                still_pending: 0
            }
        );
        assert_eq!(status_of(&db, &public_id).await, row_status::DESTROYED);
    }

    /// A user's delete goes through the same state: a delete whose row
    /// could not be marked leaves it `removal_pending` (refused for
    /// everything but another delete), and deleting again finishes it.
    #[tokio::test]
    async fn a_user_delete_goes_through_removal_pending() {
        let Some(db) = database().await else {
            return;
        };
        let public_id = insert(&db, 3, "running", 0).await;
        refuse_marking_destroyed(&db, 3).await;
        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());

        let first = service
            .destroy_sandbox(&public_id, SandboxCaller::Creator(OWNER))
            .await;
        assert!(first.is_err(), "the row could not be marked: {first:?}");
        assert_eq!(
            status_of(&db, &public_id).await,
            row_status::REMOVAL_PENDING
        );

        let exec = service
            .resolve_for(
                &public_id,
                SandboxCaller::Creator(OWNER),
                SandboxAction::Exec,
            )
            .await;
        assert!(
            matches!(&exec, Err(SandboxError::InvalidState { state, .. }) if state == row_status::REMOVAL_PENDING),
            "{exec:?}"
        );

        allow_marking_destroyed(&db).await;
        service
            .destroy_sandbox(&public_id, SandboxCaller::Creator(OWNER))
            .await
            .expect("deleting again finishes the removal");
        assert_eq!(status_of(&db, &public_id).await, row_status::DESTROYED);
    }

    /// A node eviction goes through the same state: an evicted sandbox whose
    /// row could not be marked is reported failed and left
    /// `removal_pending`, and the next pass finishes it.
    #[tokio::test]
    async fn a_node_eviction_goes_through_removal_pending() {
        let Some(db) = database().await else {
            return;
        };
        let worker = worker_node(&db).await;
        let evicted = insert(&db, 4, "running", 0).await;
        let marked = insert(&db, 5, "stopped", 0).await;
        db.connection()
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE sandboxes SET node_id = $1",
                [worker.into()],
            ))
            .await
            .expect("place on the worker");
        refuse_marking_destroyed(&db, 4).await;
        let service = super::super::tests::preview_test_service_with_db_and_nodes(
            db.connection_arc(),
            Arc::new(SlowWorker {
                slow: AtomicBool::new(false),
            }),
        );

        let eviction = service
            .evict_node(&worker.to_string())
            .await
            .expect("eviction");
        assert_eq!(eviction.failed.len(), 1, "{eviction:?}");
        assert_eq!(status_of(&db, &evicted).await, row_status::REMOVAL_PENDING);
        assert_eq!(status_of(&db, &marked).await, row_status::DESTROYED);

        allow_marking_destroyed(&db).await;
        let pass = service.finish_pending_removals().await.expect("pass");
        assert_eq!(
            pass,
            PendingRemovalPass {
                finished: 1,
                still_pending: 0
            }
        );
        assert_eq!(status_of(&db, &evicted).await, row_status::DESTROYED);
    }
}
