// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A deploy request (remote image, uploaded image, static bundle) whose
//! deployment was created and then could not be planned: the deployment is
//! failed and its failure announced, once.

use axum::http::StatusCode;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use temps_entities::deployments::{self, DeploymentMetadata};
use temps_entities::types::JobStatus;
use temps_entities::upstream_config::UpstreamList;
use temps_entities::{deployment_jobs, environments, projects};
use temps_test_utils::TestDatabase;

use super::super::refuse_unplanned_deployment;
use crate::handlers::deployments::tests::create_test_app_state_for_http;

/// What a planner's error can look like: it names a node, and the address
/// it could not reach carries a credential.
const PLANNING_ERROR: &str = "No node can run this deployment: node 'worker-2' is listed in \
                              target_nodes but is offline (last seen through \
                              https://agent:s3cr3t-token@worker-2.internal.example:7443)";

async fn pending_deployment(
    db: &sea_orm::DatabaseConnection,
    environment: &environments::Model,
    slug: &str,
) -> deployments::Model {
    deployments::ActiveModel {
        project_id: Set(environment.project_id),
        environment_id: Set(environment.id),
        slug: Set(slug.to_string()),
        state: Set("pending".to_string()),
        metadata: Set(Some(DeploymentMetadata::default())),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert deployment")
}

async fn pending_job(
    db: &sea_orm::DatabaseConnection,
    deployment_id: i32,
) -> deployment_jobs::Model {
    deployment_jobs::ActiveModel {
        deployment_id: Set(deployment_id),
        job_id: Set("pull_external_image".to_string()),
        job_type: Set("PullExternalImageJob".to_string()),
        name: Set("Pull external image".to_string()),
        status: Set(JobStatus::Pending),
        log_id: Set(format!("planning-failure-{deployment_id}")),
        execution_order: Set(Some(0)),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert a planned job")
}

/// The three deploy handlers recorded a deployment they could not plan as
/// failed on the row only, so no `DeploymentFailed` went out: no alarm, no
/// notification, no webhook. It is announced now, exactly once, with the
/// classified cause and never the planner's text; that text is stored on
/// the deployment for the console, as before. A neighbouring deployment
/// that is still pending is left alone, and so are its jobs; the job rows
/// planning wrote before it failed are closed.
#[tokio::test]
async fn a_deployment_that_could_not_be_planned_is_failed_and_announced_once() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(test_db) => test_db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping planning failure test: {error}");
            return;
        }
        Err(error) => panic!("failed to prepare test database: {error}"),
    };
    let db = test_db.connection_arc();
    let temp_dir = std::env::temp_dir().join(format!("planning_failure_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");
    let state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

    let project = projects::ActiveModel {
        name: Set("Image project".to_string()),
        slug: Set("image-project".to_string()),
        repo_name: Set("image-repo".to_string()),
        repo_owner: Set("image-owner".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::Static),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert project");
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Production".to_string()),
        slug: Set("production".to_string()),
        subdomain: Set(format!("image-project-{}", project.id)),
        host: Set(format!("image-project-{}.localhost", project.id)),
        upstreams: Set(UpstreamList::default()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert environment");
    let unplanned = pending_deployment(db.as_ref(), &environment, "image-project-unplanned").await;
    let neighbour = pending_deployment(db.as_ref(), &environment, "image-project-next").await;
    // Planning writes its job rows one by one: the first was written before
    // a later one failed.
    let left_behind = pending_job(db.as_ref(), unplanned.id).await;
    let neighbour_job = pending_job(db.as_ref(), neighbour.id).await;
    let mut events = state.queue_service.subscribe();

    let planning_error = anyhow::anyhow!(PLANNING_ERROR);
    let problem = refuse_unplanned_deployment(&state, unplanned.id, planning_error.as_ref()).await;
    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    // The same refusal again (a second handler of the same error) finds the
    // deployment already failed, and announces nothing more.
    let _ = refuse_unplanned_deployment(&state, unplanned.id, planning_error.as_ref()).await;

    let mut failed = Vec::new();
    while let Ok(Ok(job)) =
        tokio::time::timeout(std::time::Duration::from_millis(500), events.recv()).await
    {
        if let temps_core::Job::DeploymentFailed(event) = job {
            failed.push(event);
        }
    }
    let [event] = failed.as_slice() else {
        panic!("one DeploymentFailed: {failed:?}");
    };
    assert_eq!(event.deployment_id, unplanned.id);
    assert_eq!(event.project_id, project.id);
    assert_eq!(event.environment_id, environment.id);
    assert_eq!(event.environment_name, environment.name);
    let cause = crate::services::failure_classifier::describe_failure(
        Some(PLANNING_ERROR),
        Some(project.id),
    )
    .expect("a reason is always classified")
    .title;
    assert_eq!(event.error_message.as_deref(), Some(cause.as_str()));
    let announced = format!("{event:?}");
    for private in ["worker-2", "s3cr3t-token", "https://"] {
        assert!(
            !announced.contains(private),
            "the event carries the classified cause, not the planner's text: {announced}"
        );
    }

    let recorded = deployments::Entity::find_by_id(unplanned.id)
        .one(db.as_ref())
        .await
        .expect("read the deployment")
        .expect("the deployment is kept");
    assert_eq!(recorded.state, "failed");
    assert_eq!(recorded.cancelled_reason.as_deref(), Some(PLANNING_ERROR));
    assert!(recorded.finished_at.is_some());
    let untouched = deployments::Entity::find_by_id(neighbour.id)
        .one(db.as_ref())
        .await
        .expect("read the neighbour")
        .expect("the neighbour is kept");
    assert_eq!(untouched.state, "pending");
    assert_eq!(untouched.cancelled_reason, None);
    assert_eq!(untouched.finished_at, None);

    // The job planning left behind is closed, or the stages view would poll
    // it forever; it does not carry the planner's text. The neighbour's job
    // still waits for its workflow.
    let closed = deployment_jobs::Entity::find_by_id(left_behind.id)
        .one(db.as_ref())
        .await
        .expect("read the job")
        .expect("the job is kept");
    assert_eq!(closed.status, JobStatus::Cancelled);
    assert!(closed.finished_at.is_some());
    let closed_with = closed.error_message.unwrap_or_default();
    assert!(!closed_with.is_empty());
    assert!(!closed_with.contains("s3cr3t-token"), "{closed_with}");
    let waiting = deployment_jobs::Entity::find_by_id(neighbour_job.id)
        .one(db.as_ref())
        .await
        .expect("read the neighbour job")
        .expect("the neighbour job is kept");
    assert_eq!(waiting.status, JobStatus::Pending);
    assert_eq!(waiting.finished_at, None);

    std::fs::remove_dir_all(&temp_dir).ok();
}
