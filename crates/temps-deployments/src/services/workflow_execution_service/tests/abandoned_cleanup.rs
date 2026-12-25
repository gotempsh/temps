// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The cleanup of containers left by failed and cancelled deployments, against
//! a scripted runtime: which containers it removes, which it stops, and the
//! neighbours it must leave alone.

use super::*;
use crate::services::container_ownership::{CONTAINER_INSTANCE_LABEL, CONTAINER_NAME_LABEL};
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use std::collections::HashSet;
use std::sync::Mutex;
use temps_deployer::{ContainerInfo, ContainerStatus, DeployerError};
use temps_entities::deployment_containers;

/// A runtime holding the containers a test gives it, and recording what the
/// cleanup asked of it.
#[derive(Default)]
struct ScriptedRuntime {
    containers: Mutex<HashMap<String, ContainerInfo>>,
    /// Left out of the listing, as one Docker could not inspect is.
    unlisted: Mutex<HashSet<String>>,
    stopped: Mutex<Vec<String>>,
    removed: Mutex<Vec<String>>,
}

impl ScriptedRuntime {
    fn add(&self, container: ContainerInfo) {
        self.containers
            .lock()
            .expect("runtime lock")
            .insert(container.container_id.clone(), container);
    }

    fn has(&self, container_id: &str) -> bool {
        self.containers
            .lock()
            .expect("runtime lock")
            .contains_key(container_id)
    }

    fn status(&self, container_id: &str) -> Option<ContainerStatus> {
        self.containers
            .lock()
            .expect("runtime lock")
            .get(container_id)
            .map(|container| container.status.clone())
    }

    fn removed(&self) -> Vec<String> {
        self.removed.lock().expect("runtime lock").clone()
    }

    fn stopped(&self) -> Vec<String> {
        self.stopped.lock().expect("runtime lock").clone()
    }
}

fn unscripted(operation: &str) -> DeployerError {
    DeployerError::Other(format!("{operation} is not scripted by this test runtime"))
}

#[async_trait]
impl ContainerDeployer for ScriptedRuntime {
    async fn deploy_container(
        &self,
        _request: temps_deployer::DeployRequest,
    ) -> Result<temps_deployer::DeployResult, DeployerError> {
        Err(unscripted("deploy"))
    }

    async fn exec_in_container(
        &self,
        _container_id: &str,
        _command: Vec<String>,
        _timeout: std::time::Duration,
    ) -> Result<temps_deployer::ExecResult, DeployerError> {
        Err(unscripted("exec"))
    }

    async fn start_container(&self, _container_id: &str) -> Result<(), DeployerError> {
        Err(unscripted("start"))
    }

    async fn stop_container(&self, container_id: &str) -> Result<(), DeployerError> {
        let mut containers = self.containers.lock().expect("runtime lock");
        let container = containers
            .get_mut(container_id)
            .ok_or_else(|| DeployerError::ContainerNotFound(container_id.to_string()))?;
        container.status = ContainerStatus::Exited;
        self.stopped
            .lock()
            .expect("runtime lock")
            .push(container_id.to_string());
        Ok(())
    }

    async fn pause_container(&self, _container_id: &str) -> Result<(), DeployerError> {
        Err(unscripted("pause"))
    }

    async fn resume_container(&self, _container_id: &str) -> Result<(), DeployerError> {
        Err(unscripted("resume"))
    }

    async fn remove_container(&self, container_id: &str) -> Result<(), DeployerError> {
        self.containers
            .lock()
            .expect("runtime lock")
            .remove(container_id)
            .ok_or_else(|| DeployerError::ContainerNotFound(container_id.to_string()))?;
        self.removed
            .lock()
            .expect("runtime lock")
            .push(container_id.to_string());
        Ok(())
    }

    async fn get_container_info(&self, container_id: &str) -> Result<ContainerInfo, DeployerError> {
        self.containers
            .lock()
            .expect("runtime lock")
            .get(container_id)
            .cloned()
            .ok_or_else(|| DeployerError::ContainerNotFound(container_id.to_string()))
    }

    async fn get_container_stats(
        &self,
        _container_id: &str,
    ) -> Result<temps_deployer::ContainerStats, DeployerError> {
        Err(unscripted("stats"))
    }

    async fn list_containers(&self) -> Result<Vec<ContainerInfo>, DeployerError> {
        let unlisted = self.unlisted.lock().expect("runtime lock").clone();
        Ok(self
            .containers
            .lock()
            .expect("runtime lock")
            .values()
            .filter(|container| !unlisted.contains(&container.container_id))
            .cloned()
            .collect())
    }

    async fn get_container_logs(&self, _container_id: &str) -> Result<String, DeployerError> {
        Err(unscripted("logs"))
    }

    async fn stream_container_logs(
        &self,
        _container_id: &str,
    ) -> Result<Box<dyn futures::Stream<Item = String> + Unpin + Send>, DeployerError> {
        Err(unscripted("log stream"))
    }
}

/// The service under test, running its containers on `runtime`, with its
/// data directory (where half of the owner ID lives) in `data_dir`.
async fn service_on(
    db: Arc<DbConnection>,
    runtime: Arc<ScriptedRuntime>,
    data_dir: &std::path::Path,
) -> Result<WorkflowExecutionService, Box<dyn std::error::Error>> {
    let (queue, _receiver) = temps_queue::BroadcastQueueService::create_broadcast_channel(100);
    let mut server_config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgres://test:test@localhost/test".to_string(),
        None,
        None,
    )?;
    server_config.data_dir = data_dir.to_path_buf();
    let config_service = Arc::new(temps_config::ConfigService::new(
        Arc::new(server_config),
        db.clone(),
    ));
    Ok(WorkflowExecutionService::new(
        db.clone(),
        Arc::new(queue) as Arc<dyn temps_core::JobQueue>,
        Arc::new(MockGitProvider),
        Arc::new(MockImageBuilder { should_fail: false }),
        runtime,
        Arc::new(MockStaticDeployer),
        Arc::new(LogService::new(std::env::temp_dir())),
        Arc::new(crate::jobs::NoOpCronConfigService) as Arc<dyn crate::jobs::CronConfigService>,
        Arc::new(crate::jobs::NoOpMetricAlertConfigService)
            as Arc<dyn crate::jobs::MetricAlertConfigService>,
        Arc::new(crate::jobs::NoOpAgentSyncService) as Arc<dyn crate::jobs::AgentSyncService>,
        config_service.clone(),
        Arc::new(ScreenshotService::new(config_service).await?),
        Arc::new(crate::jobs::DeploymentCaptureGuard::default()),
        disabled_docker_handle(),
        test_ci_dispatch(&db),
        temps_host_policy::LocalHostPolicy::unrestricted(),
        temps_registry_logins::NoRegistryLogins::source(),
    ))
}

/// A deployment of `environment` in `state` that ended `ended_minutes_ago`.
async fn deployment(
    db: &DbConnection,
    environment: &environments::Model,
    slug: &str,
    state: &str,
    ended_minutes_ago: i64,
) -> Result<deployments::Model, sea_orm::DbErr> {
    let ended = Utc::now() - chrono::Duration::minutes(ended_minutes_ago);
    deployments::ActiveModel {
        project_id: Set(environment.project_id),
        environment_id: Set(environment.id),
        slug: Set(slug.to_string()),
        state: Set(state.to_string()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        created_at: Set(ended - chrono::Duration::minutes(5)),
        updated_at: Set(ended),
        finished_at: Set(Some(ended)),
        ..Default::default()
    }
    .insert(db)
    .await
}

/// A replica's container as `deploy_image` creates it for `deployment`,
/// created a minute after the deployment was.
fn replica(id: &str, deployment: &deployments::Model, owner: Option<&str>) -> ContainerInfo {
    let name = format!("app-{id}");
    let mut labels = HashMap::from([
        ("sh.temps.managed".to_string(), "true".to_string()),
        (
            "sh.temps.project_id".to_string(),
            deployment.project_id.to_string(),
        ),
        (
            "sh.temps.environment".to_string(),
            deployment.environment_id.to_string(),
        ),
        ("sh.temps.deploy_id".to_string(), deployment.id.to_string()),
        ("sh.temps.service".to_string(), "app".to_string()),
    ]);
    if let Some(owner) = owner {
        labels.insert(CONTAINER_INSTANCE_LABEL.to_string(), owner.to_string());
        labels.insert(CONTAINER_NAME_LABEL.to_string(), name.clone());
    }
    ContainerInfo {
        container_id: id.to_string(),
        container_name: name,
        status: ContainerStatus::Running,
        created_at: deployment.created_at + chrono::Duration::minutes(1),
        labels,
        ..Default::default()
    }
}

fn recorded(
    deployment_id: i32,
    container_id: &str,
    status: &str,
) -> deployment_containers::ActiveModel {
    deployment_containers::ActiveModel {
        deployment_id: Set(deployment_id),
        container_id: Set(container_id.to_string()),
        container_name: Set(format!("app-{container_id}")),
        container_port: Set(Some(3000)),
        status: Set(Some(status.to_string())),
        deployed_at: Set(Utc::now()),
        ..Default::default()
    }
}

/// #2446: a deployment the server was running when it restarted is marked
/// cancelled, and its container, which nothing recorded, kept running. The
/// cleanup removes exactly that container, by its id, and nothing else: not
/// another install's container for "the same" deployment, not a container
/// someone started with a similar name, not a copy of it, not the serving
/// deployment's, not one a deployment recorded, not one a deployment that is
/// still starting is creating, and not one from before the owner label.
#[tokio::test]
async fn test_only_this_installs_container_of_an_interrupted_deployment_is_removed(
) -> Result<(), Box<dyn std::error::Error>> {
    if !temps_test_utils::docker_available().await {
        eprintln!("SKIPPED abandoned container cleanup test: Docker unavailable");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let data_dir = tempfile::tempdir()?;
    let (project, environment, _) = create_test_data(&db).await?;
    let owner = temps_docker_housekeeping::services::image_ownership::ensure_image_owner_id(
        db.as_ref(),
        data_dir.path(),
    )
    .await?;

    let interrupted = deployment(&db, &environment, "interrupted", "cancelled", 30).await?;
    let serving = deployment(&db, &environment, "serving", "completed", 60).await?;
    let mut live = environment.clone().into_active_model();
    live.current_deployment_id = Set(Some(serving.id));
    live.update(db.as_ref()).await?;
    let starting = deployment(&db, &environment, "starting", "running", 0).await?;
    let just_cancelled = deployment(&db, &environment, "just-cancelled", "cancelled", 0).await?;
    let retained = deployment(&db, &environment, "retained", "failed", 30).await?;
    recorded(
        retained.id,
        "recorded",
        "retained:stopped-after-failed-readiness",
    )
    .insert(db.as_ref())
    .await?;
    // A deployment marked failed after it went live still serves.
    let staging = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("Staging".to_string()),
        slug: Set("staging".to_string()),
        host: Set("staging.example.com".to_string()),
        upstreams: Set(UpstreamList::default()),
        subdomain: Set("staging.example.com".to_string()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let failed_but_serving = deployment(&db, &staging, "failed-serving", "failed", 30).await?;
    let mut live = staging.into_active_model();
    live.current_deployment_id = Set(Some(failed_but_serving.id));
    live.update(db.as_ref()).await?;

    let runtime = Arc::new(ScriptedRuntime::default());
    runtime.add(replica("abandoned", &interrupted, Some(&owner)));
    // Another install on the same Docker host: its deployment with the same
    // ids is not this one.
    runtime.add(replica(
        "other-install",
        &interrupted,
        Some("another-database.another-directory"),
    ));
    // Started by hand with a name like a replica's, and no Temps labels.
    runtime.add(ContainerInfo {
        container_id: "manual".to_string(),
        container_name: "app-abandoned-debug".to_string(),
        status: ContainerStatus::Running,
        created_at: Utc::now(),
        ..Default::default()
    });
    // `docker commit` + `docker run` of the abandoned replica: every label,
    // another name.
    runtime.add(ContainerInfo {
        container_id: "copy".to_string(),
        container_name: "app-abandoned-copy".to_string(),
        ..replica("abandoned", &interrupted, Some(&owner))
    });
    runtime.add(replica("serving", &serving, Some(&owner)));
    runtime.add(replica("failed-serving", &failed_but_serving, Some(&owner)));
    runtime.add(replica("starting", &starting, Some(&owner)));
    runtime.add(replica("just-cancelled", &just_cancelled, Some(&owner)));
    // Kept, stopped, for the logs of its failed deployment.
    runtime.add(ContainerInfo {
        status: ContainerStatus::Exited,
        ..replica("recorded", &retained, Some(&owner))
    });
    // Created by a version without the owner label.
    runtime.add(replica("unproven", &interrupted, None));
    // Older than the deployment its labels name: after a database restore,
    // the id was given out again.
    runtime.add(ContainerInfo {
        created_at: interrupted.created_at - chrono::Duration::hours(2),
        ..replica("reused-id", &interrupted, Some(&owner))
    });

    let service = service_on(db.clone(), runtime.clone(), data_dir.path()).await?;
    let mut state = AbandonedCleanupState::default();
    let pass = service.remove_abandoned_containers(&mut state).await;

    assert_eq!(runtime.removed(), vec!["abandoned".to_string()]);
    assert_eq!(pass.removed, 1, "{pass:?}");
    assert_eq!(pass.stopped, 0, "{pass:?}");
    for survivor in [
        "other-install",
        "manual",
        "copy",
        "serving",
        "failed-serving",
        "starting",
        "just-cancelled",
        "recorded",
        "unproven",
        "reused-id",
    ] {
        assert!(runtime.has(survivor), "{survivor} must survive");
    }
    assert_eq!(
        runtime.stopped(),
        vec!["abandoned".to_string()],
        "only the removed container is stopped"
    );
    Ok(())
}

/// Without this install's owner ID (no build or replica ever created it),
/// no container can be proven ours, and nothing is removed.
#[tokio::test]
async fn test_nothing_is_removed_before_this_install_has_an_owner_id(
) -> Result<(), Box<dyn std::error::Error>> {
    if !temps_test_utils::docker_available().await {
        eprintln!("SKIPPED abandoned container owner ID test: Docker unavailable");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let data_dir = tempfile::tempdir()?;
    let (_, environment, _) = create_test_data(&db).await?;
    let interrupted = deployment(&db, &environment, "interrupted", "cancelled", 30).await?;

    let runtime = Arc::new(ScriptedRuntime::default());
    // Labelled with an ID that only looks like one: this install has none.
    runtime.add(replica("abandoned", &interrupted, Some(".")));
    runtime.add(replica("unlabelled", &interrupted, None));

    let service = service_on(db.clone(), runtime.clone(), data_dir.path()).await?;
    let pass = service
        .remove_abandoned_containers(&mut AbandonedCleanupState::default())
        .await;

    assert_eq!(pass, AbandonedCleanupPass::default());
    assert!(runtime.removed().is_empty());
    assert!(runtime.stopped().is_empty());
    Ok(())
}

/// #2462: a replica kept stopped for the logs of its failed deployment is
/// running again (Docker started it with its daemon). It is stopped again and
/// kept, logs included. One the user started from the console is recorded as
/// running and is left alone, and so is a failed deployment's container that
/// was never kept for its logs.
#[tokio::test]
async fn test_a_retained_container_that_runs_again_is_stopped_and_kept(
) -> Result<(), Box<dyn std::error::Error>> {
    if !temps_test_utils::docker_available().await {
        eprintln!("SKIPPED retained container restop test: Docker unavailable");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let data_dir = tempfile::tempdir()?;
    let (_, environment, _) = create_test_data(&db).await?;
    let failed = deployment(&db, &environment, "failed", "failed", 30).await?;
    recorded(
        failed.id,
        "restarted",
        "retained:stopped-after-failed-readiness",
    )
    .insert(db.as_ref())
    .await?;
    recorded(
        failed.id,
        "still-stopped",
        "retained:stopped-after-failed-readiness",
    )
    .insert(db.as_ref())
    .await?;
    recorded(failed.id, "started-by-user", "running")
        .insert(db.as_ref())
        .await?;

    let runtime = Arc::new(ScriptedRuntime::default());
    runtime.add(replica("restarted", &failed, None));
    runtime.add(ContainerInfo {
        status: ContainerStatus::Exited,
        ..replica("still-stopped", &failed, None)
    });
    runtime.add(replica("started-by-user", &failed, None));

    let service = service_on(db.clone(), runtime.clone(), data_dir.path()).await?;
    let mut state = AbandonedCleanupState::default();
    state.retained_recheck = std::time::Duration::ZERO;
    let pass = service.remove_abandoned_containers(&mut state).await;

    assert_eq!(pass.stopped, 1, "{pass:?}");
    assert_eq!(runtime.stopped(), vec!["restarted".to_string()]);
    assert_eq!(runtime.status("restarted"), Some(ContainerStatus::Exited));
    assert!(
        runtime.removed().is_empty(),
        "retained containers keep their logs"
    );
    assert_eq!(
        runtime.status("started-by-user"),
        Some(ContainerStatus::Running)
    );
    Ok(())
}

/// #2446 end to end: a restart of this server fails the deployment it was
/// running, in the database only, and its container keeps running. Once the
/// failure has settled, the cleanup removes that container.
#[tokio::test]
async fn test_a_container_left_by_a_server_restart_is_removed_once_settled(
) -> Result<(), Box<dyn std::error::Error>> {
    if !temps_test_utils::docker_available().await {
        eprintln!("SKIPPED server restart container cleanup test: Docker unavailable");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let data_dir = tempfile::tempdir()?;
    let (_, environment, _) = create_test_data(&db).await?;
    let owner = temps_docker_housekeeping::services::image_ownership::ensure_image_owner_id(
        db.as_ref(),
        data_dir.path(),
    )
    .await?;
    let interrupted = deployment(&db, &environment, "interrupted", "running", 30).await?;
    temps_entities::deployment_jobs::ActiveModel {
        deployment_id: Set(interrupted.id),
        job_id: Set("deploy".to_string()),
        job_type: Set("DeployImageJob".to_string()),
        name: Set("deploy".to_string()),
        log_id: Set("interrupted-deploy".to_string()),
        status: Set(JobStatus::Running),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await?;
    let runtime = Arc::new(ScriptedRuntime::default());
    runtime.add(replica("interrupted", &interrupted, Some(&owner)));

    crate::services::job_processor::JobProcessorService::reconcile_interrupted_workflows(
        db.as_ref(),
    )
    .await?;
    let failed = deployments::Entity::find_by_id(interrupted.id)
        .one(db.as_ref())
        .await?
        .expect("deployment exists");
    assert_eq!(failed.state, "failed");
    assert!(
        runtime.has("interrupted"),
        "the restart only changes the database"
    );

    let service = service_on(db.clone(), runtime.clone(), data_dir.path()).await?;
    let mut state = AbandonedCleanupState::default();
    let pass = service.remove_abandoned_containers(&mut state).await;
    assert_eq!(
        pass.removed, 0,
        "a failure that just happened is left to settle"
    );
    assert!(runtime.has("interrupted"));

    deployments::Entity::update_many()
        .col_expr(
            deployments::Column::FinishedAt,
            Expr::value(Utc::now() - chrono::Duration::minutes(10)),
        )
        .filter(deployments::Column::Id.eq(interrupted.id))
        .exec(db.as_ref())
        .await?;
    let pass = service.remove_abandoned_containers(&mut state).await;
    assert_eq!(pass.removed, 1, "{pass:?}");
    assert!(!runtime.has("interrupted"));
    Ok(())
}

/// A listing that left a container out (Docker could not inspect it) is not
/// the last word: the runtime is read again after a while although nothing
/// failed since, and the container is removed then.
#[tokio::test]
async fn test_a_container_a_listing_left_out_is_removed_by_a_later_full_rescan(
) -> Result<(), Box<dyn std::error::Error>> {
    if !temps_test_utils::docker_available().await {
        eprintln!("SKIPPED full rescan cleanup test: Docker unavailable");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let data_dir = tempfile::tempdir()?;
    let (_, environment, _) = create_test_data(&db).await?;
    let owner = temps_docker_housekeeping::services::image_ownership::ensure_image_owner_id(
        db.as_ref(),
        data_dir.path(),
    )
    .await?;
    // Ended well before the late-create window, so only a rescan reads again.
    let cancelled = deployment(&db, &environment, "cancelled", "cancelled", 3 * 60).await?;
    let runtime = Arc::new(ScriptedRuntime::default());
    runtime.add(replica("hidden", &cancelled, Some(&owner)));
    runtime
        .unlisted
        .lock()
        .expect("runtime lock")
        .insert("hidden".to_string());

    let service = service_on(db.clone(), runtime.clone(), data_dir.path()).await?;
    let mut state = AbandonedCleanupState::default();
    let first = service.remove_abandoned_containers(&mut state).await;
    assert_eq!(first.removed, 0, "{first:?}");

    // Listed again, but the runtime is not due before the rescan interval.
    runtime.unlisted.lock().expect("runtime lock").clear();
    let early = service.remove_abandoned_containers(&mut state).await;
    assert_eq!(early.removed, 0, "{early:?}");
    assert!(runtime.has("hidden"));

    state.full_rescan = chrono::Duration::zero();
    let rescan = service.remove_abandoned_containers(&mut state).await;
    assert_eq!(rescan.removed, 1, "{rescan:?}");
    assert_eq!(runtime.removed(), vec!["hidden".to_string()]);
    Ok(())
}

/// The console starts a retained container, and records it as running, under
/// the environment's lifecycle lock. A cleanup pass that saw it running waits
/// for that lock and then reads the row again, so it never stops a container
/// the user has just started.
#[tokio::test]
async fn test_a_retained_container_the_user_is_starting_is_not_stopped(
) -> Result<(), Box<dyn std::error::Error>> {
    if !temps_test_utils::docker_available().await {
        eprintln!("SKIPPED retained container start race test: Docker unavailable");
        return Ok(());
    }
    let test_db = TestDatabase::with_migrations().await?;
    let db = test_db.connection_arc();
    let data_dir = tempfile::tempdir()?;
    let (_, environment, _) = create_test_data(&db).await?;
    let failed = deployment(&db, &environment, "failed", "failed", 30).await?;
    let row = recorded(
        failed.id,
        "being-started",
        "retained:stopped-after-failed-readiness",
    )
    .insert(db.as_ref())
    .await?;
    let runtime = Arc::new(ScriptedRuntime::default());
    runtime.add(replica("being-started", &failed, None));
    let service = service_on(db.clone(), runtime.clone(), data_dir.path()).await?;

    // The console holds the lock: it has started the container and is about
    // to record it as running.
    let lifecycle_lock =
        crate::jobs::mark_deployment_complete::environment_lifecycle_lock(environment.id);
    let console = lifecycle_lock.lock().await;
    let pass = tokio::spawn(async move {
        let mut state = AbandonedCleanupState::default();
        state.retained_recheck = std::time::Duration::ZERO;
        service.remove_abandoned_containers(&mut state).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        runtime.stopped().is_empty(),
        "the stop must wait for the console's start"
    );
    let mut started = row.into_active_model();
    started.status = Set(Some("running".to_string()));
    started.update(db.as_ref()).await?;
    drop(console);

    let pass = pass.await?;
    assert_eq!(pass.stopped, 0, "{pass:?}");
    assert!(runtime.stopped().is_empty());
    assert_eq!(
        runtime.status("being-started"),
        Some(ContainerStatus::Running)
    );
    Ok(())
}
