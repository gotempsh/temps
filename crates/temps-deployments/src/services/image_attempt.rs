// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a deployment that an image-source scan asked for (ADR-140) may
//! still be created.
//!
//! The request travels through a queue, so it can arrive late, twice, or
//! after the operator changed their mind. It names the attempt it belongs to
//! (`ImageAutomationTrigger::attempt`), and the deployment is created only
//! while that is still the source's latest attempt. Everything here runs in
//! the transaction that creates the deployment, after the environment's row
//! is locked, and locks the source's row too: the scanner records a newer
//! attempt with an update of that row, so it waits for this transaction and
//! then sees the deployment it created.
//!
//! An attempt is settled (never sent again) once its deployment is planned,
//! not when the row is created: a control plane that stops in between, before
//! the first job is written or after only some are, leaves a `pending`
//! deployment nothing will ever run, and the request that comes again must be
//! able to replace it. Settled is therefore also the record that planning
//! finished.

use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect,
};
use temps_core::ImageAutomationTrigger;
use temps_entities::{deployments, environment_image_sources as sources, environments};
use tracing::warn;

use super::job_processor::{
    is_restart_interrupted_durable_deployment, DeploymentDuplicateKey, JobProcessorError,
};
use super::services::{refuse_unasked, DeploymentInsertError};

/// Deployments that mean a later request already took effect: at work,
/// finished well, or paused by the operator.
const SUPERSEDING_STATES: [&str; 8] = [
    "pending",
    "running",
    "deploying",
    "built",
    "ready",
    "completed",
    "deployed",
    "paused",
];

/// How long a new deployment may stay unplanned before it counts as left
/// behind. Planning writes a handful of rows right after the deployment's own,
/// so a `pending` deployment this old whose attempt is still not settled was
/// cut off in between, and is not one that another delivery is still planning.
const PLANNING_GRACE: chrono::Duration = chrono::Duration::minutes(2);

/// What makes two deliveries of a queued image job the same request.
///
/// What a scan asked for is created once per attempt and only while the
/// attempt is the source's latest. A failover recovery names the deployment
/// it recovers and is deduplicated as before, even when that deployment came
/// from a scan; so is every job without an image trigger.
pub(super) fn duplicate_key(
    job: &temps_core::DeployImageRequestedJob,
    durable_job_id: Option<uuid::Uuid>,
) -> DeploymentDuplicateKey {
    match (&job.image_automation, job.recovery_of_deployment_id) {
        (Some(trigger), None) => DeploymentDuplicateKey::ImageAttempt(trigger.clone()),
        _ => durable_job_id.map_or_else(
            || DeploymentDuplicateKey::Image(job.image_ref.clone()),
            DeploymentDuplicateKey::DurableCommand,
        ),
    }
}

/// Refuse to create the deployment of a scan's request with
/// `ImageAttemptSuperseded`, which the caller settles as done without a
/// deployment, or give `transaction` back to create it in. A request keyed by
/// anything else is not looked at.
///
/// The request was overtaken and its image is not wanted any more; or
/// `environment`, which the caller has locked, needs a second person by now;
/// or the image has to wait for something in the environment. In the last
/// case the attempt is given back, so that a later scan asks for it again:
/// a refusal therefore commits the transaction.
pub(super) async fn refuse(
    transaction: DatabaseTransaction,
    environment: &environments::Model,
    key: &DeploymentDuplicateKey,
) -> Result<DatabaseTransaction, JobProcessorError> {
    let DeploymentDuplicateKey::ImageAttempt(trigger) = key else {
        return Ok(transaction);
    };
    let (project_id, environment_id) = (environment.project_id, environment.id);
    let failed = |operation| {
        move |error: DbErr| JobProcessorError::DeploymentCreationFailed {
            project_id,
            environment_id,
            operation,
            reason: error.to_string(),
        }
    };
    let Some(reason) = refusal_reason(&transaction, environment, trigger)
        .await
        .map_err(failed("check the image source's latest attempt for"))?
    else {
        return Ok(transaction);
    };
    transaction
        .commit()
        .await
        .map_err(failed("finish refusing"))?;
    Err(JobProcessorError::ImageAttemptSuperseded {
        project_id,
        environment_id,
        source_id: trigger.source_id,
        attempt: trigger.attempt,
        reason,
    })
}

/// Why the deployment of `trigger`'s attempt must not be created, or `None`
/// when it may.
async fn refusal_reason(
    transaction: &DatabaseTransaction,
    environment: &environments::Model,
    trigger: &ImageAutomationTrigger,
) -> Result<Option<String>, DbErr> {
    let (project_id, environment_id) = (environment.project_id, environment.id);
    let Some(source) = sources::Entity::find_by_id(trigger.source_id)
        .lock_exclusive()
        .one(transaction)
        .await?
    else {
        return Ok(Some(format!(
            "image source {} no longer exists",
            trigger.source_id
        )));
    };
    if source.project_id != project_id || source.environment_id != environment_id {
        return Ok(Some(format!(
            "image source {} belongs to environment {} of project {}",
            source.id, source.environment_id, source.project_id
        )));
    }
    if source.paused {
        return Ok(Some(format!("image source {} is paused", source.id)));
    }
    if source.last_attempt_seq != Some(trigger.attempt) {
        return Ok(Some(match source.last_attempt_seq {
            Some(latest) => format!(
                "image source {} has a newer attempt ({latest}, digest {})",
                source.id,
                source.last_attempted_digest.as_deref().unwrap_or("unknown")
            ),
            None => format!(
                "image source {} was pointed at something else or asked to redeploy, or its \
                 environment was rolled back",
                source.id
            ),
        }));
    }

    if let Some(reason) =
        already_deployed(transaction, project_id, environment_id, trigger, &source).await?
    {
        return Ok(Some(reason));
    }
    // Nobody is behind a scan who could have asked for an approval (ADR-136).
    // The attempt stays unsettled, so a later scan says so on the source, and
    // deploys the image once approvals or the protection are off.
    match refuse_unasked(transaction, environment).await {
        Ok(()) => {}
        Err(refused @ DeploymentInsertError::NeedsSecondPerson { .. }) => {
            return Ok(Some(refused.to_string()));
        }
        Err(DeploymentInsertError::Database { source, .. }) => return Err(source),
    }
    // Read with the environment locked and no pause in progress, so what is
    // found here is still true when the deployment is created.
    let hold = sources::deployment_hold(transaction, &source).await?;
    if let Some(reason) = &hold {
        give_back(transaction, trigger, reason).await?;
    }
    Ok(hold)
}

/// One deployment per attempt, however often its request is delivered: why
/// this delivery needs none, if so.
async fn already_deployed(
    transaction: &DatabaseTransaction,
    project_id: i32,
    environment_id: i32,
    trigger: &ImageAutomationTrigger,
    source: &sources::Model,
) -> Result<Option<String>, DbErr> {
    let Some(existing) = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(project_id))
        .filter(deployments::Column::EnvironmentId.eq(environment_id))
        .filter(Expr::cust_with_values(
            "context_vars ->> 'image_source_id' = $1 AND context_vars ->> 'image_attempt' = $2",
            [trigger.source_id.to_string(), trigger.attempt.to_string()],
        ))
        .order_by_desc(deployments::Column::CreatedAt)
        .order_by_desc(deployments::Column::Id)
        .one(transaction)
        .await?
    else {
        return Ok(None);
    };
    // A restart cut that deployment short, while it ran or while it was
    // being planned: the request stands, unless something newer took effect
    // on the environment since. Creating the new deployment cancels the one
    // left behind, like any other deployment still on its way.
    if !is_restart_interrupted_durable_deployment(&existing) && !left_unplanned(&existing, source) {
        return Ok(Some(format!(
            "deployment {} ({}) was already created for it",
            existing.id, existing.state
        )));
    }
    let newer = deployments::Entity::find()
        .filter(deployments::Column::ProjectId.eq(project_id))
        .filter(deployments::Column::EnvironmentId.eq(environment_id))
        .filter(deployments::Column::State.is_in(SUPERSEDING_STATES))
        // A failover recovery of what ran before that deployment put back
        // the older image and did not replace this one: it is waited for
        // while it runs (`deployment_hold`), and then the request stands.
        .filter(Expr::cust_with_values(
            "NOT (coalesce(context_vars ->> 'trigger', '') = 'failover_recovery' \
               AND coalesce((context_vars ->> 'recovery_of_deployment_id')::bigint, $1) < $1)",
            [i64::from(existing.id)],
        ))
        .filter(
            Condition::any()
                .add(deployments::Column::CreatedAt.gt(existing.created_at))
                .add(
                    Condition::all()
                        .add(deployments::Column::CreatedAt.eq(existing.created_at))
                        .add(deployments::Column::Id.gt(existing.id)),
                ),
        )
        .select_only()
        .column(deployments::Column::Id)
        .into_tuple::<i32>()
        .one(transaction)
        .await?;
    Ok(newer.map(|deployment_id| {
        format!(
            "deployment {deployment_id} replaced the interrupted deployment {} of this attempt",
            existing.id
        )
    }))
}

/// The attempt's image has to wait: forget the attempt, as if the scan had
/// not recorded it, and show what it waits for.
async fn give_back(
    transaction: &DatabaseTransaction,
    trigger: &ImageAutomationTrigger,
    reason: &str,
) -> Result<(), DbErr> {
    let never = || Expr::value(None::<chrono::DateTime<chrono::Utc>>);
    sources::hold(sources::Entity::update_many(), reason)
        .col_expr(
            sources::Column::LastAttemptedTag,
            Expr::value(None::<String>),
        )
        .col_expr(
            sources::Column::LastAttemptedDigest,
            Expr::value(None::<String>),
        )
        .col_expr(sources::Column::LastAttemptedAt, never())
        .col_expr(sources::Column::LastAttemptSeq, Expr::value(None::<i64>))
        .col_expr(sources::Column::LastAttemptSettledAt, never())
        .col_expr(sources::Column::LastAttemptResentAt, never())
        .filter(sources::Column::Id.eq(trigger.source_id))
        .filter(sources::Column::LastAttemptSeq.eq(trigger.attempt))
        .exec(transaction)
        .await?;
    Ok(())
}

/// Whether `deployment`, the one of `source`'s latest attempt, was created
/// and then abandoned before its jobs were all planned: still `pending`,
/// older than [`PLANNING_GRACE`], and its attempt never settled. Whether a
/// job was written says nothing: planning writes them one by one and can stop
/// after any of them. A deployment that is planned and waits at a gate has a
/// settled attempt and is not one of these.
fn left_unplanned(deployment: &deployments::Model, source: &sources::Model) -> bool {
    deployment.state == "pending"
        && source.last_attempt_settled_at.is_none()
        && deployment.created_at <= chrono::Utc::now() - PLANNING_GRACE
}

/// The deployment of a scan's request was planned, or failed in planning and
/// says so: nothing sends the request again. A request keyed by anything
/// else changes nothing.
///
/// The statement settles nothing while the deployment is still `pending`
/// without a job, whoever calls it and when: that is the deployment a request
/// that comes again replaces, so the request must still be sent.
///
/// Not being able to record it is logged and no more: the request may then be
/// sent once more, and is refused because its deployment exists.
pub(super) async fn settle<C: ConnectionTrait>(
    db: &C,
    key: &DeploymentDuplicateKey,
    deployment_id: i32,
) {
    let DeploymentDuplicateKey::ImageAttempt(trigger) = key else {
        return;
    };
    let settled = sources::Entity::update_many()
        .col_expr(sources::Column::LastAttemptSettledAt, Expr::cust("now()"))
        .filter(sources::Column::Id.eq(trigger.source_id))
        .filter(sources::Column::LastAttemptSeq.eq(trigger.attempt))
        .filter(Expr::cust_with_values(
            "EXISTS (SELECT 1 FROM deployments deployment WHERE deployment.id = $1 \
               AND (deployment.state <> 'pending' OR EXISTS (SELECT 1 FROM deployment_jobs job \
                   WHERE job.deployment_id = deployment.id)))",
            [deployment_id],
        ))
        .exec(db)
        .await;
    if let Err(error) = settled {
        warn!(
            source_id = trigger.source_id,
            attempt = trigger.attempt,
            deployment_id,
            error = %error,
            "Could not record that an image source's attempt has its deployment"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use sea_orm::{
        ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
        Set, TransactionTrait,
    };
    use temps_core::{DeployImageRequestedJob, ImageAutomationTrigger};
    use temps_entities::{deployments, environment_image_sources as sources};
    use temps_test_utils::TestDatabase;

    use super::super::image_trigger_context::image_deployment_trigger_context;
    use super::super::job_processor::{
        DeploymentCreationOutcome, DeploymentDuplicateKey, JobProcessorError, JobProcessorService,
        SERVER_RESTART_CANCELLED_REASON,
    };

    const PROJECT: i32 = 8101;
    const ENVIRONMENT: i32 = 8201;
    const OTHER_ENVIRONMENT: i32 = 8202;
    const SOURCE: i32 = 8301;

    fn digest(character: char) -> String {
        format!("sha256:{}", character.to_string().repeat(64))
    }

    /// A project with two environments, the first of which follows an image
    /// and last recorded attempt `latest`. `None` (after saying so) when no
    /// database can be started here.
    async fn following(latest: Option<i64>) -> Option<(TestDatabase, Arc<DatabaseConnection>)> {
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
        let latest = latest.map_or("NULL".to_string(), |attempt| attempt.to_string());
        db.execute_unprepared(&format!(
            "INSERT INTO projects(id, name, repo_name, repo_owner, directory, main_branch, preset, \
                 slug, created_at, updated_at) \
             VALUES ({PROJECT}, 'Shop', 'repo', 'owner', '/', 'main', 'dockerfile', 'shop', now(), now()); \
             INSERT INTO environments(id, name, slug, subdomain, host, upstreams, project_id, \
                 created_at, updated_at) \
             VALUES ({ENVIRONMENT}, 'Production', 'production', 'shop-production', '', '[]', \
                 {PROJECT}, now(), now()), \
                    ({OTHER_ENVIRONMENT}, 'Staging', 'staging', 'shop-staging', '', '[]', \
                 {PROJECT}, now(), now()); \
             INSERT INTO environment_image_sources(id, project_id, environment_id, registry_host, \
                 repository, policy, tag, claim_seq, last_attempted_tag, last_attempted_digest, \
                 last_attempted_at, last_attempt_seq) \
             VALUES ({SOURCE}, {PROJECT}, {ENVIRONMENT}, 'ghcr.io', 'org/app', 'tag', 'latest', \
                 coalesce({latest}, 0), 'latest', '{}', now(), {latest})",
            digest('b')
        ))
        .await
        .expect("seed project, environments and image source");
        Some((test, db))
    }

    fn trigger(attempt: i64, character: char) -> ImageAutomationTrigger {
        ImageAutomationTrigger {
            source_id: SOURCE,
            tag: "latest".to_string(),
            digest: digest(character),
            attempt,
        }
    }

    /// What the queue consumer does with the deployment request of
    /// `trigger`, delivered for `environment_id`.
    async fn deliver(
        db: &DatabaseConnection,
        environment_id: i32,
        trigger: &ImageAutomationTrigger,
    ) -> Result<DeploymentCreationOutcome, JobProcessorError> {
        let image_ref = format!("ghcr.io/org/app@{}", trigger.digest);
        let job = DeployImageRequestedJob {
            project_id: PROJECT,
            target_environment_id: Some(environment_id),
            image_ref: image_ref.clone(),
            health_check_path: None,
            command: None,
            recovery_of_deployment_id: None,
            continues_deployment_id: None,
            yields_to_newer: false,
            docker_socket_authorized: false,
            image_automation: Some(trigger.clone()),
        };
        let now = chrono::Utc::now();
        JobProcessorService::create_deployment_with_generation_fence(
            db,
            PROJECT,
            environment_id,
            None,
            DeploymentDuplicateKey::ImageAttempt(trigger.clone()),
            deployments::ActiveModel {
                project_id: Set(PROJECT),
                environment_id: Set(environment_id),
                slug: Set(format!("shop-{}", uuid::Uuid::new_v4())),
                state: Set("pending".to_string()),
                metadata: Set(Some(Default::default())),
                context_vars: Set(Some(image_deployment_trigger_context(&job, None))),
                image_name: Set(Some(image_ref)),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
    }

    fn created(
        outcome: Result<DeploymentCreationOutcome, JobProcessorError>,
    ) -> deployments::Model {
        match outcome {
            Ok(DeploymentCreationOutcome::Created { deployment, .. }) => *deployment,
            Ok(DeploymentCreationOutcome::Duplicate { deployment_id, .. }) => {
                panic!("expected a deployment, got a duplicate of {deployment_id}")
            }
            Ok(
                DeploymentCreationOutcome::StaleRecovery { .. }
                | DeploymentCreationOutcome::Yielded { .. },
            ) => {
                panic!("expected a deployment, got a stale recovery")
            }
            Err(error) => panic!("expected a deployment, got: {error}"),
        }
    }

    /// The reason the request was settled without a deployment.
    fn superseded(outcome: Result<DeploymentCreationOutcome, JobProcessorError>) -> String {
        match outcome {
            Err(JobProcessorError::ImageAttemptSuperseded {
                project_id,
                source_id,
                reason,
                ..
            }) => {
                assert_eq!((project_id, source_id), (PROJECT, SOURCE));
                reason
            }
            Err(error) => panic!("expected a superseded request, got the error: {error}"),
            Ok(_) => panic!("expected a superseded request, and a deployment was decided"),
        }
    }

    async fn all(db: &DatabaseConnection) -> Vec<deployments::Model> {
        deployments::Entity::find()
            .filter(deployments::Column::ProjectId.eq(PROJECT))
            .order_by_asc(deployments::Column::Id)
            .all(db)
            .await
            .expect("deployments")
    }

    /// What the consumer records once the deployment's jobs are planned.
    async fn planned(db: &DatabaseConnection, trigger: &ImageAutomationTrigger, deployment: i32) {
        super::settle(
            db,
            &DeploymentDuplicateKey::ImageAttempt(trigger.clone()),
            deployment,
        )
        .await;
    }

    /// Make deployment `id` as old as `age` (an SQL interval).
    async fn created_ago(db: &DatabaseConnection, id: i32, age: &str) {
        db.execute_unprepared(&format!(
            "UPDATE deployments SET created_at = now() - interval '{age}' WHERE id = {id}"
        ))
        .await
        .expect("backdate the deployment");
    }

    /// One planned job of deployment `id`.
    fn job_of(id: i32) -> String {
        format!(
            "INSERT INTO deployment_jobs (deployment_id, job_id, job_type, name, status, log_id, \
                 created_at, updated_at) \
             VALUES ({id}, 'deploy', 'DeployImageJob', 'Deploy', 0, 'log-{id}', now(), now())"
        )
    }

    async fn source(db: &DatabaseConnection) -> sources::Model {
        sources::Entity::find_by_id(SOURCE)
            .one(db)
            .await
            .expect("load image source")
            .expect("image source exists")
    }

    /// A scan's request that waited in the queue while its environment was
    /// protected and approvals were turned on (ADR-136).
    #[tokio::test]
    async fn an_image_is_not_deployed_to_an_environment_that_needs_a_second_person() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        for (protected, approvals, deployed) in [
            (true, true, false),
            (false, true, true),
            (true, false, true),
        ] {
            db.execute_unprepared(&format!(
                "DELETE FROM deployments; \
                 UPDATE environments SET protected = {protected} WHERE id = {ENVIRONMENT}; \
                 UPDATE approval_settings SET enabled = {approvals}"
            ))
            .await
            .unwrap();

            let outcome = deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await;

            if deployed {
                created(outcome);
            } else {
                let reason = superseded(outcome);
                assert!(reason.contains("nobody approved"), "{reason}");
            }
            assert_eq!(all(&db).await.len(), usize::from(deployed));
            assert_eq!(
                source(&db).await.last_attempt_settled_at,
                None,
                "a later scan sends the refused request again"
            );
        }
    }

    /// The request of an attempt is still in the queue when its environment
    /// is rolled back. Until the rollback is admitted to run, the request
    /// waits for it like for any other deployment on its way, and nothing
    /// else changes. After that it is never deployed, whenever it arrives.
    #[tokio::test]
    async fn a_request_that_arrives_around_a_rollback_is_not_deployed() {
        for arrives_before_admission in [true, false] {
            let Some((_test, db)) = following(Some(5)).await else {
                return;
            };
            db.execute_unprepared(&format!(
                "UPDATE environments SET name = 'qa', slug = 'qa' WHERE id = {ENVIRONMENT}; \
                 UPDATE environment_image_sources \
                     SET last_seen_tag = 'latest', last_seen_digest = '{}'",
                digest('b')
            ))
            .await
            .unwrap();
            let now = chrono::Utc::now();
            let rollback = deployments::ActiveModel {
                project_id: Set(PROJECT),
                environment_id: Set(ENVIRONMENT),
                slug: Set("shop-rollback".to_string()),
                state: Set("pending".to_string()),
                metadata: Set(Some(deployments::DeploymentMetadata {
                    is_rollback: true,
                    ..Default::default()
                })),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            let rollback = deployments::Entity::insert(rollback)
                .exec(db.as_ref())
                .await
                .unwrap()
                .last_insert_id;

            if arrives_before_admission {
                let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
                assert!(
                    reason.contains(&format!("Deployment {rollback} ")),
                    "{reason}"
                );
            } else {
                assert_eq!(source(&db).await.last_attempt_seq, Some(5));
            }

            assert!(
                JobProcessorService::try_admit_deployment(&db, None, rollback)
                    .await
                    .unwrap()
            );

            let stopped = source(&db).await;
            assert!(!stopped.paused, "nobody depends on this environment");
            assert_eq!(stopped.last_attempt_seq, None);
            assert_eq!(
                stopped.last_attempted_digest,
                Some(digest('b')),
                "a later scan does not ask for the image again"
            );
            let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
            assert!(reason.contains("rolled back"), "{reason}");
            assert_eq!(all(&db).await.len(), 1, "only the rollback");
        }
    }

    /// The second-person check without a database server: the refusal comes
    /// from the locked environment and the settings read under that lock.
    #[tokio::test]
    async fn a_scan_is_refused_on_the_locked_environment_while_approvals_are_on() {
        let settings = |enabled| temps_entities::approval_settings::Model {
            id: temps_entities::approval_settings::SETTINGS_ROW_ID,
            enabled,
            approver_mfa_min_age_hours: 24,
            request_ttl_hours: 24,
            updated_by: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let now = chrono::Utc::now();
        let source = sources::Model {
            id: SOURCE,
            project_id: PROJECT,
            environment_id: ENVIRONMENT,
            registry_host: "ghcr.io".to_string(),
            repository: "org/app".to_string(),
            policy: "tag".to_string(),
            tag: Some("latest".to_string()),
            semver_range: None,
            tag_pattern: None,
            interval_seconds: 300,
            paused: false,
            pause_reason: None,
            generation: 0,
            claim_seq: 5,
            next_scan_at: now,
            registry_wait_until: None,
            consecutive_failures: 0,
            last_scan_at: None,
            last_scan_status: None,
            last_scan_error: None,
            last_seen_tag: None,
            last_seen_digest: None,
            last_attempted_tag: Some("latest".to_string()),
            last_attempted_digest: Some(digest('b')),
            last_attempted_at: Some(now),
            last_attempt_seq: Some(5),
            last_attempt_settled_at: None,
            last_attempt_resent_at: None,
            configured_by: None,
            created_at: now,
            updated_at: now,
        };
        let protected = temps_entities::environments::Model {
            protected: true,
            ..crate::test_utils::environment_row(ENVIRONMENT, PROJECT, "production")
        };
        for approvals in [true, false] {
            let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![source.clone()]])
                .append_query_results([Vec::<deployments::Model>::new()])
                .append_query_results([vec![settings(approvals)]])
                // Nothing in the environment to wait for.
                .append_query_results([Vec::<deployments::Model>::new()])
                .into_connection();
            let transaction = db.begin().await.unwrap();

            let answer = super::refuse(
                transaction,
                &protected,
                &DeploymentDuplicateKey::ImageAttempt(trigger(5, 'b')),
            )
            .await;

            match answer {
                Err(JobProcessorError::ImageAttemptSuperseded { reason, .. }) if approvals => {
                    assert!(reason.contains("nobody approved"), "{reason}");
                }
                Ok(_) if !approvals => {}
                Ok(_) => panic!("nobody approved this deployment"),
                Err(error) => panic!("approvals on: {approvals}, got {error:?}"),
            }
        }
    }

    #[tokio::test]
    async fn the_latest_attempt_gets_one_deployment_however_often_it_is_delivered() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };

        let deployment = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);

        assert_eq!(deployment.state, "pending");
        let context = deployment.context_vars.clone().expect("trigger context");
        assert_eq!(context["image_source_id"], SOURCE);
        assert_eq!(context["image_attempt"], 5);
        assert_eq!(
            source(&db).await.last_attempt_settled_at,
            None,
            "a deployment that has nothing to run yet does not settle the attempt"
        );

        // The queue delivers the request again, and the scanner sends it a
        // second time after not seeing a deployment soon enough.
        for _ in 0..2 {
            let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
            assert!(reason.contains("already created"), "{reason}");
        }
        let rows = all(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "pending", "the redelivery cancelled it");

        // Even once it failed: a failed deployment is the operator's to
        // look at, not something a redelivery retries.
        db.execute_unprepared("UPDATE deployments SET state = 'failed'")
            .await
            .unwrap();
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("already created"), "{reason}");
        assert_eq!(all(&db).await.len(), 1);
    }

    /// The request for an older digest is delayed, or redelivered, and
    /// arrives after the one for the newer digest. It must not create its
    /// deployment over the newer one: that would cancel it and leave the
    /// environment on the old image, with later scans seeing the newer
    /// digest as already attempted.
    #[tokio::test]
    async fn a_request_that_arrives_after_a_newer_attempt_creates_nothing() {
        let Some((_test, db)) = following(Some(6)).await else {
            return;
        };
        // Before the newer attempt's own request was processed...
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'a')).await);
        assert!(reason.contains("newer attempt (6"), "{reason}");
        assert!(all(&db).await.is_empty());

        // ...and after it.
        let newer = created(deliver(&db, ENVIRONMENT, &trigger(6, 'b')).await);
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'a')).await);
        assert!(reason.contains("newer attempt (6"), "{reason}");

        let rows = all(&db).await;
        assert_eq!(rows.len(), 1, "the older request created a deployment");
        assert_eq!(rows[0].id, newer.id);
        assert_eq!(
            rows[0].state, "pending",
            "the newer deployment was cancelled by the older request"
        );
        // A number from the future is not the latest either.
        superseded(deliver(&db, ENVIRONMENT, &trigger(7, 'c')).await);
        assert_eq!(all(&db).await.len(), 1);
    }

    #[tokio::test]
    async fn a_request_whose_source_changed_under_it_creates_nothing() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        // Something else is on its way to the environment and must stay.
        db.execute_unprepared(&format!(
            "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
                 image_name, created_at, updated_at) \
             VALUES (8401, {PROJECT}, {ENVIRONMENT}, 'shop-manual', 'running', '{{}}'::jsonb, \
                 'ghcr.io/org/app:manual', now(), now())"
        ))
        .await
        .unwrap();
        let untouched = |db: Arc<DatabaseConnection>| async move {
            let rows = all(&db).await;
            assert_eq!(rows.len(), 1, "a deployment was created");
            assert_eq!(
                rows[0].state, "running",
                "the running deployment was cancelled"
            );
        };

        // Delivered for another environment than the source's.
        let reason = superseded(deliver(&db, OTHER_ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("belongs to environment"), "{reason}");
        untouched(db.clone()).await;

        // Paused since the scan.
        db.execute_unprepared("UPDATE environment_image_sources SET paused = true")
            .await
            .unwrap();
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("is paused"), "{reason}");
        untouched(db.clone()).await;

        // Pointed at another image, or asked to redeploy: either forgets the
        // attempt (and a save also changes the generation).
        db.execute_unprepared(
            "UPDATE environment_image_sources SET paused = false, generation = generation + 1, \
                 repository = 'org/other', last_attempted_digest = NULL, last_attempt_seq = NULL",
        )
        .await
        .unwrap();
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("pointed at something else"), "{reason}");
        untouched(db.clone()).await;

        // Removed.
        db.execute_unprepared("DELETE FROM environment_image_sources")
            .await
            .unwrap();
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("no longer exists"), "{reason}");
        untouched(db.clone()).await;
    }

    /// Saving another interval while a request is in the queue changes the
    /// source's generation and keeps its attempt. The image the operator
    /// follows is the same one, so the deployment is still wanted: the
    /// attempt, not the generation, is what the request is checked against.
    #[tokio::test]
    async fn a_schedule_only_save_does_not_strand_the_request_in_the_queue() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        db.execute_unprepared(
            "UPDATE environment_image_sources \
             SET generation = generation + 1, interval_seconds = 900",
        )
        .await
        .unwrap();

        let deployment = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);

        assert_eq!(deployment.state, "pending");
        db.execute_unprepared(&job_of(deployment.id)).await.unwrap();
        planned(&db, &trigger(5, 'b'), deployment.id).await;
        assert!(source(&db).await.last_attempt_settled_at.is_some());
    }

    /// Planning failed and the control plane stopped before it could say so
    /// on the deployment, which is still `pending` with nothing to run. The
    /// attempt is not settled for it, so the scanner sends the request again
    /// and that request replaces it. Once the deployment is closed as failed,
    /// the attempt is settled: a failed deployment is the operator's to look
    /// at.
    #[tokio::test]
    async fn an_attempt_is_not_settled_for_a_deployment_that_has_nothing_to_run() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        let deployment = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);

        planned(&db, &trigger(5, 'b'), deployment.id).await;
        assert_eq!(
            source(&db).await.last_attempt_settled_at,
            None,
            "pending without jobs: the request must still be sent again"
        );

        db.execute_unprepared(&format!(
            "UPDATE deployments SET state = 'failed' WHERE id = {}",
            deployment.id
        ))
        .await
        .unwrap();
        planned(&db, &trigger(5, 'b'), deployment.id).await;
        assert!(source(&db).await.last_attempt_settled_at.is_some());
    }

    /// The control plane stopped after it created the attempt's deployment
    /// and before it planned its jobs. Nothing will ever run that deployment,
    /// so the attempt is not settled, and the request that comes again (the
    /// queue's redelivery, or the scanner's second send) replaces it.
    #[tokio::test]
    async fn a_deployment_left_before_it_was_planned_is_replaced_when_its_request_comes_again() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        let left = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert_eq!(
            source(&db).await.last_attempt_settled_at,
            None,
            "the scanner must still be able to send the request again"
        );
        created_ago(&db, left.id, "10 minutes").await;

        let replacement = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);

        assert_ne!(replacement.id, left.id);
        let rows = all(&db).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state, "cancelled", "the one left behind is closed");
        assert_eq!(rows[1].state, "pending");

        // This one is planned, which settles the attempt for good.
        db.execute_unprepared(&job_of(replacement.id))
            .await
            .unwrap();
        planned(&db, &trigger(5, 'b'), replacement.id).await;
        assert!(source(&db).await.last_attempt_settled_at.is_some());
        created_ago(&db, replacement.id, "10 minutes").await;
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("already created"), "{reason}");
        assert_eq!(all(&db).await.len(), 2);
    }

    /// A deployment is only given up when it is plainly abandoned: one that
    /// another delivery may still be planning, and one that is planned and
    /// waits (at a gate, for a runner), both keep the attempt.
    #[tokio::test]
    async fn a_pending_deployment_that_is_young_or_planned_keeps_its_attempt() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        let deployment = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);

        created_ago(&db, deployment.id, "30 seconds").await;
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("already created"), "{reason}");

        db.execute_unprepared(&job_of(deployment.id)).await.unwrap();
        planned(&db, &trigger(5, 'b'), deployment.id).await;
        created_ago(&db, deployment.id, "3 hours").await;
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("already created"), "{reason}");

        let rows = all(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "pending");
    }

    /// Planning writes a deployment's jobs one by one. The control plane
    /// stopped after the first: the deployment is `pending` with part of its
    /// jobs, nothing will ever run it, and its attempt was never settled.
    /// That a job exists does not make it planned; the request that comes
    /// again replaces it.
    #[tokio::test]
    async fn a_deployment_left_with_part_of_its_jobs_is_replaced_when_its_request_comes_again() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        let left = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        db.execute_unprepared(&job_of(left.id)).await.unwrap();
        // Planning never returned, so nothing recorded that it finished.
        assert_eq!(source(&db).await.last_attempt_settled_at, None);
        created_ago(&db, left.id, "10 minutes").await;

        let replacement = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);

        assert_ne!(replacement.id, left.id);
        let rows = all(&db).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state, "cancelled", "the one left behind is closed");
        assert_eq!(rows[1].state, "pending");
    }

    /// An operator deployed something else after the deployment was left
    /// behind: the request that comes again does not undo that.
    #[tokio::test]
    async fn a_deployment_left_before_it_was_planned_is_not_replaced_over_something_newer() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        let left = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        created_ago(&db, left.id, "10 minutes").await;
        db.execute_unprepared(&format!(
            "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
                 image_name, created_at, updated_at) \
             VALUES (8402, {PROJECT}, {ENVIRONMENT}, 'shop-manual', 'completed', '{{}}'::jsonb, \
                 'ghcr.io/org/app:manual', now(), now())"
        ))
        .await
        .unwrap();

        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);

        assert!(
            reason.contains("replaced the interrupted deployment"),
            "{reason}"
        );
        assert_eq!(all(&db).await.len(), 2);
    }

    /// A restart cut the attempt's deployment short. Its request is
    /// delivered again and stands, unless something newer took effect on
    /// the environment meanwhile.
    #[tokio::test]
    async fn an_attempt_cut_short_by_a_restart_is_deployed_again_unless_something_newer_ran() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        let interrupted = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        db.execute_unprepared(&format!(
            "UPDATE deployments SET state = 'cancelled', \
                 cancelled_reason = '{SERVER_RESTART_CANCELLED_REASON}' WHERE id = {}",
            interrupted.id
        ))
        .await
        .unwrap();

        let replayed = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert_ne!(replayed.id, interrupted.id);

        // Interrupted again, and this time an operator deployed something
        // else before the request came back.
        db.execute_unprepared(&format!(
            "UPDATE deployments SET state = 'cancelled', \
                 cancelled_reason = '{SERVER_RESTART_CANCELLED_REASON}' WHERE id = {}; \
             INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
                 image_name, created_at, updated_at) \
             VALUES (8401, {PROJECT}, {ENVIRONMENT}, 'shop-manual', 'completed', '{{}}'::jsonb, \
                 'ghcr.io/org/app:manual', now() + interval '1 minute', now())",
            replayed.id
        ))
        .await
        .unwrap();
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(
            reason.contains("replaced the interrupted deployment"),
            "{reason}"
        );
        assert_eq!(all(&db).await.len(), 3);
    }

    /// The scanner records a newer attempt while the consumer is deciding
    /// about the older one. The consumer holds the source's row from its
    /// check to its commit, so it decides either wholly before the newer
    /// attempt (and the scanner then sees the deployment it created) or
    /// wholly after (and creates nothing). Here: after.
    #[tokio::test]
    async fn the_check_waits_for_a_newer_attempt_that_is_being_recorded() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        let recording = db.begin().await.unwrap();
        recording
            .execute_unprepared(&format!(
                "UPDATE environment_image_sources SET last_attempt_seq = 6, claim_seq = 6, \
                     last_attempted_digest = '{}' WHERE id = {SOURCE}",
                digest('c')
            ))
            .await
            .unwrap();

        let delivery = tokio::spawn({
            let db = db.clone();
            async move { deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await }
        });
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !delivery.is_finished(),
            "the consumer decided from a row somebody was changing"
        );
        recording.commit().await.unwrap();

        let reason = superseded(delivery.await.expect("delivery task"));
        assert!(reason.contains("newer attempt (6"), "{reason}");
        assert!(all(&db).await.is_empty());
    }

    /// Two deliveries of one request at the same moment: one deployment.
    #[tokio::test]
    async fn two_deliveries_of_one_request_at_once_create_one_deployment() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        let request = trigger(5, 'b');

        let (first, second) = tokio::join!(
            deliver(&db, ENVIRONMENT, &request),
            deliver(&db, ENVIRONMENT, &request)
        );

        let (winner, loser) = if first.is_ok() {
            (first, second)
        } else {
            (second, first)
        };
        let deployment = created(winner);
        let reason = superseded(loser);
        assert!(reason.contains("already created"), "{reason}");
        let rows = all(&db).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, deployment.id);
        assert_eq!(rows[0].state, "pending");
    }

    /// Deployment `id` in `state`, made `age` (an SQL interval) ago, with one
    /// planned job. `context` is its trigger context.
    async fn deployment(
        db: &DatabaseConnection,
        id: i32,
        state: &str,
        age: &str,
        context: serde_json::Value,
    ) {
        db.execute_unprepared(&format!(
            "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
                 context_vars, image_name, created_at, updated_at) \
             VALUES ({id}, {PROJECT}, {ENVIRONMENT}, 'shop-{id}', '{state}', '{{}}'::jsonb, \
                 '{context}'::jsonb, 'ghcr.io/org/app:manual', now() - interval '{age}', now()); \
             {}",
            job_of(id)
        ))
        .await
        .expect("insert a deployment");
    }

    async fn runs(db: &DatabaseConnection, id: i32) {
        db.execute_unprepared(&format!(
            "UPDATE environments SET current_deployment_id = {id} WHERE id = {ENVIRONMENT}"
        ))
        .await
        .expect("make a deployment the current one");
    }

    async fn state_of(db: &DatabaseConnection, id: i32) -> String {
        deployments::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("load a deployment")
            .expect("the deployment exists")
            .state
    }

    /// The attempt was given back, so a later scan asks for it again, soon.
    async fn assert_asked_for_again_later(db: &DatabaseConnection, why: &str) {
        let source = source(db).await;
        assert_eq!(source.last_attempt_seq, None);
        assert_eq!(source.last_attempted_digest, None);
        assert_eq!(source.last_scan_status.as_deref(), Some("held"));
        let reason = source.last_scan_error.expect("the reason is shown");
        assert!(reason.contains(why), "{reason}");
        assert!(
            source.next_scan_at <= chrono::Utc::now() + chrono::Duration::minutes(6),
            "next scan at {}",
            source.next_scan_at
        );
    }

    /// An operator pauses the environment at the moment its queued update is
    /// turned into a deployment. A pause holds the lifecycle lock while it
    /// writes and stops containers, so the consumer waits for it and then
    /// sees the environment paused: nothing is created over it.
    #[tokio::test]
    async fn a_pause_in_progress_is_waited_for_and_nothing_is_deployed_over_it() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        deployment(&db, 8400, "completed", "1 hour", serde_json::json!({})).await;
        runs(&db, 8400).await;
        db.execute_unprepared(
            "UPDATE environment_image_sources SET next_scan_at = now() + interval '1 day'",
        )
        .await
        .unwrap();
        let pausing =
            crate::jobs::mark_deployment_complete::environment_lifecycle_lock(ENVIRONMENT)
                .lock_owned()
                .await;

        let delivery = tokio::spawn({
            let db = db.clone();
            async move { deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await }
        });
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !delivery.is_finished(),
            "the consumer decided while a pause was in progress"
        );
        db.execute_unprepared("UPDATE deployments SET state = 'paused' WHERE id = 8400")
            .await
            .unwrap();
        drop(pausing);

        let reason = superseded(delivery.await.expect("delivery task"));
        assert!(reason.contains("8400"), "{reason}");
        assert_eq!(all(&db).await.len(), 1, "a deployment was created");
        assert_asked_for_again_later(&db, "paused").await;
    }

    /// A node went away and the environment is being recovered on another
    /// one when an update's request arrives, for the first time or replayed
    /// after a restart cut its deployment short. Creating the update would
    /// cancel the recovery, and an update that then fails would leave the
    /// environment with nothing running: the recovery finishes first.
    #[tokio::test]
    async fn a_failover_recovery_in_progress_is_not_cancelled_by_an_update() {
        for replayed in [false, true] {
            let Some((_test, db)) = following(Some(5)).await else {
                return;
            };
            deployment(&db, 8400, "completed", "1 day", serde_json::json!({})).await;
            runs(&db, 8400).await;
            if replayed {
                let interrupted = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
                created_ago(&db, interrupted.id, "10 minutes").await;
                db.execute_unprepared(&format!(
                    "UPDATE deployments SET id = 8410, state = 'cancelled', \
                         cancelled_reason = '{SERVER_RESTART_CANCELLED_REASON}' WHERE id = {}",
                    interrupted.id
                ))
                .await
                .unwrap();
            }
            let recovery = serde_json::json!({
                "trigger": "failover_recovery", "recovery_of_deployment_id": 8400,
            });
            deployment(&db, 8411, "running", "1 minute", recovery).await;
            let before = all(&db).await.len();

            let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);

            assert!(reason.contains("8411"), "replayed {replayed}: {reason}");
            assert_eq!(state_of(&db, 8411).await, "running", "replayed {replayed}");
            assert_eq!(all(&db).await.len(), before);
            assert_asked_for_again_later(&db, "8411").await;
        }
    }

    /// The recovery finished before the interrupted update's request came
    /// back. It put back what ran before the update, so the update is still
    /// wanted. A recovery of something newer than the update is not that.
    #[tokio::test]
    async fn an_update_cut_short_before_a_recovery_is_deployed_after_it() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        deployment(&db, 8400, "stopped", "1 day", serde_json::json!({})).await;
        let interrupted = created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        created_ago(&db, interrupted.id, "10 minutes").await;
        db.execute_unprepared(&format!(
            "UPDATE deployments SET id = 8410, state = 'cancelled', \
                 cancelled_reason = '{SERVER_RESTART_CANCELLED_REASON}' WHERE id = {}",
            interrupted.id
        ))
        .await
        .unwrap();
        let recovery = |of: i32| serde_json::json!({"trigger": "failover_recovery", "recovery_of_deployment_id": of});
        deployment(&db, 8411, "completed", "1 minute", recovery(8420)).await;
        runs(&db, 8411).await;
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("8411 replaced"), "{reason}");

        db.execute_unprepared(&format!(
            "UPDATE deployments SET context_vars = '{}'::jsonb WHERE id = 8411",
            recovery(8400)
        ))
        .await
        .unwrap();
        created(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert_eq!(state_of(&db, 8411).await, "completed");
    }

    /// Somebody's own deployment is on its way: the update waits for it. The
    /// source's earlier update is not somebody else's, and is replaced. A
    /// deployment that was created and never planned runs nothing and is not
    /// waited for.
    #[tokio::test]
    async fn an_update_waits_for_other_work_and_replaces_only_its_own() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        deployment(&db, 8401, "running", "1 minute", serde_json::json!({})).await;
        let reason = superseded(deliver(&db, ENVIRONMENT, &trigger(5, 'b')).await);
        assert!(reason.contains("8401"), "{reason}");
        assert_eq!(state_of(&db, 8401).await, "running");
        assert_asked_for_again_later(&db, "8401").await;

        db.execute_unprepared(&format!(
            "UPDATE environment_image_sources SET last_attempt_seq = 6; \
             UPDATE deployments SET context_vars = '{{\"image_source_id\": {SOURCE}, \
                 \"image_attempt\": 5}}'::jsonb WHERE id = 8401; \
             INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
                 created_at, updated_at) \
             VALUES (8402, {PROJECT}, {ENVIRONMENT}, 'shop-left', 'pending', '{{}}'::jsonb, \
                 now() - interval '10 minutes', now())"
        ))
        .await
        .unwrap();
        created(deliver(&db, ENVIRONMENT, &trigger(6, 'b')).await);
        assert_eq!(state_of(&db, 8401).await, "cancelled");
    }

    #[test]
    fn only_a_scans_own_request_is_keyed_by_its_attempt() {
        let job = |image_automation, recovery_of_deployment_id| DeployImageRequestedJob {
            project_id: PROJECT,
            target_environment_id: Some(ENVIRONMENT),
            image_ref: "ghcr.io/org/app:manual".to_string(),
            health_check_path: None,
            command: None,
            recovery_of_deployment_id,
            continues_deployment_id: None,
            yields_to_newer: false,
            docker_socket_authorized: false,
            image_automation,
        };
        let durable = uuid::Uuid::new_v4();

        // A scan's request, from the durable queue or the in-memory one.
        for durable_job_id in [None, Some(durable)] {
            assert!(matches!(
                super::duplicate_key(&job(Some(trigger(5, 'b')), None), durable_job_id),
                DeploymentDuplicateKey::ImageAttempt(found) if found == trigger(5, 'b')
            ));
        }
        // Everything else is keyed exactly as before.
        for image_automation in [None, Some(trigger(5, 'b'))] {
            let recovery = job(image_automation, Some(77));
            assert!(matches!(
                super::duplicate_key(&recovery, Some(durable)),
                DeploymentDuplicateKey::DurableCommand(id) if id == durable
            ));
            assert!(matches!(
                super::duplicate_key(&recovery, None),
                DeploymentDuplicateKey::Image(image) if image == "ghcr.io/org/app:manual"
            ));
        }
        assert!(matches!(
            super::duplicate_key(&job(None, None), Some(durable)),
            DeploymentDuplicateKey::DurableCommand(id) if id == durable
        ));
        assert!(matches!(
            super::duplicate_key(&job(None, None), None),
            DeploymentDuplicateKey::Image(image) if image == "ghcr.io/org/app:manual"
        ));
    }

    /// A request that names no image source (a template, a manual image
    /// deploy) is not checked against one, whatever state the environment's
    /// source is in.
    #[tokio::test]
    async fn a_request_without_an_image_trigger_is_not_checked_against_the_source() {
        let Some((_test, db)) = following(Some(5)).await else {
            return;
        };
        db.execute_unprepared("UPDATE environment_image_sources SET paused = true")
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let image_ref = "ghcr.io/org/app:manual".to_string();

        let outcome = JobProcessorService::create_deployment_with_generation_fence(
            &db,
            PROJECT,
            ENVIRONMENT,
            None,
            DeploymentDuplicateKey::Image(image_ref.clone()),
            deployments::ActiveModel {
                project_id: Set(PROJECT),
                environment_id: Set(ENVIRONMENT),
                slug: Set("shop-manual".to_string()),
                state: Set("pending".to_string()),
                metadata: Set(Some(Default::default())),
                image_name: Set(Some(image_ref)),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await;

        created(outcome);
        let stored = source(&db).await;
        assert_eq!(stored.last_attempt_settled_at, None);
        assert_eq!(stored.last_attempt_seq, Some(5));
    }
}
