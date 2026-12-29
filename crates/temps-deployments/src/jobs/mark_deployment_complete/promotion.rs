// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Running the promotion transaction again when PostgreSQL aborts it.
//!
//! Promoting updates the environment row, and a trigger on it updates that
//! environment's runtime health state and every health assignment of it. The
//! health writers lock the environment first too, so they queue behind a
//! promotion. The rows of the assignments have no common order, though: a
//! statement that updates a batch of them can still close a lock cycle with the
//! trigger, and PostgreSQL then aborts one of the two transactions.

use super::MarkDeploymentCompleteJob;
use crate::workflow::WorkflowError;
use sea_orm::{sqlx, DbErr, RuntimeErr};
use std::time::Duration;
use temps_core::retry::RetryConfig;
use thiserror::Error;

/// Attempts at one promotion, the first included. PostgreSQL waits for its
/// `deadlock_timeout` (a second by default) before it aborts an attempt, so
/// this also bounds how long a promotion can take.
const PROMOTION_MAX_ATTEMPTS: u32 = 4;
const PROMOTION_RETRY_BASE_DELAY: Duration = Duration::from_millis(50);
const PROMOTION_RETRY_MAX_DELAY: Duration = Duration::from_millis(500);

/// Why one attempt at promoting a deployment failed.
#[derive(Debug, Error)]
pub(super) enum PromotionError {
    /// `step` says what was being done, on which deployment and environment.
    #[error("{step}: {source}")]
    Database {
        step: String,
        #[source]
        source: DbErr,
    },
    #[error("Deployment {deployment_id} disappeared before promotion")]
    DeploymentGone { deployment_id: i32 },
    #[error(
        "Environment {environment_id} was deleted before deployment {deployment_id} promotion"
    )]
    EnvironmentDeleted {
        environment_id: i32,
        deployment_id: i32,
    },
}

impl PromotionError {
    pub(super) fn database(step: String, source: DbErr) -> Self {
        Self::Database { step, source }
    }

    /// Whether PostgreSQL rolled the whole transaction back because it lost a
    /// race: a deadlock (`40P01`) or a serialization failure (`40001`). Nothing
    /// of it was stored. A lost connection does not say that: its commit may
    /// have gone through.
    fn is_aborted_transaction(&self) -> bool {
        let Self::Database {
            source:
                DbErr::Exec(RuntimeErr::SqlxError(sqlx::Error::Database(error)))
                | DbErr::Query(RuntimeErr::SqlxError(sqlx::Error::Database(error))),
            ..
        } = self
        else {
            return false;
        };
        matches!(error.code().as_deref(), Some("40P01" | "40001"))
    }
}

impl From<PromotionError> for WorkflowError {
    fn from(error: PromotionError) -> Self {
        WorkflowError::JobExecutionFailed(error.to_string())
    }
}

impl MarkDeploymentCompleteJob {
    /// Select this deployment for routing if it is still the newest running
    /// generation, and say whether it was. See
    /// [`promote_once`](Self::promote_once) for the transaction; an aborted one
    /// is run again from its first read, so a deployment that was cancelled or
    /// superseded in the meantime is not promoted.
    pub(super) async fn promote_if_latest(
        &self,
        deployment_id: i32,
    ) -> Result<bool, WorkflowError> {
        RetryConfig::new(PROMOTION_MAX_ATTEMPTS)
            .with_base_delay(PROMOTION_RETRY_BASE_DELAY)
            .with_max_delay(PROMOTION_RETRY_MAX_DELAY)
            .retry_if(
                || self.promote_once(deployment_id),
                PromotionError::is_aborted_transaction,
            )
            .await
            .map_err(WorkflowError::from)
    }
}

#[cfg(test)]
mod tests {
    //! Promotions that meet another writer of the same rows. Every test runs on a
    //! real PostgreSQL and forces the order in which the locks are taken: it waits
    //! until PostgreSQL reports a session as blocked before it goes on.

    use super::super::teardown_tests::{
        fixture_database_or_skip, insert_container, insert_deployment, make_job, seed_project_env,
        RecordingDeployer,
    };
    use super::*;
    use crate::services::runtime_health::{
        save_revision, EffectiveProbeRevision, RuntimeHealthError, RuntimeHealthPolicy,
        RuntimeHealthService, RuntimeHealthTransportResolver,
    };
    use sea_orm::{
        ActiveModelTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend,
        DatabaseTransaction, EntityTrait, Set, Statement, TransactionTrait,
    };
    use std::sync::Arc;
    use temps_core::DockerHandle;
    use temps_database::DbConnection;
    use temps_entities::{deployments, environments};
    use temps_test_utils::TestDatabase;

    /// Longer than any deadlock timeout below, so a hang fails instead of blocking.
    const TEST_TIMEOUT: Duration = Duration::from_secs(30);

    struct NoWorkers;

    #[async_trait::async_trait]
    impl RuntimeHealthTransportResolver for NoWorkers {
        async fn worker(
            &self,
            node_id: i32,
        ) -> Result<Arc<temps_deployer::remote::RemoteNodeDeployer>, RuntimeHealthError> {
            Err(RuntimeHealthError::Transport {
                node_id: Some(node_id),
            })
        }
    }

    /// An environment that serves `serving` and has uptime to account for, and the
    /// newer `candidate` that is about to be promoted.
    struct Fixture {
        database: TestDatabase,
        db: Arc<DbConnection>,
        /// The name of every session this fixture opens, which tells them from
        /// those of a test running at the same time in the same database.
        sessions: String,
        project_id: i32,
        environment_id: i32,
        serving: i32,
        candidate: i32,
    }

    impl Fixture {
        async fn new() -> Option<Self> {
            let database = fixture_database_or_skip().await?;
            let sessions = format!("promotion-{}", uuid::Uuid::new_v4().simple());
            let db = pool(&database, &sessions, "").await;
            let (project, environment) = seed_project_env(&db).await;
            let serving =
                insert_deployment(&db, project.id, environment.id, "serving", "completed").await;
            insert_container(&db, serving.id, "serving-container").await;
            let mut active: environments::ActiveModel = environment.clone().into();
            active.current_deployment_id = Set(Some(serving.id));
            active.update(db.as_ref()).await.unwrap();
            save_revision(
                db.as_ref(),
                project.id,
                environment.id,
                serving.id,
                EffectiveProbeRevision::resolve(&Default::default(), None, None, "automatic", 1),
            )
            .await
            .unwrap();
            // Five healthy minutes nobody has accounted for yet: the next writer
            // stores them in `runtime_health_buckets`, whose foreign key locks the
            // environment.
            db.execute(sql(
                "INSERT INTO runtime_health_environments(environment_id,revision_id,state,valid_until,accounted_at) SELECT environment_id,id,'healthy',clock_timestamp()+interval '1 hour',clock_timestamp()-interval '5 minutes' FROM runtime_health_revisions WHERE deployment_id=$1",
                [serving.id.into()],
            ))
            .await
            .unwrap();
            let candidate =
                insert_deployment(&db, project.id, environment.id, "candidate", "running").await;
            Some(Self {
                database,
                db,
                sessions,
                project_id: project.id,
                environment_id: environment.id,
                serving: serving.id,
                candidate: candidate.id,
            })
        }

        /// A pool whose sessions look for a deadlock after `deadlock_timeout` of
        /// waiting. PostgreSQL looks once per wait and aborts the session that
        /// finds one, so this decides which side of a cycle loses. `None` when
        /// the test role may not set it, which takes a superuser or a grant.
        async fn pool(&self, deadlock_timeout: &str) -> Option<Arc<DbConnection>> {
            let allowed: bool = self
                .db
                .query_one(sql(
                    "SELECT has_parameter_privilege('deadlock_timeout','SET') AS allowed",
                    [],
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get("", "allowed")
                .unwrap();
            if !allowed {
                println!("The test role may not set deadlock_timeout, skipping");
                return None;
            }
            let setting = format!(" -c deadlock_timeout={deadlock_timeout}");
            Some(pool(&self.database, &self.sessions, &setting).await)
        }

        fn job(&self, db: Arc<DbConnection>) -> MarkDeploymentCompleteJob {
            make_job(db, self.candidate, Arc::new(RecordingDeployer::new()))
        }

        fn health(&self) -> RuntimeHealthService {
            RuntimeHealthService::new(
                self.db.clone(),
                Arc::new(NoWorkers),
                Arc::new(DockerHandle::disabled("control-plane", "not used here")),
            )
        }

        /// Wait until `count` sessions of this fixture wait for a lock.
        async fn wait_for_blocked(&self, count: i64) {
            tokio::time::timeout(TEST_TIMEOUT, async {
                loop {
                    let blocked: i64 = self
                        .db
                        .query_one(sql(
                            "SELECT COUNT(*)::bigint AS blocked FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock'",
                            [self.sessions.clone().into()],
                        ))
                        .await
                        .unwrap()
                        .unwrap()
                        .try_get("", "blocked")
                        .unwrap();
                    if blocked == count {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("never saw {count} blocked session(s)"));
        }

        /// Hold the candidate's row, which stops a promotion right after it locked
        /// the environment.
        async fn hold_candidate(&self, db: &DbConnection) -> DatabaseTransaction {
            let transaction = db.begin().await.unwrap();
            transaction
                .execute(sql(
                    "SELECT id FROM deployments WHERE id=$1 FOR UPDATE",
                    [self.candidate.into()],
                ))
                .await
                .unwrap();
            transaction
        }

        async fn current_deployment(&self) -> Option<i32> {
            environments::Entity::find_by_id(self.environment_id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .current_deployment_id
        }

        /// Make every update of `current_deployment_id` count itself, and fail with
        /// `sqlstate` for the first `failures` of them. The count is a sequence, so
        /// a rolled back attempt stays counted.
        async fn fail_promotions(&self, sqlstate: &str, failures: u32) {
            self.db
                .execute_unprepared(&format!(
                    "CREATE SEQUENCE promotion_attempts; \
                     CREATE FUNCTION abort_promotion() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                      IF nextval('promotion_attempts') <= {failures} THEN \
                       RAISE EXCEPTION 'forced failure' USING ERRCODE='{sqlstate}'; \
                      END IF; RETURN NEW; END $$; \
                     CREATE TRIGGER abort_promotion BEFORE UPDATE OF current_deployment_id \
                      ON environments FOR EACH ROW EXECUTE FUNCTION abort_promotion();"
                ))
                .await
                .unwrap();
        }

        async fn attempts(&self) -> i64 {
            self.db
                .query_one(sql(
                    "SELECT CASE WHEN is_called THEN last_value ELSE 0 END AS attempts FROM promotion_attempts",
                    [],
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get("", "attempts")
                .unwrap()
        }
    }

    /// A pool whose sessions are called `sessions`, with `settings` added to the
    /// server options of the database's URL.
    async fn pool(database: &TestDatabase, sessions: &str, settings: &str) -> Arc<DbConnection> {
        let mut options = ConnectOptions::new(format!(
            "{}{settings}&application_name={sessions}",
            database.database_url
        ));
        options.max_connections(4).sqlx_logging(false);
        Arc::new(Database::connect(options).await.expect("connect a pool"))
    }

    fn sql<const N: usize>(query: &str, values: [sea_orm::Value; N]) -> Statement {
        Statement::from_sql_and_values(DatabaseBackend::Postgres, query, values)
    }

    /// Run one promotion attempt and `writer`, a health writer, so that the writer
    /// starts while the promotion holds the environment and has not reached the
    /// health state yet. Neither may be aborted, so the promotion is a single
    /// attempt: a retry would hide a deadlock.
    async fn promotes_while<F>(f: &Fixture, writer: F)
    where
        F: std::future::Future<Output = Result<(), RuntimeHealthError>> + Send + 'static,
    {
        let held = f.hold_candidate(&f.db).await;
        let job = f.job(f.db.clone());
        let candidate = f.candidate;
        let promotion = tokio::spawn(async move { job.promote_once(candidate).await });
        f.wait_for_blocked(1).await;
        let writer = tokio::spawn(writer);
        f.wait_for_blocked(2).await;
        held.commit().await.unwrap();

        let (promoted, written) = tokio::time::timeout(TEST_TIMEOUT, async {
            (promotion.await.unwrap(), writer.await.unwrap())
        })
        .await
        .expect("both transactions finish");
        assert!(promoted.expect("the promotion is not aborted"));
        written.expect("the health write is not aborted");
        assert_eq!(f.current_deployment().await, Some(f.candidate));
    }

    #[tokio::test]
    async fn a_promotion_and_the_uptime_accounting_do_not_deadlock() {
        let Some(f) = Fixture::new().await else {
            return;
        };
        let health = f.health();
        let environment_id = f.environment_id;
        promotes_while(&f, async move {
            health.account_environment_as_leader(environment_id).await
        })
        .await;
    }

    #[tokio::test]
    async fn a_promotion_and_a_health_policy_change_do_not_deadlock() {
        let Some(f) = Fixture::new().await else {
            return;
        };
        let health = f.health();
        let (project_id, environment_id) = (f.project_id, f.environment_id);
        promotes_while(&f, async move {
            health
                .update_policy(
                    project_id,
                    environment_id,
                    RuntimeHealthPolicy {
                        enabled: true,
                        paused: true,
                        required_healthy: None,
                    },
                )
                .await
        })
        .await;
    }

    /// The other transaction of a real deadlock cancels the deployment. The
    /// promotion loses, and its next attempt has to see the cancellation.
    #[tokio::test]
    async fn a_promotion_aborted_by_a_deadlock_checks_the_deployment_again() {
        let Some(f) = Fixture::new().await else {
            return;
        };
        // The promotion looks for a deadlock two seconds into its wait, which
        // leaves the test that long to close the cycle. The other side never looks.
        let Some(promoting) = f.pool("2s").await else {
            return;
        };
        let Some(cancelling) = f.pool("1h").await else {
            return;
        };
        let cancel = cancelling.begin().await.unwrap();
        cancel
            .execute(sql(
                "UPDATE deployments SET state='cancelled' WHERE id=$1",
                [f.candidate.into()],
            ))
            .await
            .unwrap();
        let job = f.job(promoting);
        let candidate = f.candidate;
        let promotion = tokio::spawn(async move { job.promote_if_latest(candidate).await });
        f.wait_for_blocked(1).await;
        // Closes the cycle. It gets the environment once the promotion is aborted.
        tokio::time::timeout(
            TEST_TIMEOUT,
            cancel.execute(sql(
                "SELECT id FROM environments WHERE id=$1 FOR UPDATE",
                [f.environment_id.into()],
            )),
        )
        .await
        .expect("the promotion is aborted")
        .expect("the cancellation is not");
        cancel.commit().await.unwrap();

        let promoted = tokio::time::timeout(TEST_TIMEOUT, promotion)
            .await
            .expect("the promotion ends")
            .unwrap()
            .expect("the aborted promotion is run again");
        assert!(!promoted, "a cancelled deployment must not take the route");
        assert_eq!(f.current_deployment().await, Some(f.serving));
    }

    /// A batch update of health assignments takes them in no particular order, so
    /// it can hold one the promotion's trigger needs and wait for another the
    /// trigger already updated. Here it waits for the health state instead, which
    /// the trigger updates first.
    #[tokio::test]
    async fn a_promotion_aborted_by_a_health_assignment_writer_is_run_again() {
        let Some(f) = Fixture::new().await else {
            return;
        };
        let Some(promoting) = f.pool("2s").await else {
            return;
        };
        let Some(writing) = f.pool("1h").await else {
            return;
        };
        let writer = writing.begin().await.unwrap();
        writer
            .execute_unprepared("UPDATE runtime_health_assignments SET renewal=renewal+1")
            .await
            .unwrap();
        let job = f.job(promoting);
        let candidate = f.candidate;
        let promotion = tokio::spawn(async move { job.promote_if_latest(candidate).await });
        f.wait_for_blocked(1).await;
        tokio::time::timeout(
            TEST_TIMEOUT,
            writer.execute_unprepared("SELECT 1 FROM runtime_health_environments FOR UPDATE"),
        )
        .await
        .expect("the promotion is aborted")
        .expect("the health writer is not");
        writer.commit().await.unwrap();

        assert!(tokio::time::timeout(TEST_TIMEOUT, promotion)
            .await
            .expect("the promotion ends")
            .unwrap()
            .expect("the aborted promotion is run again"));
        assert_eq!(f.current_deployment().await, Some(f.candidate));
    }

    #[tokio::test]
    async fn deadlocks_and_serialization_failures_are_retried() {
        for sqlstate in ["40P01", "40001"] {
            let Some(f) = Fixture::new().await else {
                return;
            };
            f.fail_promotions(sqlstate, 2).await;
            assert!(f
                .job(f.db.clone())
                .promote_if_latest(f.candidate)
                .await
                .unwrap_or_else(|error| panic!("{sqlstate} is retried: {error}")));
            assert_eq!(f.attempts().await, 3, "{sqlstate}");
            assert_eq!(f.current_deployment().await, Some(f.candidate));
        }
    }

    #[tokio::test]
    async fn an_attempt_that_keeps_being_aborted_gives_up() {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.fail_promotions("40P01", u32::MAX).await;
        let error = f
            .job(f.db.clone())
            .promote_if_latest(f.candidate)
            .await
            .expect_err("the attempts are bounded")
            .to_string();
        assert!(
            error.contains(&format!("Failed to promote deployment {}", f.candidate)),
            "{error}"
        );
        assert_eq!(f.attempts().await, i64::from(PROMOTION_MAX_ATTEMPTS));
        assert_eq!(f.current_deployment().await, Some(f.serving));
        let candidate = deployments::Entity::find_by_id(f.candidate)
            .one(f.db.as_ref())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(candidate.state, "running", "nothing was stored");
    }

    #[tokio::test]
    async fn any_other_database_error_fails_the_promotion_at_once() {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.fail_promotions("23514", u32::MAX).await;
        f.job(f.db.clone())
            .promote_if_latest(f.candidate)
            .await
            .expect_err("a constraint violation is not transient");
        assert_eq!(f.attempts().await, 1);
    }
}
