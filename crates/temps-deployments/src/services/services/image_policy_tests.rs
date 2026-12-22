// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Rollback, promotion and image requests under the image policy.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};
use temps_database::DbConnection;
use temps_entities::{deployments, environments, projects, upstream_config::UpstreamList};
use temps_test_utils::TestDatabase;
use temps_workload_images::{
    ImageAdmissionError, ImageAdmissionService, ImagePolicyError, ImageRules, ImageRulesSource,
    RuleOrigin,
};

use super::tests::{
    configure_test_service_for_http_readiness, create_deployment_service_for_test, setup_test_data,
};
use super::{DeploymentError, DeploymentService};
use crate::services::image_check::{ImageCheck, ImageCheckError, ImageUse};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TAG: &str = "registry.example.com/team/app:main";
const PINNED: &str = "registry.example.com/team/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The rule in one environment only.
struct RuleIn(i32);

#[async_trait]
impl ImageRulesSource for RuleIn {
    async fn rules(&self, environment_id: Option<i32>) -> Result<ImageRules, ImagePolicyError> {
        let applies = environment_id == Some(self.0);
        Ok(ImageRules {
            require_digest: applies.then_some(RuleOrigin::Environment {
                environment_id: self.0,
            }),
        })
    }
}

fn require_digest_in(service: &mut DeploymentService, environment_id: i32) {
    service.image_policy = ImageAdmissionService::new(Arc::new(RuleIn(environment_id)));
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

fn assert_no_recorded_digest(error: &DeploymentError, deployment_id: i32) {
    assert!(
        matches!(
            error,
            DeploymentError::ImageNotAllowed(ImageAdmissionError::DigestNotRecorded {
                deployment_id: refused,
                ..
            }) if *refused == deployment_id
        ),
        "{error:?}"
    );
}

/// What a rollback or promotion starts is the digest the first deployment
/// resolved, not what the tag names by now, and the new deployment records it.
#[tokio::test]
async fn a_rollback_and_a_promotion_run_the_recorded_digest() -> TestResult {
    let test_db = TestDatabase::with_migrations().await?;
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
    let test_db = TestDatabase::with_migrations().await?;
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
    assert_no_recorded_digest(&error, source.id);

    // The rule of the environment it goes to counts, not of the one it
    // comes from.
    require_digest_in(&mut service, target.id);
    let error = service
        .promote_deployment(project.id, source.id, target.id)
        .await
        .map(|deployment| deployment.id)
        .expect_err("the promotion must be refused");
    assert_no_recorded_digest(&error, source.id);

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
    let test_db = TestDatabase::with_migrations().await?;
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
    assert!(
        matches!(
            error,
            DeploymentError::ImageNotAllowed(ImageAdmissionError::DigestRequired { .. })
        ),
        "{error:?}"
    );
    service
        .check_requested_image(environment.id, PINNED)
        .await?;
    Ok(())
}

/// A `job` cron starts a new container of what is already deployed. No plugin
/// has to be installed for the policy to be asked.
#[tokio::test]
async fn a_job_run_is_held_to_the_policy() -> TestResult {
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let (project, environment, deployment) = image_deployment(&db, None).await?;
    let mut service = create_deployment_service_for_test(db.clone());
    let image_use = ImageUse {
        project_id: project.id,
        environment_id: environment.id,
        deployment_id: deployment.id,
        node_id: None,
    };

    assert_eq!(service.check(TAG, image_use).await?, None, "no rule");

    require_digest_in(&mut service, environment.id);
    let error = service
        .check(TAG, image_use)
        .await
        .expect_err("a tag without a recorded digest must be refused");
    let ImageCheckError::NotAllowed(error) = error else {
        panic!("{error:?}");
    };
    assert_no_recorded_digest(&error, deployment.id);

    // Not knowing what is deployed is not permission either.
    let unknown = ImageUse {
        deployment_id: deployment.id + 1,
        ..image_use
    };
    assert!(service.check(TAG, unknown).await.is_err());

    let mut recorded: deployments::ActiveModel = deployment.clone().into();
    recorded.resolved_image = Set(Some(PINNED.to_string()));
    recorded.update(db.as_ref()).await?;
    assert_eq!(service.check(PINNED, image_use).await?, None);

    // An image built here came from no registry and has no digest there.
    let mut built: deployments::ActiveModel = deployment.into();
    built.resolved_image = Set(None);
    built.image_name = Set(Some("shop-7:latest".to_string()));
    built.metadata = Set(Some(deployments::DeploymentMetadata {
        deployment_source_type: Some(temps_entities::source_type::SourceType::Git),
        ..Default::default()
    }));
    built.update(db.as_ref()).await?;
    assert_eq!(service.check("shop-7:latest", image_use).await?, None);
    Ok(())
}
