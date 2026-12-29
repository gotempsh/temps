// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Rollback, promotion and requests under a gate on workload sources.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};
use temps_core::{
    FollowedImage, GateDecision, WorkloadSource, WorkloadSourceError, WorkloadSourceGate,
    WorkloadSourceScope, WorkloadSources,
};
use temps_database::DbConnection;
use temps_entities::{deployments, environments, projects, upstream_config::UpstreamList};
use temps_test_utils::TestDatabase;

use super::tests::{
    configure_test_service_for_http_readiness, create_deployment_service_for_test, setup_test_data,
};
use super::{DeploymentError, DeploymentService};

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(crate) const TAG: &str = "registry.example.com/team/app:main";
pub(crate) const PINNED: &str = "registry.example.com/team/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn refuse_when(
    service: &mut DeploymentService,
    refuses: impl Fn(WorkloadSourceScope, &WorkloadSource) -> bool + Send + Sync + 'static,
) {
    service.workload_sources = WorkloadSources::gated_by(Arc::new(
        move |scope: WorkloadSourceScope, sources: &[WorkloadSource]| match sources
            .iter()
            .find(|source| refuses(scope, source))
        {
            Some(source) => GateDecision::Block {
                reason: format!("refused {source:?}"),
            },
            None => GateDecision::Allow,
        },
    ));
}

/// Accept only digests, in one environment.
fn require_digest_in(service: &mut DeploymentService, environment: i32) {
    refuse_when(service, move |scope, source| {
        scope.environment_id == Some(environment)
            && matches!(source, WorkloadSource::Image { reference, .. } if !reference.contains('@'))
    });
}

/// Accepts every image a person named and none that a scan chose.
pub(crate) struct NothingFollowed;

#[async_trait::async_trait]
impl WorkloadSourceGate for NothingFollowed {
    async fn check(
        &self,
        _: WorkloadSourceScope,
        _: &[WorkloadSource],
    ) -> Result<GateDecision, Box<dyn std::error::Error + Send + Sync>> {
        Ok(GateDecision::Allow)
    }

    async fn check_followed_image(
        &self,
        _: WorkloadSourceScope,
        image: &FollowedImage,
    ) -> Result<GateDecision, Box<dyn std::error::Error + Send + Sync>> {
        Ok(GateDecision::Block {
            reason: format!("{} follows {}", image.reference, image.follows),
        })
    }
}

fn assert_refused(error: &DeploymentError, source: &str) {
    assert!(
        matches!(
            error,
            DeploymentError::SourceRefused(WorkloadSourceError::Refused { reason })
                if reason.contains(source)
        ),
        "{error:?}"
    );
}

/// `None`, said out loud, where no database can be started.
pub(crate) async fn database() -> Result<Option<TestDatabase>, Box<dyn std::error::Error>> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Ok(Some(database)),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker unavailable; skipping: {error}");
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// A finished deployment of [`TAG`], which recorded `resolved`.
async fn image_deployment(
    db: &Arc<DbConnection>,
    resolved: Option<&str>,
) -> Result<(projects::Model, environments::Model, deployments::Model), Box<dyn std::error::Error>>
{
    let (project, environment, deployment) = setup_test_data(db).await?;
    let mut project: projects::ActiveModel = project.into();
    project.source_type = Set(temps_entities::source_type::SourceType::DockerImage);
    let project = project.update(db.as_ref()).await?;
    let mut deployment: deployments::ActiveModel = deployment.into();
    deployment.image_name = Set(Some(TAG.to_string()));
    deployment.resolved_image = Set(resolved.map(str::to_string));
    deployment.metadata = Set(Some(deployments::DeploymentMetadata {
        external_image_ref: Some(TAG.to_string()),
        deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
        ..Default::default()
    }));
    Ok((project, environment, deployment.update(db.as_ref()).await?))
}

async fn second_environment(
    db: &DbConnection,
    project_id: i32,
) -> Result<environments::Model, sea_orm::DbErr> {
    let now = chrono::Utc::now();
    environments::ActiveModel {
        project_id: Set(project_id),
        name: Set("Promotion Target".to_string()),
        slug: Set("promotion-target".to_string()),
        host: Set("promotion-target.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("promotion-target.example.com".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
}

/// What a rollback or promotion starts is the digest the first deployment
/// resolved, not what the tag names by now, and the new deployment records it.
#[tokio::test]
async fn a_rollback_and_a_promotion_run_the_recorded_digest() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, source) = image_deployment(&db, Some(PINNED)).await?;
    let target = second_environment(&db, project.id).await?;
    let mut service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;
    require_digest_in(&mut service, environment.id);

    let rollback = service
        .rollback_to_deployment(project.id, source.id)
        .await?
        .id;
    require_digest_in(&mut service, target.id);
    let promotion = service
        .promote_deployment(project.id, source.id, target.id)
        .await?
        .id;

    for id in [rollback, promotion] {
        let row = deployments::Entity::find_by_id(id)
            .one(db.as_ref())
            .await?
            .ok_or("the new deployment was not stored")?;
        assert_eq!(row.image_name.as_deref(), Some(TAG));
        assert_eq!(row.resolved_image.as_deref(), Some(PINNED));
    }
    Ok(())
}

#[tokio::test]
async fn a_rollback_or_promotion_without_a_digest_is_refused_under_the_rule() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, source) = image_deployment(&db, None).await?;
    let target = second_environment(&db, project.id).await?;
    let mut service = create_deployment_service_for_test(db.clone());
    let before = deployments::Entity::find().count(db.as_ref()).await?;

    require_digest_in(&mut service, environment.id);
    let error = service
        .rollback_to_deployment(project.id, source.id)
        .await
        .map(|deployment| deployment.id)
        .expect_err("the rollback must be refused");
    assert_refused(&error, TAG);

    // The rule of the environment it goes to counts, not of the one it
    // comes from.
    require_digest_in(&mut service, target.id);
    let error = service
        .promote_deployment(project.id, source.id, target.id)
        .await
        .map(|deployment| deployment.id)
        .expect_err("the promotion must be refused");
    assert_refused(&error, TAG);

    assert_eq!(
        deployments::Entity::find().count(db.as_ref()).await?,
        before,
        "a refusal must not leave a deployment behind"
    );
    Ok(())
}

/// The person asking gets the refusal, and nothing is queued.
#[tokio::test]
async fn a_tag_is_refused_when_it_is_requested() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, _) = image_deployment(&db, None).await?;
    let mut service = create_deployment_service_for_test(db);
    require_digest_in(&mut service, environment.id);

    let error = service
        .trigger_image_deployment(
            project.id,
            Some(environment.id),
            TAG.to_string(),
            None,
            None,
        )
        .await
        .expect_err("a tag must be refused");
    assert_refused(&error, TAG);
    service
        .check_requested_image(project.id, environment.id, PINNED)
        .await?;
    Ok(())
}

fn turn_off(service: &mut DeploymentService, refused: WorkloadSource) {
    refuse_when(service, move |_, source| *source == refused);
}

/// An image that was built or uploaded here is started again by a rollback
/// or a promotion only while the server still accepts such images.
#[tokio::test]
async fn an_image_from_a_source_that_was_turned_off_is_not_used_again() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, _, deployment) = image_deployment(&db, None).await?;
    let target = second_environment(&db, project.id).await?;
    let mut service = create_deployment_service_for_test(db.clone());
    let before = deployments::Entity::find().count(db.as_ref()).await?;

    for (image, metadata, origin) in [
        (
            "temps.internal/project-1/app:1",
            deployments::DeploymentMetadata {
                image_uploaded_locally: true,
                ..Default::default()
            },
            WorkloadSource::ImageUpload,
        ),
        (
            "app-1:latest",
            deployments::DeploymentMetadata {
                deployment_source_type: Some(
                    temps_entities::source_type::SourceType::UploadedSource,
                ),
                ..Default::default()
            },
            WorkloadSource::SourceBuild,
        ),
    ] {
        let mut row: deployments::ActiveModel = deployment.clone().into();
        row.image_name = Set(Some(image.to_string()));
        row.metadata = Set(Some(metadata));
        row.update(db.as_ref()).await?;
        turn_off(&mut service, origin.clone());

        let error = service
            .rollback_to_deployment(project.id, deployment.id)
            .await
            .map(|deployment| deployment.id)
            .expect_err("the rollback must be refused");
        assert_refused(&error, &format!("{origin:?}"));
        let error = service
            .promote_deployment(project.id, deployment.id, target.id)
            .await
            .map(|deployment| deployment.id)
            .expect_err("the promotion must be refused");
        assert_refused(&error, &format!("{origin:?}"));
    }
    assert_eq!(
        deployments::Entity::find().count(db.as_ref()).await?,
        before,
        "a refusal must not leave a deployment behind"
    );
    Ok(())
}

/// The person asking for a git deployment is told, and nothing is queued.
#[tokio::test]
async fn a_git_deployment_is_refused_when_it_is_requested() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, _) = setup_test_data(&db).await?;
    let mut service = create_deployment_service_for_test(db);

    for origin in [WorkloadSource::Git, WorkloadSource::SourceBuild] {
        turn_off(&mut service, origin.clone());
        let error = service
            .trigger_pipeline(
                project.id,
                environment.id,
                Some("main".to_string()),
                None,
                None,
            )
            .await
            .expect_err("a git deployment must be refused");
        assert_refused(&error, &format!("{origin:?}"));
    }
    Ok(())
}

/// Taking a node out of service moves a workload that already runs, which is
/// not a new use of its repository.
#[tokio::test]
async fn a_git_workload_is_moved_while_git_is_refused() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, deployment) = setup_test_data(&db).await?;
    let mut service = create_deployment_service_for_test(db);
    turn_off(&mut service, WorkloadSource::Git);
    let mut queue = service.queue_service.subscribe();

    service
        .redeploy_environment(project.id, environment.id, deployment.id)
        .await?;

    let job = loop {
        if let temps_core::Job::GitPushEvent(job) = queue.recv().await? {
            break job;
        }
    };
    assert_eq!(job.continues_deployment_id, Some(deployment.id));
    assert_eq!(job.recovery_of_deployment_id, None);
    Ok(())
}

/// Asked before a second person is: with the answer the rollback or the
/// promotion itself would get.
#[tokio::test]
async fn running_a_deployment_again_can_be_asked_about_beforehand() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, source) = image_deployment(&db, None).await?;
    let target = second_environment(&db, project.id).await?;
    let mut service = create_deployment_service_for_test(db);

    // The rule of the environment it goes to counts.
    require_digest_in(&mut service, target.id);
    service
        .check_reuse(&project, &source, environment.id, true)
        .await?;
    let error = service
        .check_reuse(&project, &source, target.id, false)
        .await
        .expect_err("the promotion would be refused");
    assert_refused(&error, TAG);

    // A rollback whose record names no image builds the commit again, and a
    // promotion of it has nothing to run.
    let mut git_project = project;
    git_project.source_type = temps_entities::source_type::SourceType::Git;
    let mut unnamed = source;
    unnamed.image_name = None;
    unnamed.commit_sha = Some("0123456789abcdef".to_string());
    turn_off(&mut service, WorkloadSource::Git);
    let error = service
        .check_reuse(&git_project, &unnamed, environment.id, true)
        .await
        .expect_err("the rebuild would be refused");
    assert_refused(&error, "Git");
    service
        .check_reuse(&git_project, &unnamed, target.id, false)
        .await?;
    Ok(())
}

/// Store why `deployment` exists and what it was asked to run.
async fn asked_for_by(
    db: &DbConnection,
    deployment: deployments::Model,
    image: &str,
    context: serde_json::Value,
) -> Result<deployments::Model, sea_orm::DbErr> {
    let mut deployment: deployments::ActiveModel = deployment.into();
    deployment.image_name = Set(Some(image.to_string()));
    deployment.metadata = Set(Some(deployments::DeploymentMetadata {
        external_image_ref: Some(image.to_string()),
        deployment_source_type: Some(temps_entities::source_type::SourceType::DockerImage),
        ..Default::default()
    }));
    deployment.context_vars = Set(Some(context));
    deployment.update(db).await
}

/// Who chose an image stays with it: a rollback, a promotion and a move to
/// another node run what was chosen for an earlier deployment.
#[tokio::test]
async fn an_image_a_scan_chose_stays_one_when_it_is_run_again() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, environment, deployment) = image_deployment(&db, Some(PINNED)).await?;
    let target = second_environment(&db, project.id).await?;
    let mut service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;
    let scan = serde_json::json!({"trigger": "image_automation", "image_tag": "main"});
    let chosen = asked_for_by(db.as_ref(), deployment, PINNED, scan).await?;

    // Without a rule about scans it is rolled back and promoted as before.
    refuse_when(&mut service, |_, _| false);
    let rollback = service
        .rollback_to_deployment(project.id, chosen.id)
        .await?
        .id;
    let promotion = service
        .promote_deployment(project.id, chosen.id, target.id)
        .await?
        .id;
    // The node it ran on was drained.
    let moved = {
        let mut row: deployments::ActiveModel = chosen.clone().into();
        row.id = sea_orm::NotSet;
        row.slug = Set("moved".to_string());
        row.context_vars = Set(Some(serde_json::json!({
            "trigger": "template_image", "continues_deployment_id": chosen.id
        })));
        row.insert(db.as_ref()).await?.id
    };
    let before = deployments::Entity::find().count(db.as_ref()).await?;

    service.workload_sources = WorkloadSources::gated_by(Arc::new(NothingFollowed));
    let why = format!("{PINNED} follows {TAG}");
    for id in [chosen.id, rollback, moved] {
        let error = service
            .rollback_to_deployment(project.id, id)
            .await
            .map(|deployment| deployment.id)
            .expect_err("the rollback must be refused");
        assert_refused(&error, &why);
        let error = service
            .promote_deployment(project.id, id, target.id)
            .await
            .map(|deployment| deployment.id)
            .expect_err("the promotion must be refused");
        assert_refused(&error, &why);
    }
    let error = service
        .rollback_to_deployment(project.id, promotion)
        .await
        .map(|deployment| deployment.id)
        .expect_err("the rollback of the promotion must be refused");
    assert_refused(&error, &why);
    let error = service
        .check_reuse(&project, &chosen, environment.id, true)
        .await
        .expect_err("a second person is not asked about it");
    assert_refused(&error, &why);
    assert_eq!(
        deployments::Entity::find().count(db.as_ref()).await?,
        before,
        "a refusal must not leave a deployment behind"
    );
    Ok(())
}

/// The same image is not one a scan chose when a person named it.
#[tokio::test]
async fn an_image_a_person_named_is_run_again_where_scans_may_not_choose() -> TestResult {
    let Some(test_db) = database().await? else {
        return Ok(());
    };
    let db = test_db.connection_arc();
    let (project, _, deployment) = image_deployment(&db, Some(PINNED)).await?;
    let target = second_environment(&db, project.id).await?;
    let mut service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;
    let person = serde_json::json!({"trigger": "remote_deploy", "source": "docker_image"});
    let named = asked_for_by(db.as_ref(), deployment, PINNED, person).await?;
    service.workload_sources = WorkloadSources::gated_by(Arc::new(NothingFollowed));

    let rollback = service
        .rollback_to_deployment(project.id, named.id)
        .await?
        .id;
    service.rollback_to_deployment(project.id, rollback).await?;
    service
        .promote_deployment(project.id, named.id, target.id)
        .await?;
    Ok(())
}
