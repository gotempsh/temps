// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Rollback and promotion of a deployment that recorded its image digest.

use std::sync::Arc;

use super::tests::{
    configure_test_service_for_http_readiness, create_deployment_service_for_test, setup_test_data,
};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use temps_database::DbConnection;
use temps_entities::{deployments, environments, projects, upstream_config::UpstreamList};
use temps_test_utils::TestDatabase;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TAG: &str = "registry.example.com/team/app:main";
const PINNED: &str = "registry.example.com/team/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A finished deployment of [`TAG`], which recorded [`PINNED`].
async fn image_deployment(
    db: &Arc<DbConnection>,
) -> Result<(projects::Model, environments::Model, deployments::Model), Box<dyn std::error::Error>>
{
    let (project, environment, deployment) = setup_test_data(db).await?;
    let mut project: projects::ActiveModel = project.into();
    project.source_type = Set(temps_entities::source_type::SourceType::DockerImage);
    let project = project.update(db.as_ref()).await?;
    let mut deployment: deployments::ActiveModel = deployment.into();
    deployment.image_name = Set(Some(TAG.to_string()));
    deployment.resolved_image = Set(Some(PINNED.to_string()));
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
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping the recorded digest test: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let db = test_db.connection_arc();
    let (project, _, source) = image_deployment(&db).await?;
    let target = second_environment(&db, project.id).await?;
    let service = create_deployment_service_for_test(db.clone());
    configure_test_service_for_http_readiness(&service).await?;

    let rollback = service
        .rollback_to_deployment(project.id, source.id)
        .await?
        .id;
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
        // Console and CLI show the requested tag from here.
        let metadata = row.metadata.ok_or("no metadata")?;
        assert_eq!(metadata.external_image_ref.as_deref(), Some(TAG));
        assert_eq!(
            metadata.deployment_source_type,
            Some(temps_entities::source_type::SourceType::DockerImage)
        );
    }
    Ok(())
}
