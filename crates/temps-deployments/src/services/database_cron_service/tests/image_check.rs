// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The optional check on the image of a `job` run.

use super::*;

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

    let Ok(test_db) = TestDatabase::with_migrations().await else {
        println!("Docker not available, skipping");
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
        check_job_image(&Hangs, "shop:41", image_use),
    )
    .await
    .expect("the wait is bounded");

    assert!(matches!(outcome, Err(ImageCheckError::TooSlow { .. })));
}
