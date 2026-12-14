// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing the containers that deployments interrupted by a server restart
//! left running on this host.
//!
//! A deploy job tracks the containers it creates in memory and records them
//! in `deployment_containers` only when the deployment completes (or when it
//! keeps a failed candidate for its logs). When the server stops while the
//! job is still waiting for a replica to become healthy, startup recovery
//! marks the deployment `cancelled` (or `failed`), but nothing knew about the
//! container it had already started: Docker's restart policy kept it running,
//! unrouted and invisible, and every later sweep reads only recorded rows.
//!
//! [`DeploymentService::remove_restart_orphaned_containers`] runs once at
//! startup, after recovery. It lists this host's containers and removes one
//! only when all of these hold, so nothing else is ever touched:
//!
//! - it is Temps-managed and labelled with a deployment, project and
//!   environment, and that deployment exists in this database with the same
//!   project and environment;
//! - restart recovery made that deployment terminal (its state and
//!   `cancelled_reason` say so), and it is no environment's current
//!   deployment;
//! - this database recorded that the deployment's deploy step started;
//! - its name is the deployment's slug (or `<slug>-<replica>`), the name the
//!   deploy job gives a replica: the numeric labels are local to one
//!   database, the slug is what this database recorded for this deployment;
//! - no `deployment_containers` row records it: a recorded container belongs
//!   to the row-based teardowns, which also retire its row.
//!
//! The listing is driven by the containers on the host, so it also removes
//! the orphans earlier restarts left, and it costs one listing and a few
//! batched queries per startup. Failures are logged, never returned: an
//! orphan left now is retried at the next startup.

use super::*;
use std::time::Duration;
use temps_entities::deployment_jobs;

/// How long the container listing may take. A local listing inspects every
/// container, so it is given more time than a single removal.
const LIST_TIMEOUT: Duration = Duration::from_secs(120);

/// How long one container removal may take.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(30);

/// The job that creates a deployment's containers.
const DEPLOY_JOB_ID: &str = "deploy_container";

const MANAGED_LABEL: &str = "sh.temps.managed";
const DEPLOY_ID_LABEL: &str = "sh.temps.deploy_id";
const PROJECT_ID_LABEL: &str = "sh.temps.project_id";
const ENVIRONMENT_LABEL: &str = "sh.temps.environment";

/// What one sweep did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RestartOrphanSweep {
    /// Containers that met every condition in the [module docs](self).
    pub orphans: usize,
    /// Orphans confirmed gone.
    pub removed: usize,
    /// Orphans whose removal failed; the next startup retries them.
    pub failed: usize,
}

/// A container labelled as a Temps deployment replica.
struct LabelledReplica {
    container_id: String,
    container_name: String,
    deployment_id: i32,
    project_id: i32,
    environment_id: i32,
}

impl LabelledReplica {
    fn from_runtime(info: &temps_deployer::ContainerInfo) -> Option<Self> {
        let label = |key: &str| info.labels.get(key).map(|value| value.trim());
        if label(MANAGED_LABEL) != Some("true") || info.container_id.is_empty() {
            return None;
        }
        let id = |key: &str| label(key).and_then(|value| value.parse::<i32>().ok());
        Some(Self {
            container_id: info.container_id.clone(),
            container_name: info.container_name.trim_start_matches('/').to_string(),
            deployment_id: id(DEPLOY_ID_LABEL)?,
            project_id: id(PROJECT_ID_LABEL)?,
            environment_id: id(ENVIRONMENT_LABEL)?,
        })
    }
}

/// Whether `container_name` is a name the deploy job gives a replica of the
/// deployment slugged `slug`: the slug itself, or `<slug>-<replica number>`.
fn is_replica_name_of(container_name: &str, slug: &str) -> bool {
    if slug.is_empty() {
        return false;
    }
    match container_name.strip_prefix(slug) {
        Some("") => true,
        Some(rest) => rest.strip_prefix('-').is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        }),
        None => false,
    }
}

impl DeploymentService {
    /// One startup sweep (see the [module docs](self)). Never fails: what it
    /// could not do is logged and retried at the next startup.
    pub async fn remove_restart_orphaned_containers(&self) -> RestartOrphanSweep {
        let runtime =
            match tokio::time::timeout(LIST_TIMEOUT, self.deployer.list_containers()).await {
                Ok(Ok(containers)) => containers,
                Ok(Err(error)) => {
                    // A server without a local container runtime has nothing here.
                    debug!(
                        %error,
                        "Could not list local containers; skipping removal of containers left by \
                         deployments a restart interrupted"
                    );
                    return RestartOrphanSweep::default();
                }
                Err(_) => {
                    warn!(
                        timeout_secs = LIST_TIMEOUT.as_secs(),
                        "Listing local containers timed out; containers left by deployments a \
                     restart interrupted are retried at the next startup"
                    );
                    return RestartOrphanSweep::default();
                }
            };

        let replicas: Vec<LabelledReplica> = runtime
            .iter()
            .filter_map(LabelledReplica::from_runtime)
            .collect();
        if replicas.is_empty() {
            return RestartOrphanSweep::default();
        }

        let orphans = match self.restart_orphans(replicas).await {
            Ok(orphans) => orphans,
            Err(error) => {
                warn!(
                    %error,
                    "Could not check local containers against deployments a restart \
                     interrupted; retrying at the next startup"
                );
                return RestartOrphanSweep::default();
            }
        };

        let mut sweep = RestartOrphanSweep {
            orphans: orphans.len(),
            ..Default::default()
        };
        for orphan in orphans {
            let outcome = tokio::time::timeout(
                REMOVE_TIMEOUT,
                self.deployer.remove_container(&orphan.container_id),
            )
            .await;
            match outcome {
                Ok(Ok(())) | Ok(Err(temps_deployer::DeployerError::ContainerNotFound(_))) => {
                    sweep.removed += 1;
                    info!(
                        project_id = orphan.project_id,
                        environment_id = orphan.environment_id,
                        deployment_id = orphan.deployment_id,
                        container_id = %orphan.container_id,
                        container_name = %orphan.container_name,
                        "Removed a container left running by a deployment a server restart \
                         interrupted"
                    );
                }
                Ok(Err(error)) => {
                    sweep.failed += 1;
                    warn!(
                        project_id = orphan.project_id,
                        environment_id = orphan.environment_id,
                        deployment_id = orphan.deployment_id,
                        container_id = %orphan.container_id,
                        container_name = %orphan.container_name,
                        %error,
                        "Could not remove a container left by a deployment a server restart \
                         interrupted; retrying at the next startup"
                    );
                }
                Err(_) => {
                    sweep.failed += 1;
                    warn!(
                        project_id = orphan.project_id,
                        environment_id = orphan.environment_id,
                        deployment_id = orphan.deployment_id,
                        container_id = %orphan.container_id,
                        container_name = %orphan.container_name,
                        timeout_secs = REMOVE_TIMEOUT.as_secs(),
                        "Removing a container left by a deployment a server restart interrupted \
                         timed out; retrying at the next startup"
                    );
                }
            }
        }
        if sweep.orphans > 0 {
            info!(
                orphans = sweep.orphans,
                removed = sweep.removed,
                failed = sweep.failed,
                "Finished removing containers left by deployments a server restart interrupted"
            );
        }
        sweep
    }

    /// The labelled replicas that meet every condition in the
    /// [module docs](self). Reads in four batched queries, whatever the
    /// number of containers.
    async fn restart_orphans(
        &self,
        replicas: Vec<LabelledReplica>,
    ) -> Result<Vec<LabelledReplica>, DeploymentError> {
        let deployment_ids: Vec<i32> = replicas
            .iter()
            .map(|replica| replica.deployment_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let database_error = |operation: &str, error: DbErr| DeploymentError::DatabaseError {
            reason: format!(
                "{operation} for {} deployment(s) labelled on local containers: {error}",
                deployment_ids.len()
            ),
        };

        let interrupted: HashMap<i32, deployments::Model> = deployments::Entity::find()
            .filter(deployments::Column::Id.is_in(deployment_ids.clone()))
            .all(self.db.as_ref())
            .await
            .map_err(|error| database_error("read deployments", error))?
            .into_iter()
            .filter(job_processor::is_restart_interrupted_durable_deployment)
            .map(|deployment| (deployment.id, deployment))
            .collect();
        if interrupted.is_empty() {
            return Ok(Vec::new());
        }
        let interrupted_ids: Vec<i32> = interrupted.keys().copied().collect();

        let serving: HashSet<i32> = environments::Entity::find()
            .filter(environments::Column::CurrentDeploymentId.is_in(interrupted_ids.clone()))
            .all(self.db.as_ref())
            .await
            .map_err(|error| database_error("read serving environments", error))?
            .into_iter()
            .filter_map(|environment| environment.current_deployment_id)
            .collect();

        let deploy_started: HashSet<i32> = deployment_jobs::Entity::find()
            .filter(deployment_jobs::Column::DeploymentId.is_in(interrupted_ids))
            .filter(deployment_jobs::Column::JobId.eq(DEPLOY_JOB_ID))
            .filter(deployment_jobs::Column::StartedAt.is_not_null())
            .all(self.db.as_ref())
            .await
            .map_err(|error| database_error("read deploy jobs", error))?
            .into_iter()
            .map(|job| job.deployment_id)
            .collect();

        let container_ids: Vec<String> = replicas
            .iter()
            .map(|replica| replica.container_id.clone())
            .collect();
        let recorded: HashSet<String> = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::ContainerId.is_in(container_ids))
            .all(self.db.as_ref())
            .await
            .map_err(|error| database_error("read recorded containers", error))?
            .into_iter()
            .map(|container| container.container_id)
            .collect();

        Ok(replicas
            .into_iter()
            .filter(|replica| {
                let Some(deployment) = interrupted.get(&replica.deployment_id) else {
                    return false;
                };
                deployment.project_id == replica.project_id
                    && deployment.environment_id == replica.environment_id
                    && !serving.contains(&deployment.id)
                    && deploy_started.contains(&deployment.id)
                    && is_replica_name_of(&replica.container_name, &deployment.slug)
                    && !recorded.contains(&replica.container_id)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{create_cleanup_service_for_test, MockContainerDeployer};
    use super::*;
    use chrono::Utc;
    use temps_entities::types::JobStatus;
    use temps_test_utils::TestDatabase;

    #[test]
    fn replica_names_are_the_slug_or_the_slug_and_a_replica_number() {
        assert!(is_replica_name_of("shop-7", "shop-7"));
        assert!(is_replica_name_of("shop-7-2", "shop-7"));
        assert!(!is_replica_name_of("shop-70", "shop-7"));
        assert!(!is_replica_name_of("shop-7-", "shop-7"));
        assert!(!is_replica_name_of("shop-7-x", "shop-7"));
        assert!(!is_replica_name_of("other-shop-7", "shop-7"));
        assert!(!is_replica_name_of("shop-7", ""));
    }

    #[test]
    fn only_managed_containers_with_numeric_ownership_labels_are_replicas() {
        let info = |labels: &[(&str, &str)]| temps_deployer::ContainerInfo {
            container_id: "abc".to_string(),
            container_name: "/shop-7".to_string(),
            labels: labels
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            ..Default::default()
        };
        let all = [
            (MANAGED_LABEL, "true"),
            (DEPLOY_ID_LABEL, "7"),
            (PROJECT_ID_LABEL, "3"),
            (ENVIRONMENT_LABEL, "5"),
        ];
        let replica = LabelledReplica::from_runtime(&info(&all)).expect("labelled replica");
        assert_eq!(replica.container_name, "shop-7");
        assert_eq!(
            (
                replica.deployment_id,
                replica.project_id,
                replica.environment_id
            ),
            (7, 3, 5)
        );
        for missing in 0..all.len() {
            let mut labels = all.to_vec();
            labels.remove(missing);
            assert!(LabelledReplica::from_runtime(&info(&labels)).is_none());
        }
        let mut unmanaged = all.to_vec();
        unmanaged[0] = (MANAGED_LABEL, "false");
        assert!(LabelledReplica::from_runtime(&info(&unmanaged)).is_none());
    }

    struct Fixture {
        project_id: i32,
        environment_id: i32,
        serving: deployments::Model,
        interrupted: deployments::Model,
    }

    async fn insert_deployment(
        db: &temps_database::DbConnection,
        project_id: i32,
        environment_id: i32,
        slug: &str,
        state: &str,
        cancelled_reason: Option<&str>,
    ) -> Result<deployments::Model, Box<dyn std::error::Error>> {
        Ok(deployments::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            slug: Set(slug.to_string()),
            state: Set(state.to_string()),
            cancelled_reason: Set(cancelled_reason.map(str::to_string)),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await?)
    }

    async fn record_deploy_job_started(
        db: &temps_database::DbConnection,
        deployment_id: i32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        deployment_jobs::ActiveModel {
            deployment_id: Set(deployment_id),
            job_id: Set(DEPLOY_JOB_ID.to_string()),
            job_type: Set("DeployImageJob".to_string()),
            name: Set("Deploy Container".to_string()),
            status: Set(JobStatus::Running),
            log_id: Set(format!("deploy-{deployment_id}")),
            started_at: Set(Some(Utc::now())),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(())
    }

    /// An environment serving one deployment, and a newer deployment of it
    /// that startup recovery cancelled while its deploy step was running.
    async fn fixture(
        shared: &Arc<temps_database::DbConnection>,
    ) -> Result<Fixture, Box<dyn std::error::Error>> {
        let db = shared.as_ref();
        let (project, environment, _) = super::super::tests::setup_test_data(shared).await?;
        let serving = insert_deployment(
            db,
            project.id,
            environment.id,
            "test-project-1",
            "completed",
            None,
        )
        .await?;
        record_deploy_job_started(db, serving.id).await?;
        let mut serving_environment: environments::ActiveModel = environment.clone().into();
        serving_environment.current_deployment_id = Set(Some(serving.id));
        serving_environment.update(db).await?;

        let interrupted = insert_deployment(
            db,
            project.id,
            environment.id,
            "test-project-2",
            "running",
            None,
        )
        .await?;
        record_deploy_job_started(db, interrupted.id).await?;
        Ok(Fixture {
            project_id: project.id,
            environment_id: environment.id,
            serving,
            interrupted,
        })
    }

    fn replica(
        container_id: &str,
        container_name: &str,
        deployment_id: i32,
        project_id: i32,
        environment_id: i32,
    ) -> temps_deployer::ContainerInfo {
        temps_deployer::ContainerInfo {
            container_id: container_id.to_string(),
            container_name: container_name.to_string(),
            labels: HashMap::from([
                (MANAGED_LABEL.to_string(), "true".to_string()),
                (DEPLOY_ID_LABEL.to_string(), deployment_id.to_string()),
                (PROJECT_ID_LABEL.to_string(), project_id.to_string()),
                (ENVIRONMENT_LABEL.to_string(), environment_id.to_string()),
            ]),
            ..Default::default()
        }
    }

    async fn test_database() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Database unavailable; skipping: {error}");
                None
            }
            Err(error) => panic!("test database: {error}"),
        }
    }

    /// The container a deploy job had started when the server restarted is
    /// removed once startup recovery cancels its deployment, and nothing
    /// else is: not the environment's serving container, not a container
    /// whose numeric labels collide with the deployment's but whose name is
    /// not its slug (another database's, say), and not a recorded one.
    #[tokio::test]
    async fn startup_removes_only_the_container_of_a_deployment_a_restart_cancelled() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.connection_arc();
        let fixture = fixture(&db).await.expect("seed deployments");
        let (project_id, environment_id) = (fixture.project_id, fixture.environment_id);
        let interrupted_id = fixture.interrupted.id;

        // A recorded container of the interrupted deployment (the row-based
        // teardowns own it).
        deployment_containers::ActiveModel {
            deployment_id: Set(interrupted_id),
            container_id: Set("recorded-replica".to_string()),
            container_name: Set("test-project-2-2".to_string()),
            health_state: Set("unknown".to_string()),
            created_at: Set(Utc::now()),
            deployed_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("record replica");

        // Restart recovery, exactly as startup runs it.
        let recovery_service =
            create_cleanup_service_for_test(db.clone(), Arc::new(MockContainerDeployer::new()));
        let cancelled = recovery_service
            .cancel_running_deployments(job_processor::SERVER_RESTART_CANCELLED_REASON)
            .await
            .expect("cancel interrupted deployments");
        assert_eq!(cancelled, 1);

        let runtime = vec![
            replica(
                "serving-replica",
                "test-project-1",
                fixture.serving.id,
                project_id,
                environment_id,
            ),
            replica(
                "orphaned-replica",
                "/test-project-2",
                interrupted_id,
                project_id,
                environment_id,
            ),
            replica(
                "colliding-labels",
                "elsewhere-2",
                interrupted_id,
                project_id,
                environment_id,
            ),
            replica(
                "recorded-replica",
                "test-project-2-2",
                interrupted_id,
                project_id,
                environment_id,
            ),
        ];
        let mut deployer = MockContainerDeployer::new();
        deployer
            .expect_list_containers()
            .times(1)
            .returning(move || Ok(runtime.clone()));
        deployer
            .expect_remove_container()
            .withf(|container_id| container_id == "orphaned-replica")
            .times(1)
            .returning(|_| Ok(()));
        deployer.expect_stop_container().never();
        let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

        let sweep = service.remove_restart_orphaned_containers().await;

        assert_eq!(
            sweep,
            RestartOrphanSweep {
                orphans: 1,
                removed: 1,
                failed: 0
            }
        );
        let environment = environments::Entity::find_by_id(environment_id)
            .one(db.as_ref())
            .await
            .expect("read environment")
            .expect("environment exists");
        assert_eq!(environment.current_deployment_id, Some(fixture.serving.id));
    }

    /// A deployment cancelled for any other reason (by a user, superseded),
    /// or one whose deploy step never started here, keeps its containers.
    #[tokio::test]
    async fn startup_leaves_containers_of_deployments_no_restart_interrupted() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.connection_arc();
        let fixture = fixture(&db).await.expect("seed deployments");
        let (project_id, environment_id) = (fixture.project_id, fixture.environment_id);
        let mut by_user: deployments::ActiveModel = fixture.interrupted.clone().into();
        by_user.state = Set("cancelled".to_string());
        by_user.cancelled_reason = Set(Some("Cancelled by user".to_string()));
        by_user.update(db.as_ref()).await.expect("cancel by user");
        let never_deployed = insert_deployment(
            &db,
            project_id,
            environment_id,
            "test-project-3",
            "cancelled",
            Some(job_processor::SERVER_RESTART_CANCELLED_REASON),
        )
        .await
        .expect("insert cancelled deployment");

        let runtime = vec![
            replica(
                "cancelled-by-user",
                "test-project-2",
                fixture.interrupted.id,
                project_id,
                environment_id,
            ),
            replica(
                "never-deployed",
                "test-project-3",
                never_deployed.id,
                project_id,
                environment_id,
            ),
        ];
        let mut deployer = MockContainerDeployer::new();
        deployer
            .expect_list_containers()
            .returning(move || Ok(runtime.clone()));
        deployer.expect_remove_container().never();
        let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

        assert_eq!(
            service.remove_restart_orphaned_containers().await,
            RestartOrphanSweep::default()
        );
    }

    /// A failed removal is reported and left for the next startup; it does
    /// not stop the sweep or fail startup.
    #[tokio::test]
    async fn startup_reports_a_failed_removal_without_failing() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.connection_arc();
        let fixture = fixture(&db).await.expect("seed deployments");
        let mut interrupted: deployments::ActiveModel = fixture.interrupted.clone().into();
        interrupted.state = Set("failed".to_string());
        interrupted.cancelled_reason = Set(Some(
            job_processor::CONTROL_PLANE_RESTART_FAILED_REASON.to_string(),
        ));
        interrupted
            .update(db.as_ref())
            .await
            .expect("fail deployment");

        let runtime = vec![replica(
            "orphaned-replica",
            "test-project-2",
            fixture.interrupted.id,
            fixture.project_id,
            fixture.environment_id,
        )];
        let mut deployer = MockContainerDeployer::new();
        deployer
            .expect_list_containers()
            .returning(move || Ok(runtime.clone()));
        deployer.expect_remove_container().times(1).returning(|_| {
            Err(temps_deployer::DeployerError::Other(
                "daemon busy".to_string(),
            ))
        });
        let service = create_cleanup_service_for_test(db.clone(), Arc::new(deployer));

        assert_eq!(
            service.remove_restart_orphaned_containers().await,
            RestartOrphanSweep {
                orphans: 1,
                removed: 0,
                failed: 1
            }
        );
    }
}
