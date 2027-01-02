// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `POST /projects/{id}/trigger-pipeline` records what it queued, through the
//! routes as the server mounts them: nothing for a deployment that is refused,
//! and its record also when the client leaves right after it was queued.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use sea_orm::EntityTrait;
use temps_core::{
    ContainerCleanupError, GateDecision, ProjectImageCleanupError, ProjectImageCleanupReport,
    ProjectImagePlan, WorkloadSource, WorkloadSourceScope, WorkloadSources,
};
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

use super::compose_security::disconnect_tests::{
    admin, metadata, open_gate, GatedAudit, LetsThrough,
};
use super::{configure_routes, AppState};
use crate::services::project::tests::{create_request, create_test_services, MockJobQueue};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// What only the deletion of a project uses.
struct NotUsed;

#[async_trait]
impl temps_core::DeploymentCanceller for NotUsed {
    async fn cancel_all_project_deployments(&self, _: i32) -> Result<u64, Failure> {
        panic!("not a deletion")
    }
    async fn cancel_all_environment_deployments(&self, _: i32) -> Result<u64, Failure> {
        panic!("not a deletion")
    }
}

#[async_trait]
impl temps_core::DeploymentContainerCleaner for NotUsed {
    async fn cleanup_project_containers(&self, _: i32) -> Result<u64, ContainerCleanupError> {
        panic!("not a deletion")
    }
    async fn cleanup_environment_containers(
        &self,
        _: i32,
        _: i32,
    ) -> Result<u64, ContainerCleanupError> {
        panic!("not a deletion")
    }
}

#[async_trait]
impl temps_core::ProjectArchiveCleaner for NotUsed {
    async fn cleanup_project_archives(&self, _: i32) -> Result<u64, Failure> {
        panic!("not a deletion")
    }
}

#[async_trait]
impl temps_core::ProjectImageCleaner for NotUsed {
    async fn plan_project_image_cleanup(
        &self,
        _: i32,
    ) -> Result<ProjectImagePlan, ProjectImageCleanupError> {
        panic!("not a deletion")
    }
    async fn remove_project_images(&self, _: &ProjectImagePlan) -> ProjectImageCleanupReport {
        panic!("not a deletion")
    }
}

/// The project routes, where a deployment from Git is refused unless
/// `allowed`, and the jobs they queue.
async fn routes(
    db: &Arc<temps_database::DbConnection>,
    audit: &Arc<GatedAudit>,
    allowed: bool,
) -> (Router, Arc<MockJobQueue>) {
    let queue = Arc::new(MockJobQueue::new());
    let project_service = create_test_services(db.clone(), queue.clone())
        .await
        .with_workload_sources(WorkloadSources::gated_by(Arc::new(
            move |_: WorkloadSourceScope, _: &[WorkloadSource]| {
                if allowed {
                    return GateDecision::Allow;
                }
                GateDecision::Block {
                    reason: "Git is off in this environment".to_string(),
                }
            },
        )));
    let config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgresql://test".to_string(),
        None,
        None,
    )
    .expect("server config");
    let not_used = Arc::new(NotUsed);
    let state = Arc::new(AppState {
        external_service_manager: project_service.external_service_manager.clone(),
        project_service: Arc::new(project_service),
        deployment_canceller: not_used.clone(),
        deployment_container_cleaner: not_used.clone(),
        custom_domain_service: Arc::new(crate::services::CustomDomainService::new(db.clone())),
        audit_service: audit.clone(),
        template_service: Arc::new(
            temps_presets::templates::TemplateService::new(None).expect("bundled templates"),
        ),
        config_service: Arc::new(temps_config::ConfigService::new(
            Arc::new(config),
            db.clone(),
        )),
        public_hostname_resolver: Arc::new(temps_core::StandardHostnameResolver),
        project_archive_cleaner: not_used.clone(),
        project_image_cleaner: not_used,
        telemetry: Arc::new(temps_core::telemetry::NoopTelemetryReporter),
        project_access_checker: None,
        sensitive_action_authorizer: Arc::new(LetsThrough),
        approval_gate: open_gate(),
        project_deletion_hooks: Default::default(),
    });
    (configure_routes().with_state(state), queue)
}

#[tokio::test]
async fn a_pipeline_is_recorded_once_it_is_queued_and_only_then() {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        println!("No database and no Docker, skipping");
        return;
    }
    let test_db = TestDatabase::with_migrations().await.expect("database");
    let db = test_db.db.clone();
    let project = create_test_services(db.clone(), Arc::new(MockJobQueue::new()))
        .await
        .create_project(create_request("shop"))
        .await
        .expect("project");
    let environment = temps_entities::environments::Entity::find()
        .one(db.as_ref())
        .await
        .expect("read")
        .expect("a new project has an environment");
    let trigger = || {
        let mut request = Request::builder()
            .method("POST")
            .uri(format!("/projects/{}/trigger-pipeline", project.id))
            .header("content-type", "application/json")
            .body(Body::from(format!(
                r#"{{"environment_id":{}}}"#,
                environment.id
            )))
            .expect("request");
        request.extensions_mut().insert(metadata());
        request.extensions_mut().insert(admin());
        request
    };
    let audit = Arc::new(GatedAudit::default());

    let (app, queue) = routes(&db, &audit, false).await;
    let refused = tokio::select! {
        response = app.oneshot(trigger()) => response.expect("response"),
        _ = audit.reached.notified() => panic!("recorded, and nothing was queued"),
    };
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(queue.get_jobs().await.is_empty());

    let (app, queue) = routes(&db, &audit, true).await;
    let mut response = Box::pin(app.oneshot(trigger()));
    tokio::select! {
        response = &mut response => panic!("answered before its record: {response:?}"),
        _ = audit.reached.notified() => {}
    }
    assert_eq!(queue.get_jobs().await.len(), 1, "queued by then");
    // The client leaves.
    drop(response);
    audit.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), audit.wrote.notified())
        .await
        .expect("the record is stored although the client left");
    assert_eq!(
        *audit.stored.lock().expect("not poisoned"),
        ["PIPELINE_TRIGGERED"]
    );
}
