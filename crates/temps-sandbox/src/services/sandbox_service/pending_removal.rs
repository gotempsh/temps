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
use sea_orm::{Condition, QueryOrder, QuerySelect};

/// Most pending removals one pass retries, so a worker that is down cannot
/// hold the loop for long. The rest wait for the next pass.
pub(crate) const PENDING_REMOVAL_BATCH: u64 = 25;

/// How long retrying one removal on a worker may take.
const PENDING_REMOVAL_WORKER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Where a pass over pending removals starts: after the
/// `(last_activity_at, id)` of the last row the previous pass listed, or from
/// the oldest when `None`.
pub type PendingRemovalCursor = Option<(chrono::DateTime<Utc>, i32)>;

/// What one pass over pending removals did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingRemovalPass {
    /// Rows whose container was confirmed gone and that are now destroyed.
    pub finished: usize,
    /// Rows left `removal_pending` for a later pass: their node did not
    /// answer, the removal failed, or marking the row failed again.
    pub still_pending: usize,
    /// Where the next pass starts. Set after a full batch, so rows that keep
    /// failing (a worker that is down) cannot fill every batch and keep
    /// newer ones from ever being retried; `None` once the end was reached,
    /// so the next pass starts from the oldest again.
    pub resume_after: PendingRemovalCursor,
}

/// Where the pass after one that listed `rows` starts.
fn next_cursor(rows: &[sandboxes::Model]) -> PendingRemovalCursor {
    if u64::try_from(rows.len()).unwrap_or(u64::MAX) < PENDING_REMOVAL_BATCH {
        return None;
    }
    rows.last().map(|row| (row.last_activity_at, row.id))
}

impl SandboxService {
    /// Retry the removal of up to [`PENDING_REMOVAL_BATCH`] rows left
    /// `removal_pending`, oldest first starting after `after`, and mark
    /// destroyed each one whose container is confirmed gone. Agent-run
    /// sandboxes are left to their run, which never uses this state.
    pub async fn finish_pending_removals(
        &self,
        after: PendingRemovalCursor,
    ) -> Result<PendingRemovalPass, SandboxError> {
        let query = sandboxes::Entity::find()
            .filter(sandboxes::Column::Status.eq(row_status::REMOVAL_PENDING))
            .filter(sandboxes::Column::AgentRunId.is_null());
        let query = match after {
            Some((at, id)) => query.filter(
                Condition::any()
                    .add(sandboxes::Column::LastActivityAt.gt(at))
                    .add(
                        Condition::all()
                            .add(sandboxes::Column::LastActivityAt.eq(at))
                            .add(sandboxes::Column::Id.gt(id)),
                    ),
            ),
            None => query,
        };
        let rows = query
            .order_by_asc(sandboxes::Column::LastActivityAt)
            .order_by_asc(sandboxes::Column::Id)
            .limit(PENDING_REMOVAL_BATCH)
            .all(self.db.as_ref())
            .await?;
        let mut pass = PendingRemovalPass {
            resume_after: next_cursor(&rows),
            ..PendingRemovalPass::default()
        };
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
        refuse_marking_destroyed_where(db, &format!("NEW.id = {id}")).await;
    }

    /// Make marking destroyed fail for every sandbox matching `condition`
    /// (on `NEW`).
    async fn refuse_marking_destroyed_where(db: &TestDatabase, condition: &str) {
        db.connection()
            .execute_unprepared(&format!(
                "CREATE FUNCTION refuse_destroyed() RETURNS trigger AS $$ \
                 BEGIN RAISE EXCEPTION 'simulated failure marking sandbox destroyed'; END; \
                 $$ LANGUAGE plpgsql; \
                 CREATE TRIGGER refuse_destroyed BEFORE UPDATE ON sandboxes FOR EACH ROW \
                 WHEN (({condition}) AND NEW.status = 'destroyed') \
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
        let pass = service.finish_pending_removals(None).await.expect("pass");
        assert_eq!(
            pass,
            PendingRemovalPass {
                finished: 0,
                still_pending: 1,
                resume_after: None,
            }
        );
        assert_eq!(
            status_of(&db, &public_id).await,
            row_status::REMOVAL_PENDING
        );

        allow_marking_destroyed(&db).await;
        let pass = service.finish_pending_removals(None).await.expect("pass");
        assert_eq!(
            pass,
            PendingRemovalPass {
                finished: 1,
                still_pending: 0,
                resume_after: None,
            }
        );
        assert_eq!(status_of(&db, &public_id).await, row_status::DESTROYED);
        assert_eq!(
            service.finish_pending_removals(None).await.expect("pass"),
            PendingRemovalPass::default()
        );
    }

    /// `sandbox_destroyed` is reported once, when the row actually becomes
    /// destroyed: not when it goes `removal_pending`, not by the pass that
    /// still cannot finish it, and not again by a later pass.
    #[tokio::test]
    async fn a_pending_removal_is_reported_once_when_it_is_finished() {
        use super::super::telemetry::tests::RecordingReporter;
        let Some(db) = database().await else {
            return;
        };
        let public_id = insert(&db, 1, "stopped", 30).await;
        refuse_marking_destroyed(&db, 1).await;
        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());
        let reporter = std::sync::Arc::new(RecordingReporter::default());
        service.set_telemetry(reporter.clone());

        service
            .destroy_stopped_before(Utc::now() - chrono::Duration::days(7), None)
            .await
            .expect("retention pass");
        assert_eq!(
            status_of(&db, &public_id).await,
            row_status::REMOVAL_PENDING
        );
        service.finish_pending_removals(None).await.expect("pass");
        assert!(
            reporter.events.lock().unwrap().is_empty(),
            "nothing is reported while the row is only removal_pending"
        );

        allow_marking_destroyed(&db).await;
        service.finish_pending_removals(None).await.expect("pass");
        service.finish_pending_removals(None).await.expect("pass");
        assert_eq!(status_of(&db, &public_id).await, row_status::DESTROYED);

        let events = reporter.events.lock().unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].event_type, "sandbox_destroyed");
        assert_eq!(events[0].properties["reason"], "pending_removal");
        assert!(!serde_json::to_string(&events[0])
            .unwrap()
            .contains(&public_id));
    }

    /// A destroy that finishes in one go reports once, with its own reason,
    /// and destroying the same sandbox again reports nothing more.
    #[tokio::test]
    async fn a_destroyed_sandbox_is_reported_once_across_repeated_destroys() {
        use super::super::telemetry::tests::RecordingReporter;
        let Some(db) = database().await else {
            return;
        };
        let public_id = insert(&db, 1, "stopped", 30).await;
        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());
        let reporter = std::sync::Arc::new(RecordingReporter::default());
        service.set_telemetry(reporter.clone());

        service
            .destroy_sandbox(&public_id, SandboxCaller::Creator(OWNER))
            .await
            .expect("destroy");
        assert_eq!(status_of(&db, &public_id).await, row_status::DESTROYED);
        let again = service
            .destroy_sandbox(&public_id, SandboxCaller::Creator(OWNER))
            .await;
        assert!(
            again.is_err(),
            "a destroyed sandbox is not found again: {again:?}"
        );
        // The row itself, destroyed a second time past the access check (as
        // a destroy that loaded it before the first one finished would).
        let row = row_of(&db, &public_id).await;
        let repeated = service
            .destroy_row(
                row,
                false,
                DestroyMode::Single {
                    worker_deadline: std::time::Duration::from_secs(5),
                },
            )
            .await;
        assert!(
            matches!(repeated, Err(SandboxError::NotFound { .. })),
            "{repeated:?}"
        );

        let events = reporter.events.lock().unwrap();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].properties["reason"], "user");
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
        let pass = service.finish_pending_removals(None).await.expect("pass");
        assert_eq!(
            pass,
            PendingRemovalPass {
                finished: 1,
                still_pending: 0,
                resume_after: None,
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
        let pass = service.finish_pending_removals(None).await.expect("pass");
        assert_eq!(
            pass,
            PendingRemovalPass {
                finished: 1,
                still_pending: 0,
                resume_after: None,
            }
        );
        assert_eq!(status_of(&db, &evicted).await, row_status::DESTROYED);
    }

    /// A full batch of removals that keep failing does not keep a newer one
    /// from being retried: the pass after a full batch resumes past it, and
    /// the pass after reaching the end starts from the oldest again.
    #[tokio::test]
    async fn removals_that_keep_failing_do_not_hold_back_newer_ones() {
        let Some(db) = database().await else {
            return;
        };
        let batch = i32::try_from(PENDING_REMOVAL_BATCH).expect("batch fits i32");
        let mut failing = Vec::new();
        for id in 10..10 + batch {
            failing.push(insert(&db, id, row_status::REMOVAL_PENDING, 30).await);
        }
        let newer = insert(&db, 100, row_status::REMOVAL_PENDING, 1).await;
        refuse_marking_destroyed_where(&db, &format!("NEW.id < {}", 10 + batch)).await;
        let service = super::super::tests::preview_test_service_with_db(db.connection_arc());

        let first = service.finish_pending_removals(None).await.expect("pass");
        assert_eq!(first.finished, 0, "{first:?}");
        assert_eq!(first.still_pending, failing.len(), "{first:?}");
        let last = row_of(&db, failing.last().expect("rows")).await;
        assert_eq!(
            first.resume_after,
            Some((last.last_activity_at, last.id)),
            "a full batch must hand the next pass a cursor past it"
        );
        assert_eq!(status_of(&db, &newer).await, row_status::REMOVAL_PENDING);

        let second = service
            .finish_pending_removals(first.resume_after)
            .await
            .expect("pass");
        assert_eq!(
            second,
            PendingRemovalPass {
                finished: 1,
                still_pending: 0,
                resume_after: None,
            }
        );
        assert_eq!(status_of(&db, &newer).await, row_status::DESTROYED);

        // The end was reached: the next pass wraps to the oldest again.
        let third = service
            .finish_pending_removals(second.resume_after)
            .await
            .expect("pass");
        assert_eq!(third.still_pending, failing.len(), "{third:?}");
        for public_id in &failing {
            assert_eq!(status_of(&db, public_id).await, row_status::REMOVAL_PENDING);
        }
    }
}
