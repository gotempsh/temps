// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The step every deployment passes from `pending` to `running`.
//!
//! A rollback passes it only once nothing holds it any more: a second person
//! has approved it where one is needed, and an optional deployment gate let it
//! through. This is therefore where it stops the image source of its
//! environment (ADR-140 D13), in the same transaction: a rollback that is
//! refused or still waits leaves the source as it is, and one that runs has no
//! moment in which an update may be deployed over it. Before it is admitted,
//! a rollback that exists holds the updates back like any other deployment on
//! its way (`environment_image_sources::deployment_hold`).

use sea_orm::sea_query::{Expr, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect, TransactionTrait,
};
use temps_core::{AuditLogger, AuditOperation, AuditResult};
use temps_database::DbConnection;
use temps_entities::{deployments, environment_image_sources, environments, projects};
use tracing::{error, info};

use super::{JobProcessorError, JobProcessorService};

/// Temps paused an environment's image source because the environment was
/// rolled back. It has no actor: nobody asked for the pause. Who rolled back
/// is in the rollback's own entry.
#[derive(Debug, Clone, serde::Serialize)]
struct ImageSourcePausedForRollbackAudit {
    project_id: i32,
    environment_id: i32,
    source_id: i32,
    /// The deployment that rolls the environment back.
    rollback_deployment_id: i32,
    /// The deployment the environment is rolled back to.
    target_deployment_id: Option<i32>,
}

impl AuditOperation for ImageSourcePausedForRollbackAudit {
    fn operation_type(&self) -> String {
        "IMAGE_SOURCE_PAUSED_FOR_ROLLBACK".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        "temps-image-automation"
    }

    fn serialize(&self) -> AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

impl JobProcessorService {
    /// Atomically admit a pending deployment only while both owners are active.
    ///
    /// Admitting a rollback also stops the image source of its environment,
    /// and says so in `audit` when that paused the source. When the source
    /// cannot be stopped, the rollback is not admitted.
    pub(crate) async fn try_admit_deployment(
        db: &DbConnection,
        audit: Option<&dyn AuditLogger>,
        deployment_id: i32,
    ) -> Result<bool, JobProcessorError> {
        let failed = |error: DbErr| {
            JobProcessorError::DatabaseError(format!("admit deployment {deployment_id}: {error}"))
        };
        let rollback = deployments::Entity::find_by_id(deployment_id)
            .one(db)
            .await
            .map_err(failed)?
            .filter(|deployment| {
                deployment
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.is_rollback)
            });
        let admitted = match rollback {
            Some(rollback) => admit_rollback(db, audit, rollback).await,
            None => admit(db, deployment_id).await,
        }
        .map_err(failed)?;

        if !admitted {
            // A deployment may be inserted after deletion took its cancellation
            // snapshot. Do not leave that denied row pending forever.
            deployments::Entity::update_many()
                .col_expr(deployments::Column::State, Expr::value("cancelled"))
                .col_expr(
                    deployments::Column::CancelledReason,
                    Expr::value("Deployment owner is being deleted"),
                )
                .col_expr(
                    deployments::Column::FinishedAt,
                    Expr::value(chrono::Utc::now()),
                )
                .col_expr(
                    deployments::Column::UpdatedAt,
                    Expr::value(chrono::Utc::now()),
                )
                .filter(deployments::Column::Id.eq(deployment_id))
                .filter(deployments::Column::State.eq("pending"))
                .exec(db)
                .await
                .map_err(failed)?;
            crate::services::job_tracker::close_pending_jobs_of_ended_deployment(
                db,
                deployment_id,
                "The deployment ended before it was admitted to run",
            )
            .await
            .map_err(failed)?;
        }

        Ok(admitted)
    }
}

/// `pending` to `running`, unless the deployment is no longer pending or its
/// project or environment is being deleted.
async fn admit<C: ConnectionTrait>(connection: &C, deployment_id: i32) -> Result<bool, DbErr> {
    let active_projects = Query::select()
        .column(projects::Column::Id)
        .from(projects::Entity)
        .and_where(projects::Column::IsDeleted.eq(false))
        .to_owned();
    let active_environments = Query::select()
        .column(environments::Column::Id)
        .from(environments::Entity)
        .and_where(environments::Column::DeletedAt.is_null())
        .to_owned();
    let admitted_at = chrono::Utc::now();

    let result = deployments::Entity::update_many()
        .col_expr(deployments::Column::State, Expr::value("running"))
        .col_expr(deployments::Column::StartedAt, Expr::value(admitted_at))
        .col_expr(deployments::Column::UpdatedAt, Expr::value(admitted_at))
        .filter(deployments::Column::Id.eq(deployment_id))
        .filter(deployments::Column::State.eq("pending"))
        .filter(deployments::Column::ProjectId.in_subquery(active_projects))
        .filter(deployments::Column::EnvironmentId.in_subquery(active_environments))
        .exec(connection)
        .await?;
    Ok(result.rows_affected == 1)
}

/// Admit `rollback` and stop the environment's image source as one change.
async fn admit_rollback(
    db: &DbConnection,
    audit: Option<&dyn AuditLogger>,
    rollback: deployments::Model,
) -> Result<bool, DbErr> {
    let (project_id, environment_id) = (rollback.project_id, rollback.environment_id);
    let transaction = db.begin().await?;
    // The environment first, then the deployment, then the source: the order
    // of everything else that locks more than one of them. An update that is
    // being created now holds this lock, and the source is stopped after it.
    environments::Entity::find_by_id(environment_id)
        .lock_exclusive()
        .one(&transaction)
        .await?;
    if !admit(&transaction, rollback.id).await? {
        transaction.rollback().await?;
        return Ok(false);
    }
    let paused =
        environment_image_sources::stop_for_rollback(&transaction, project_id, environment_id)
            .await?;
    transaction.commit().await?;

    let Some(source_id) = paused else {
        return Ok(true);
    };
    let entry = ImageSourcePausedForRollbackAudit {
        project_id,
        environment_id,
        source_id,
        rollback_deployment_id: rollback.id,
        target_deployment_id: rollback
            .metadata
            .and_then(|metadata| metadata.rolled_back_from_id),
    };
    info!(
        project_id,
        environment_id,
        source_id,
        rollback_deployment_id = entry.rollback_deployment_id,
        target_deployment_id = ?entry.target_deployment_id,
        "Paused the environment's image source for a rollback"
    );
    if let Some(audit) = audit {
        if let Err(error) = audit.create_audit_log(&entry).await {
            error!(
                project_id,
                environment_id,
                source_id,
                rollback_deployment_id = entry.rollback_deployment_id,
                %error,
                "Failed to create the audit log for an image source paused for a rollback"
            );
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use sea_orm::{ActiveModelTrait, Set};
    use temps_entities::environment_image_sources as sources;
    use temps_test_utils::TestDatabase;

    use super::*;
    use crate::services::workflow_execution_service::tests as executor_tests;

    #[derive(Default)]
    struct Entries(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl AuditLogger for Entries {
        async fn create_audit_log(&self, operation: &dyn AuditOperation) -> AuditResult<()> {
            self.0.lock().unwrap().push(format!(
                "{} {}",
                operation.operation_type(),
                operation.serialize()?
            ));
            Ok(())
        }
    }

    /// A gate that holds everything until somebody says otherwise.
    struct Gate {
        open: bool,
    }

    #[async_trait::async_trait]
    impl temps_core::DeploymentGate for Gate {
        async fn check(
            &self,
            _project_id: i32,
            _environment_name: &str,
            _deployment_id: &str,
        ) -> Result<temps_core::GateDecision, Box<dyn std::error::Error + Send + Sync>> {
            Ok(if self.open {
                temps_core::GateDecision::Allow
            } else {
                temps_core::GateDecision::Block {
                    reason: "held by the test".to_string(),
                }
            })
        }
    }

    struct Followed {
        _test: TestDatabase,
        db: Arc<DbConnection>,
        source: sources::Model,
        /// A pending deployment of the followed environment.
        deployment: deployments::Model,
    }

    /// A protected environment that follows an image, with one attempt on its
    /// way, and a pending deployment of it. `None` (after saying so) when no
    /// database can be started here.
    async fn followed(is_rollback: bool) -> Option<Followed> {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping: no database is available (Docker is not running)");
            return None;
        }
        let test = TestDatabase::with_migrations()
            .await
            .expect("migrated test database");
        let db = test.connection_arc();
        db.execute_unprepared(
            "INSERT INTO projects(id, name, repo_name, repo_owner, directory, main_branch, preset, \
                 slug, created_at, updated_at) \
             VALUES (61, 'Shop', 'repo', 'owner', '/', 'main', 'dockerfile', 'shop', now(), now()); \
             INSERT INTO environments(id, name, slug, subdomain, host, upstreams, project_id, \
                 protected, created_at, updated_at) \
             VALUES (62, 'qa', 'qa', 'shop-qa', '', '[]', 61, true, now(), now())",
        )
        .await
        .expect("seed project and environment");
        let source = sources::ActiveModel {
            project_id: Set(61),
            environment_id: Set(62),
            registry_host: Set("ghcr.io".to_string()),
            repository: Set("org/app".to_string()),
            policy: Set("tag".to_string()),
            tag: Set(Some("latest".to_string())),
            claim_seq: Set(4),
            last_attempt_seq: Set(Some(4)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("image source");
        let now = chrono::Utc::now();
        let deployment = deployments::ActiveModel {
            project_id: Set(61),
            environment_id: Set(62),
            slug: Set("shop-1".to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(deployments::DeploymentMetadata {
                is_rollback,
                rolled_back_from_id: is_rollback.then_some(41),
                ..Default::default()
            })),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("pending deployment");
        Some(Followed {
            _test: test,
            db,
            source,
            deployment,
        })
    }

    impl Followed {
        async fn source_now(&self) -> sources::Model {
            sources::Entity::find_by_id(self.source.id)
                .one(self.db.as_ref())
                .await
                .expect("load the source")
                .expect("the source exists")
        }

        async fn state_now(&self) -> String {
            deployments::Entity::find_by_id(self.deployment.id)
                .one(self.db.as_ref())
                .await
                .expect("load the deployment")
                .expect("the deployment exists")
                .state
        }
    }

    /// A rollback that a gate holds has not rolled anything back: the source
    /// keeps its attempt and is not paused. When the gate opens, the rollback
    /// is admitted and the source is stopped, which the audit log says once.
    #[tokio::test]
    async fn a_rollback_stops_the_image_source_when_its_gate_opens_and_not_before() {
        let Some(followed) = followed(true).await else {
            return;
        };
        let executor = executor_tests::service_with_docker_handle(
            followed.db.clone(),
            executor_tests::disabled_docker_handle(),
        )
        .await
        .expect("executor");
        let entries = Arc::new(Entries::default());
        executor.set_audit_logger(entries.clone());
        let executor = Arc::new(executor);

        for open in [false, true] {
            let gate: Arc<dyn temps_core::DeploymentGate> = Arc::new(Gate { open });
            // What the workflow then makes of a deployment without jobs is
            // not what is tested here.
            let _ = JobProcessorService::gate_check_then_run(
                &followed.db,
                &executor,
                &Some(gate),
                61,
                "qa",
                followed.deployment.id,
            )
            .await;

            if !open {
                assert_eq!(followed.state_now().await, "pending");
                assert_eq!(followed.source_now().await, followed.source);
                assert!(entries.0.lock().unwrap().is_empty());
            }
        }

        assert_ne!(followed.state_now().await, "pending");
        let stopped = followed.source_now().await;
        assert!(stopped.paused);
        assert_eq!(stopped.last_attempt_seq, None);
        assert_eq!(stopped.claim_seq, followed.source.claim_seq + 1);
        let entries = entries.0.lock().unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert!(entries[0].starts_with("IMAGE_SOURCE_PAUSED_FOR_ROLLBACK "));
        for part in [
            format!(r#""rollback_deployment_id":{}"#, followed.deployment.id),
            r#""target_deployment_id":41"#.to_string(),
        ] {
            assert!(entries[0].contains(&part), "{entries:?}");
        }
    }

    /// A rollback that was cancelled while it waited, and one whose source
    /// cannot be stopped, change nothing: neither runs.
    #[tokio::test]
    async fn a_rollback_that_is_not_admitted_leaves_the_image_source_alone() {
        let Some(followed) = followed(true).await else {
            return;
        };
        followed
            .db
            .execute_unprepared(
                "CREATE FUNCTION refuse_stop() RETURNS trigger LANGUAGE plpgsql AS \
                     $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$; \
                 CREATE TRIGGER refuse_stop BEFORE UPDATE ON environment_image_sources \
                     FOR EACH ROW EXECUTE FUNCTION refuse_stop()",
            )
            .await
            .expect("make the source refuse writes");
        let refused = JobProcessorService::try_admit_deployment(
            followed.db.as_ref(),
            None,
            followed.deployment.id,
        )
        .await;
        assert!(
            matches!(&refused, Err(JobProcessorError::DatabaseError(reason))
                if reason.contains(&format!("admit deployment {}", followed.deployment.id))),
            "{refused:?}"
        );
        assert_eq!(followed.state_now().await, "pending");

        followed
            .db
            .execute_unprepared(
                "DROP TRIGGER refuse_stop ON environment_image_sources; \
                 UPDATE deployments SET state = 'cancelled'",
            )
            .await
            .expect("cancel the rollback");
        let admitted = JobProcessorService::try_admit_deployment(
            followed.db.as_ref(),
            None,
            followed.deployment.id,
        )
        .await
        .expect("a cancelled deployment is no error");
        assert!(!admitted);
        assert_eq!(followed.source_now().await, followed.source);
    }

    #[tokio::test]
    async fn a_deployment_that_is_no_rollback_leaves_the_image_source_alone() {
        let Some(followed) = followed(false).await else {
            return;
        };
        let admitted = JobProcessorService::try_admit_deployment(
            followed.db.as_ref(),
            None,
            followed.deployment.id,
        )
        .await
        .expect("admitted");
        assert!(admitted);
        assert_eq!(followed.state_now().await, "running");
        assert_eq!(followed.source_now().await, followed.source);
    }
}
