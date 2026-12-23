// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The optional check on the image of a `job` run.

use super::*;
use sea_orm::ConnectionTrait;

/// A run starts a container of its own, so its image is checked like a
/// replica's, and it runs the image that was checked.
#[tokio::test]
async fn a_job_run_uses_the_checked_image_and_a_refused_one_does_not_start() {
    struct Answers(Result<Option<String>, String>, ImageUse);
    #[async_trait]
    impl ImageCheck for Answers {
        async fn check(
            &self,
            image: &str,
            image_use: ImageUse,
        ) -> Result<Option<String>, ImageCheckError> {
            assert_eq!(image, "registry.example.test/shop:41");
            assert_eq!(image_use, self.1);
            self.0
                .clone()
                .map_err(|reason| ImageCheckError::Refused { reason })
        }
    }

    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Allow).await;
    let environment = environments::Entity::find_by_id(cron.environment_id)
        .one(db.as_ref())
        .await
        .expect("query")
        .expect("environment");
    let image_use = ImageUse {
        project_id: cron.project_id,
        environment_id: cron.environment_id,
        deployment_id: environment.current_deployment_id.expect("deployed"),
        node_id: None,
    };
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let due = Utc::now() - chrono::Duration::seconds(5);

    let refusing = cron_service(&db);
    let plane = nodeless_plane(&db);
    refusing.set_workload_plane(plane.clone());
    refusing.set_image_check(Arc::new(Answers(Err("not signed".to_string()), image_use)));
    refusing
        .dispatch_job(&cron, due, Utc::now())
        .await
        .expect("recorded");
    assert!(plane.list_active(&owner).await.expect("active").is_empty());
    let executions = executions_of(db.as_ref(), cron.id).await;
    assert_eq!(executions.len(), 1);
    assert_eq!(
        executions[0].state.as_deref(),
        Some(cron_executions::STATE_FAILED)
    );
    assert_eq!(
        executions[0].error_message.as_deref(),
        Some("ImageRefused: not signed")
    );

    let admitting = cron_service(&db);
    admitting.set_workload_plane(plane.clone());
    admitting.set_image_check(Arc::new(Answers(
        Ok(Some("sha256:checked".to_string())),
        image_use,
    )));
    admitting
        .dispatch_job(&cron, due, Utc::now())
        .await
        .expect("dispatched");
    let active = plane.list_active(&owner).await.expect("active");
    assert_eq!(active.len(), 1);
    assert_eq!(
        active[0].spec.artifact,
        temps_workload::Artifact::oci("sha256:checked")
    );
}

/// What happens to a cron while its image is being checked.
enum Meanwhile {
    /// Another server starts the run of it due at this time.
    AnotherRun(Box<(DatabaseCronConfigService, crons::Model, DateTime<Utc>)>),
    Time(Duration),
    /// The table of runs cannot be read for this long after the check.
    BusyDatabase(Arc<DatabaseConnection>, Duration),
    Removed(Arc<DatabaseConnection>, i32),
}

#[async_trait]
impl ImageCheck for Meanwhile {
    async fn check(&self, _: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
        match self {
            Self::AnotherRun(run) => run
                .0
                .dispatch_job(&run.1, run.2, run.2)
                .await
                .expect("another run"),
            Self::Time(time) => tokio::time::sleep(*time).await,
            Self::BusyDatabase(db, time) => {
                let (busy, time) = (db.begin().await.expect("begun"), *time);
                busy.execute_unprepared("LOCK TABLE workloads IN ACCESS EXCLUSIVE MODE")
                    .await
                    .expect("locked");
                tokio::spawn(async move {
                    tokio::time::sleep(time).await;
                    busy.commit().await.expect("released");
                });
            }
            Self::Removed(db, cron) => {
                crons::Entity::update_many()
                    .col_expr(crons::Column::DeletedAt, Expr::value(Utc::now()))
                    .filter(crons::Column::Id.eq(*cron))
                    .exec(db.as_ref())
                    .await
                    .expect("removed");
            }
        }
        Ok(Some("sha256:checked".to_string()))
    }
}

/// A check can take minutes, so whether the run may start is decided after it.
#[tokio::test]
async fn a_run_does_not_start_on_what_was_true_before_its_image_was_checked() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Forbid).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let plane = nodeless_plane(&db);
    let another_server = cron_service(&db);
    another_server.set_workload_plane(plane.clone());
    // Due exactly as long ago as the starting deadline allows.
    let now = Utc::now();
    let deadline = cron.starting_deadline_seconds.expect("a starting deadline");
    let due = now - chrono::Duration::seconds(i64::from(deadline));

    let mut recorded = 0;
    for (meanwhile, active_after, reason) in [
        (
            Meanwhile::Time(Duration::from_millis(10)),
            0,
            Some("MissedStartingDeadline"),
        ),
        (
            Meanwhile::BusyDatabase(db.clone(), Duration::from_millis(1500)),
            0,
            Some("MissedStartingDeadline"),
        ),
        (
            Meanwhile::AnotherRun(Box::new((another_server, cron.clone(), now))),
            1,
            Some("ConcurrencyForbidden"),
        ),
        (Meanwhile::Removed(db.clone(), cron.id), 0, None),
    ] {
        for run in plane.list_active(&owner).await.expect("active") {
            plane
                .delete(run.id, "Test", "the next case starts without a run")
                .await
                .expect("deleted");
        }
        let due = match meanwhile {
            Meanwhile::Time(_) => due,
            // A second to spare, which only the wait for the table uses up.
            Meanwhile::BusyDatabase(..) => due + chrono::Duration::seconds(1),
            _ => now,
        };
        let service = cron_service(&db);
        service.set_workload_plane(plane.clone());
        service.set_image_check(Arc::new(meanwhile));
        service
            .dispatch_job(&cron, due, now)
            .await
            .expect("decided");

        let active = plane.list_active(&owner).await.expect("active");
        assert_eq!(active.len(), active_after, "{reason:?}");
        assert!(
            active
                .iter()
                .all(|run| run.spec.artifact != temps_workload::Artifact::oci("sha256:checked")),
            "{reason:?}"
        );
        let executions = executions_of(db.as_ref(), cron.id).await;
        let skipped: Vec<_> = executions
            .iter()
            .filter(|run| run.state.as_deref() == Some(cron_executions::STATE_SKIPPED))
            .collect();
        recorded += usize::from(reason.is_some());
        assert_eq!(skipped.len(), recorded, "{reason:?}");
        if let (Some(reason), Some(last)) = (reason, skipped.last()) {
            assert!(
                last.error_message
                    .as_deref()
                    .is_some_and(|message| message.starts_with(reason)),
                "{last:?}"
            );
        }
    }
}

/// `replace` stops a run to make room for the next one, not for none.
#[tokio::test]
async fn a_refused_image_does_not_stop_the_run_it_was_to_replace() {
    struct Refuses;
    #[async_trait]
    impl ImageCheck for Refuses {
        async fn check(&self, _: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
            Err(ImageCheckError::Refused {
                reason: "not signed".to_string(),
            })
        }
    }
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let plane = nodeless_plane(&db);
    let service = cron_service(&db);
    service.set_workload_plane(plane.clone());
    let due = Utc::now();
    service
        .dispatch_job(&cron, due, due)
        .await
        .expect("dispatched");
    let running = plane.list_active(&owner).await.expect("active");
    assert_eq!(running.len(), 1);

    let refusing = cron_service(&db);
    refusing.set_workload_plane(plane.clone());
    refusing.set_image_check(Arc::new(Refuses));
    let next = due + chrono::Duration::minutes(1);
    refusing
        .dispatch_job(&cron, next, next)
        .await
        .expect("recorded");

    let active = plane.list_active(&owner).await.expect("active");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, running[0].id);
}

/// Lets every image run by an ID of its own, and changes something about the
/// cron during the first check.
struct ChangesOnce {
    db: Arc<DatabaseConnection>,
    cron: crons::Model,
    change: Change,
    asked: std::sync::Mutex<Vec<(String, i32)>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// Another deployment, of another image, becomes the current one.
    Deployment,
    /// The deployment's container is replaced.
    Container,
    /// The cron is no longer to replace its active run.
    Policy,
}

#[async_trait]
impl ImageCheck for ChangesOnce {
    async fn check(
        &self,
        image: &str,
        image_use: ImageUse,
    ) -> Result<Option<String>, ImageCheckError> {
        let first = {
            let mut asked = self.asked.lock().expect("not poisoned");
            asked.push((image.to_string(), image_use.deployment_id));
            asked.len() == 1
        };
        let db = self.db.as_ref();
        if first && self.change == Change::Policy {
            crons::Entity::update_many()
                .col_expr(
                    crons::Column::ConcurrencyPolicy,
                    Expr::value(CronConcurrencyPolicy::Forbid.as_str()),
                )
                .filter(crons::Column::Id.eq(self.cron.id))
                .exec(db)
                .await
                .expect("edited");
        } else if first {
            deployment_containers::Entity::update_many()
                .col_expr(
                    deployment_containers::Column::DeletedAt,
                    Expr::value(Utc::now()),
                )
                .filter(deployment_containers::Column::DeploymentId.eq(image_use.deployment_id))
                .exec(db)
                .await
                .expect("retired");
            let deployment_id = if self.change == Change::Deployment {
                let deployment = deployments::ActiveModel {
                    project_id: Set(self.cron.project_id),
                    environment_id: Set(self.cron.environment_id),
                    slug: Set("the-next-deployment".to_string()),
                    state: Set("deployed".to_string()),
                    image_name: Set(Some("registry.example.test/shop:42".to_string())),
                    metadata: Set(Some(deployments::DeploymentMetadata::default())),
                    created_at: Set(Utc::now()),
                    updated_at: Set(Utc::now()),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("deployed");
                environments::Entity::update_many()
                    .col_expr(
                        environments::Column::CurrentDeploymentId,
                        Expr::value(deployment.id),
                    )
                    .filter(environments::Column::Id.eq(self.cron.environment_id))
                    .exec(db)
                    .await
                    .expect("current");
                deployment.id
            } else {
                image_use.deployment_id
            };
            deployment_containers::ActiveModel {
                deployment_id: Set(deployment_id),
                container_id: Set("the-next-container".to_string()),
                container_name: Set("the-next-container".to_string()),
                container_port: Set(Some(3000)),
                deployed_at: Set(Utc::now()),
                created_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("started");
        }
        Ok(Some(format!("sha256:of-{image}")))
    }
}

/// The answer is about one image in one deployment, and what the run takes
/// from the cron and the deployment has to be there when it starts.
#[tokio::test]
async fn a_run_starts_from_the_cron_and_deployment_that_are_current_after_the_check() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let plane = nodeless_plane(&db);
    let start = Utc::now();
    let service = cron_service(&db);
    service.set_workload_plane(plane.clone());
    service
        .dispatch_job(&cron, start, start)
        .await
        .expect("dispatched");

    for (minutes, change, checked) in [
        (1, Change::Container, &["registry.example.test/shop:41"][..]),
        (
            2,
            Change::Deployment,
            &[
                "registry.example.test/shop:41",
                "registry.example.test/shop:42",
            ][..],
        ),
        (3, Change::Policy, &["registry.example.test/shop:42"][..]),
    ] {
        let before = plane.list_active(&owner).await.expect("active");
        assert_eq!(before.len(), 1, "{change:?}");
        let check = Arc::new(ChangesOnce {
            db: db.clone(),
            cron: cron.clone(),
            change,
            asked: Default::default(),
        });
        let service = cron_service(&db);
        service.set_workload_plane(plane.clone());
        service.set_image_check(check.clone());
        let due = start + chrono::Duration::minutes(minutes);
        service
            .dispatch_job(&cron, due, due)
            .await
            .expect("decided");

        let asked = check.asked.lock().expect("not poisoned").clone();
        let images: Vec<_> = asked.iter().map(|(image, _)| image.as_str()).collect();
        assert_eq!(images, checked, "{change:?}");
        let active = plane.list_active(&owner).await.expect("active");
        assert_eq!(active.len(), 1, "{change:?}");
        if change == Change::Policy {
            assert_eq!(active[0].id, before[0].id, "forbid stops nothing");
            continue;
        }
        let (image, deployment_id) = asked.last().expect("asked");
        assert_eq!(active[0].name, run_name(cron.id, due), "{change:?}");
        assert_eq!(
            active[0].spec.artifact,
            temps_workload::Artifact::oci(format!("sha256:of-{image}")),
            "{change:?}"
        );
        assert!(
            active[0].spec.env.imports[0].ends_with(":the-next-container"),
            "{change:?}: {:?}",
            active[0].spec.env.imports
        );
        let container = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::DeletedAt.is_null())
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("a running container");
        assert_eq!(container.deployment_id, *deployment_id, "{change:?}");
    }
    let last = executions_of(db.as_ref(), cron.id).await;
    assert!(last
        .last()
        .and_then(|run| run.error_message.as_deref())
        .is_some_and(|message| message.starts_with("ConcurrencyForbidden")));
}

/// Two servers can check two runs of one cron at a time. The earlier run may
/// be done second, and is not to stop the one that came after it.
#[tokio::test]
async fn a_slow_check_does_not_let_a_run_replace_a_later_one() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Replace).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let plane = nodeless_plane(&db);
    let due = Utc::now();
    let mut stopped = None;
    for (other_due, replaced) in [
        (due - chrono::Duration::minutes(1), true),
        (due + chrono::Duration::minutes(1), false),
    ] {
        if let Some(run) = stopped {
            plane
                .delete(run, "Test", "the next case starts without a run")
                .await
                .expect("deleted");
        }
        let another_server = cron_service(&db);
        another_server.set_workload_plane(plane.clone());
        let service = cron_service(&db);
        service.set_workload_plane(plane.clone());
        service.set_image_check(Arc::new(Meanwhile::AnotherRun(Box::new((
            another_server,
            cron.clone(),
            other_due,
        )))));
        service
            .dispatch_job(&cron, due, due)
            .await
            .expect("decided");

        let active = plane.list_active(&owner).await.expect("active");
        assert_eq!(active.len(), 1, "{other_due}");
        let expected = if replaced { due } else { other_due };
        assert_eq!(active[0].name, run_name(cron.id, expected));
        stopped = Some(active[0].id);
    }
    let executions = executions_of(db.as_ref(), cron.id).await;
    let skipped: Vec<_> = executions
        .iter()
        .filter(|run| run.state.as_deref() == Some(cron_executions::STATE_SKIPPED))
        .collect();
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0]
        .error_message
        .as_deref()
        .is_some_and(|message| message.starts_with("Superseded")));
}

/// A run waits for the answer in one of the few slots all crons share.
#[tokio::test(start_paused = true)]
async fn a_check_that_never_answers_gives_its_slot_back() {
    struct Hangs;
    #[async_trait]
    impl ImageCheck for Hangs {
        async fn check(&self, _: &str, _: ImageUse) -> Result<Option<String>, ImageCheckError> {
            std::future::pending().await
        }
    }
    let image_use = ImageUse {
        project_id: 1,
        environment_id: 2,
        deployment_id: 3,
        node_id: None,
    };

    let outcome = tokio::time::timeout(
        Duration::from_secs(60 * 60),
        check_job_image(
            &Hangs,
            "shop:41",
            image_use,
            tokio::time::Instant::now() + JOB_IMAGE_CHECK_TIMEOUT,
        ),
    )
    .await
    .expect("the wait is bounded");

    assert!(matches!(outcome, Err(ImageCheckError::TooSlow { .. })));
}

/// A deployment made by tag runs the digest it resolved, and so do its runs:
/// the tag may name another image by the time a cron is due. A deployment
/// without a digest, one from before it was recorded or of an image built
/// here, keeps running by name.
#[tokio::test]
async fn a_run_uses_the_digest_its_deployment_resolved() {
    let Some(test_db) = database_or_skip().await else {
        return;
    };
    let db = test_db.connection_arc();
    let cron = job_cron_fixture(&db, CronConcurrencyPolicy::Allow).await;
    let owner = Owner::new(CRON_OWNER_KIND, i64::from(cron.id));
    let deployment_id = environments::Entity::find_by_id(cron.environment_id)
        .one(db.as_ref())
        .await
        .expect("query")
        .expect("environment")
        .current_deployment_id
        .expect("deployed");
    let pinned = format!("registry.example.test/shop@sha256:{}", "a".repeat(64));
    deployment_containers::Entity::update_many()
        .col_expr(
            deployment_containers::Column::ImageName,
            Expr::value(pinned.clone()),
        )
        .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
        .exec(db.as_ref())
        .await
        .expect("container image");

    let plane = nodeless_plane(&db);
    let service = cron_service(&db);
    service.set_workload_plane(plane.clone());
    let start = Utc::now();
    for (minute, resolved, runs) in [
        (0, None, "registry.example.test/shop:41"),
        (1, Some(pinned.clone()), pinned.as_str()),
    ] {
        deployments::Entity::update_many()
            .col_expr(deployments::Column::ResolvedImage, Expr::value(resolved))
            .filter(deployments::Column::Id.eq(deployment_id))
            .exec(db.as_ref())
            .await
            .expect("resolved image");
        let due = start + chrono::Duration::minutes(minute);
        service
            .dispatch_job(&cron, due, due)
            .await
            .expect("dispatched");
        let active = plane.list_active(&owner).await.expect("active");
        let run = active
            .iter()
            .find(|run| run.name == run_name(cron.id, due))
            .expect("the run");
        assert_eq!(run.spec.artifact, temps_workload::Artifact::oci(runs));
    }
}
