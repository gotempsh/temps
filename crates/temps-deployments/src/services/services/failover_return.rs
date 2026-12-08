// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A node a failover took replicas from is back: put its replicas back into
//! routing instead of rebuilding the environment.
//!
//! A failover that leaves an environment serving from other nodes only takes
//! the lost node's replicas out of routing (`failed_over`). When the node
//! sends heartbeats again, those containers are usually still there, running
//! the very deployment the environment serves: the node was unreachable, not
//! wiped. Restoring the replica count used to queue a recovery redeploy, which
//! rebuilt the application from source and replaced every replica on every
//! node. Now each replica is checked on its node first:
//!
//! - still running the deployment, on the port it was routed on: it goes back
//!   into routing as it is ([`ReturnedReplica::Reinstated`]);
//! - running the deployment but published on another host port (the node
//!   rebooted and the container came back on a new dynamic port): it goes
//!   back into routing on the port it is on now;
//! - stopped, gone, or no longer what was routed: whatever is left of it is
//!   removed from the node ([`ReturnedReplica::Dropped`]), and only that
//!   capacity is missing. The caller re-creates it
//!   ([`DeploymentService::restore_failover_capacity`]): from the
//!   deployment's image when it has one, otherwise by rebuilding it.

use super::*;
use crate::jobs::mark_deployment_complete::environment_lifecycle_lock;
use crate::services::node_service::{
    CONTAINER_STATUS_FAILED_OVER, CONTAINER_STATUS_FAILED_OVER_RECOVERING,
};
use sea_orm::sea_query::Expr;

/// How long inspecting one replica on its node may take.
const REPLICA_INSPECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long removing what is left of a dropped replica may take: its
/// ownership check (another inspection) and the removal, which is bounded on
/// its own. Held under the environment's lifecycle lock, so a node that
/// accepts the connection and then stops answering must not hold it for the
/// client's own, much longer, timeout.
const REPLICA_REMOVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// How the capacity of a deployment's lost replicas is being re-created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapacityRestore {
    /// A recovery redeploy from the deployment's recorded image was queued.
    FromImage,
    /// The deployment records no image, so a recovery redeploy rebuilding it
    /// from its source (uploaded archive or Git ref) was queued.
    Rebuilt,
    /// Nothing was queued: there is nothing to rebuild the deployment from.
    Impossible { reason: String },
}

/// What became of a replica a failover took out of routing, now that its
/// node is back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnedReplica {
    /// Its container still runs the deployment on its node: it is back in
    /// routing, with no deploy.
    Reinstated,
    /// Its container is gone, stopped, or not the one that was routed: what
    /// was left of it was removed from the node, and its capacity is missing.
    Dropped,
    /// It is no longer out of routing (another pass or a cleanup handled it).
    AlreadyHandled,
    /// Its deployment is paused: it stays out of routing, untouched, so a
    /// pause never ends up with a replica recorded as running, and a pass
    /// after the resume brings it back.
    Postponed,
}

/// What the container Docker reports for a failed-over replica on its
/// returned node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplicaOnNode {
    /// Still the replica that was routed: Temps' container of the project
    /// and the row's deployment, running. `host_port` is the port it
    /// publishes now when that is not the recorded one: a node that
    /// rebooted restarts its containers once the mesh interface they bind
    /// to exists, and Docker gives each a new dynamic host port. The
    /// container is the same; only the row's port must follow.
    Serves { host_port: Option<i32> },
    /// Stopped, another deployment's or project's, or no longer publishing
    /// the routed container port.
    Gone,
}

/// Whether `info`, the container Docker reports for `row` on its node, is
/// still the replica that was routed, judged by its identity (labels and
/// state), not by the host port Docker happened to give it.
pub(crate) fn replica_on_node(
    row: &deployment_containers::Model,
    info: &temps_deployer::ContainerInfo,
    project_id: i32,
) -> ReplicaOnNode {
    let label = |key: &str| info.labels.get(key).map(String::as_str);
    let ours = label("sh.temps.managed") == Some("true")
        && label("sh.temps.project_id") == Some(project_id.to_string().as_str())
        && label("sh.temps.deploy_id") == Some(row.deployment_id.to_string().as_str());
    if !ours || !matches!(info.status, temps_deployer::ContainerStatus::Running) {
        return ReplicaOnNode::Gone;
    }
    let (Some(container_port), Some(host_port)) = (row.container_port, row.host_port) else {
        // Nothing was published: nothing to compare.
        return ReplicaOnNode::Serves { host_port: None };
    };
    let published: Vec<i32> = info
        .ports
        .iter()
        .filter(|mapping| i32::from(mapping.container_port) == container_port)
        .map(|mapping| i32::from(mapping.host_port))
        .filter(|port| *port > 0)
        .collect();
    if published.contains(&host_port) {
        ReplicaOnNode::Serves { host_port: None }
    } else if let Some(moved) = published.iter().min() {
        ReplicaOnNode::Serves {
            host_port: Some(*moved),
        }
    } else {
        ReplicaOnNode::Gone
    }
}

/// Put the failed-over replica `container_row_id` back into routing. Only a
/// row still out of routing changes, so a concurrent cleanup's outcome is
/// never overwritten, and only while its environment still serves its
/// deployment: the environment row is locked first, as a promotion locks it,
/// so a promotion that moved the environment on is seen here and one that
/// comes after sees the replica. Returns whether it changed.
///
/// Taking the row out of routing retired its runtime health assignment (the
/// `deployment_containers` trigger), and a retired assignment is never probed
/// again. So, in the same transaction, the retired assignment is revived as a
/// fresh one would start (unknown state, no lease, under a new epoch so no
/// report from before the outage is accepted), keeping its id and so the
/// samples recorded before the failover, which deleting it would cascade
/// away. A replica that never had one gets one, as its deploy would have
/// given it. A replica back in routing is never left without health checks
/// and their alarms.
pub(crate) async fn reinstate_failed_over_row(
    db: &temps_database::DbConnection,
    container_row_id: i32,
    moved_host_port: Option<i32>,
) -> Result<bool, DeploymentError> {
    let failed = |step: &str, e: DbErr| DeploymentError::DatabaseError {
        reason: format!(
            "Failed to put failed-over replica (container row {container_row_id}) back into \
             routing ({step}): {e}"
        ),
    };
    let txn = db.begin().await.map_err(|e| failed("begin", e))?;
    let served = txn
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT e.id FROM deployment_containers c \
               JOIN deployments d ON d.id = c.deployment_id \
               JOIN environments e ON e.id = d.environment_id \
              WHERE c.id = $1 AND e.current_deployment_id = d.id \
             FOR UPDATE OF e",
            [container_row_id.into()],
        ))
        .await
        .map_err(|e| failed("lock the environment", e))?;
    if served.is_none() {
        // No longer the serving deployment: the next pass settles the row.
        return Ok(false);
    }
    let mut update = deployment_containers::Entity::update_many()
        .col_expr(
            deployment_containers::Column::Status,
            Expr::value(Some("running".to_string())),
        )
        .col_expr(
            deployment_containers::Column::DeletedAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        );
    if let Some(host_port) = moved_host_port {
        // Routed on the port the container publishes now.
        update = update.col_expr(
            deployment_containers::Column::HostPort,
            Expr::value(Some(host_port)),
        );
    }
    let result = update
        .filter(deployment_containers::Column::Id.eq(container_row_id))
        .filter(deployment_containers::Column::Status.is_in([
            CONTAINER_STATUS_FAILED_OVER,
            CONTAINER_STATUS_FAILED_OVER_RECOVERING,
        ]))
        .exec(&txn)
        .await
        .map_err(|e| failed("update the container row", e))?;
    if result.rows_affected != 1 {
        return Ok(false);
    }
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "UPDATE runtime_health_assignments a \
            SET node_id = c.node_id, execution_owner = NULL, session = NULL, \
                epoch = nextval('runtime_health_epoch'), renewal = 0, lease_until = NULL, \
                last_sequence = 0, observed_at = NULL, valid_until = NULL, state = 'unknown', \
                reason = 'not_checked', next_reconcile_at = clock_timestamp(), \
                failure_streak = 0, recovery_streak = 0, monitoring_lost = FALSE, \
                unknown_since = clock_timestamp(), alarm_state = 'unknown', \
                activated_at = NULL, retired_at = NULL \
           FROM deployment_containers c \
          WHERE c.id = $1 AND a.container_record_id = c.id AND a.retired_at IS NOT NULL",
        [container_row_id.into()],
    ))
    .await
    .map_err(|e| failed("revive the retired health assignment", e))?;
    txn.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO runtime_health_assignments (id, revision_id, container_record_id, node_id) \
         SELECT $2, r.id, c.id, c.node_id \
           FROM deployment_containers c \
           JOIN runtime_health_revisions r ON r.deployment_id = c.deployment_id \
          WHERE c.id = $1 \
         ON CONFLICT (container_record_id) DO NOTHING",
        [container_row_id.into(), uuid::Uuid::new_v4().into()],
    ))
    .await
    .map_err(|e| failed("restore the health assignment", e))?;
    txn.commit().await.map_err(|e| failed("commit", e))?;
    Ok(true)
}

impl DeploymentService {
    /// Check the failed-over replica `container_row_id` of a project
    /// `project_id` deployment on its node, now that the node is back, and
    /// put it back into routing or drop it ([`ReturnedReplica`]). An error
    /// (the node could not be asked, a removal failed) leaves the row as it
    /// is, for the next health check.
    ///
    /// Runs under the environment's lifecycle lock, with the deployment's
    /// state read again once it holds it, like pause and resume: a pause
    /// only stops the replicas in routing, so one put back into routing
    /// while the deployment is paused would keep running under it.
    pub async fn bring_back_failed_over_replica(
        &self,
        container_row_id: i32,
        project_id: i32,
    ) -> Result<ReturnedReplica, DeploymentError> {
        let row = deployment_containers::Entity::find_by_id(container_row_id)
            .filter(deployment_containers::Column::Status.is_in([
                CONTAINER_STATUS_FAILED_OVER,
                CONTAINER_STATUS_FAILED_OVER_RECOVERING,
            ]))
            .one(self.db.as_ref())
            .await
            .map_err(|e| DeploymentError::DatabaseError {
                reason: format!(
                    "Failed to load failed-over replica (container row {container_row_id}): {e}"
                ),
            })?;
        let Some(row) = row else {
            return Ok(ReturnedReplica::AlreadyHandled);
        };
        let Some(node_id) = row.node_id else {
            // Only a worker's replicas are failed over.
            return Ok(ReturnedReplica::AlreadyHandled);
        };
        let load_deployment = || async {
            deployments::Entity::find_by_id(row.deployment_id)
                .one(self.db.as_ref())
                .await
                .map_err(|e| DeploymentError::DatabaseError {
                    reason: format!(
                        "Failed to load deployment {} of failed-over replica (container row \
                         {container_row_id}): {e}",
                        row.deployment_id
                    ),
                })
        };
        let Some(deployment) = load_deployment().await? else {
            return Ok(ReturnedReplica::AlreadyHandled);
        };
        let lifecycle_lock = environment_lifecycle_lock(deployment.environment_id);
        let _lifecycle_guard = lifecycle_lock.lock().await;
        let Some(deployment) = load_deployment().await? else {
            return Ok(ReturnedReplica::AlreadyHandled);
        };
        if !super::lifecycle::PAUSABLE_DEPLOYMENT_STATES.contains(&deployment.state.as_str()) {
            debug!(
                node_id,
                deployment_id = deployment.id,
                state = %deployment.state,
                container_row_id,
                "Node recovered, but the replica's deployment is not serving; leaving its \
                 failed-over replica for after a resume"
            );
            return Ok(ReturnedReplica::Postponed);
        }

        let location = format!("node {node_id}");
        let deployer = self.deployer_for_node(Some(node_id)).await?;
        let inspected = tokio::time::timeout(
            REPLICA_INSPECT_TIMEOUT,
            deployer.get_container_info(&row.container_id),
        )
        .await
        .map_err(|_| DeploymentError::ContainerOperation {
            container_id: row.container_id.clone(),
            operation: "inspect",
            location: location.clone(),
            reason: format!(
                "the node did not answer within {}s",
                REPLICA_INSPECT_TIMEOUT.as_secs()
            ),
        })?;
        let info = match inspected {
            Ok(info) => Some(info),
            Err(temps_deployer::DeployerError::ContainerNotFound(_)) => None,
            Err(e) => {
                return Err(DeploymentError::ContainerOperation {
                    container_id: row.container_id.clone(),
                    operation: "inspect",
                    location,
                    reason: e.to_string(),
                })
            }
        };

        let on_node = info.as_ref().map_or(ReplicaOnNode::Gone, |info| {
            replica_on_node(&row, info, project_id)
        });
        if let ReplicaOnNode::Serves { host_port } = on_node {
            return Ok(
                if reinstate_failed_over_row(self.db.as_ref(), row.id, host_port).await? {
                    info!(
                        node_id,
                        project_id,
                        deployment_id = row.deployment_id,
                        container_id = %row.container_id,
                        recorded_host_port = ?row.host_port,
                        new_host_port = ?host_port,
                        "Node recovered: its replica still runs the deployment; put it back into \
                         routing without a redeploy"
                    );
                    ReturnedReplica::Reinstated
                } else {
                    ReturnedReplica::AlreadyHandled
                },
            );
        }

        // A replica the workload plane started is retired through the plane,
        // as every other teardown does: removed only from its node, the
        // workload would outlive it, and the plane would start it again.
        let workload = crate::services::plane_deployer::deployment_replica_workload(
            self.db.as_ref(),
            row.deployment_id,
            &row.container_id,
        )
        .await
        .map_err(|e| DeploymentError::ContainerOperation {
            container_id: row.container_id.clone(),
            operation: "look up the workload of",
            location: location.clone(),
            reason: e.to_string(),
        })?;
        if let Some(workload) = workload {
            crate::services::plane_deployer::retire_replica_workload(
                self.workload_plane.get().map(Arc::as_ref),
                row.deployment_id,
                &row.container_id,
                workload,
            )
            .await
            .map_err(|e| DeploymentError::ContainerOperation {
                container_id: row.container_id.clone(),
                operation: "retire",
                location: location.clone(),
                reason: e.to_string(),
            })?;
        }
        if info.is_some() {
            tokio::time::timeout(
                REPLICA_REMOVAL_TIMEOUT,
                crate::services::node_service::remove_owned_container(
                    deployer.as_ref(),
                    &row.container_id,
                    project_id,
                ),
            )
            .await
            .map_err(|_| DeploymentError::ContainerOperation {
                container_id: row.container_id.clone(),
                operation: "remove",
                location: location.clone(),
                reason: format!(
                    "the node did not finish within {}s",
                    REPLICA_REMOVAL_TIMEOUT.as_secs()
                ),
            })?
            .map_err(|e| DeploymentError::ContainerOperation {
                container_id: row.container_id.clone(),
                operation: "remove",
                location,
                reason: e.to_string(),
            })?;
        }
        info!(
            node_id,
            project_id,
            deployment_id = row.deployment_id,
            container_id = %row.container_id,
            "Node recovered, but its replica no longer runs the deployment; removed what was \
             left of it"
        );
        Ok(ReturnedReplica::Dropped)
    }

    /// Re-create the capacity a node's lost replicas left missing: a
    /// recovery redeploy (fenced like every failover recovery) from the
    /// deployment's recorded image when it has one, and otherwise a rebuild
    /// from the source it was built from (its uploaded archive or its Git
    /// ref). A rebuild replaces every replica, so it is the costlier path,
    /// but leaving the environment short of replicas until someone notices
    /// is worse. When there is nothing to rebuild from (the deployment is
    /// gone, or records no image, archive or repository), nothing is queued
    /// and the reason is returned, so a deployment that cannot be rebuilt is
    /// not an error retried every pass.
    pub async fn restore_failover_capacity(
        &self,
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<CapacityRestore, DeploymentError> {
        let source = match self
            .plan_redeploys(&[(project_id, environment_id, deployment_id)])
            .await?
            .pop()
        {
            Some(Ok(source)) => source,
            Some(Err(
                e @ (DeploymentError::NotFound(_) | DeploymentError::InvalidDeploymentState(_)),
            )) => {
                return Ok(CapacityRestore::Impossible {
                    reason: e.to_string(),
                })
            }
            Some(Err(e)) => return Err(e),
            None => {
                return Ok(CapacityRestore::Impossible {
                    reason: format!("no redeploy plan was produced for deployment {deployment_id}"),
                })
            }
        };
        let restore = match source {
            RedeploySource::Image { .. } => CapacityRestore::FromImage,
            RedeploySource::SourceBundle | RedeploySource::Git { .. } => CapacityRestore::Rebuilt,
        };
        self.dispatch_failover_redeploy(project_id, environment_id, deployment_id, source)
            .await?;
        Ok(restore)
    }

    /// Reload the route table now, for replicas put back into routing: a
    /// container row update fires no route-change notification.
    pub async fn reload_routes_for(
        &self,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<(), DeploymentError> {
        self.queue_service
            .send(temps_core::Job::ForceRouteReload(
                temps_core::ForceRouteReloadJob {
                    environment_id: Some(environment_id),
                    deployment_id: Some(deployment_id),
                    request_id: None,
                },
            ))
            .await
            .map_err(|e| {
                DeploymentError::QueueError(format!(
                    "Failed to request a route reload for deployment {deployment_id} \
                     (environment {environment_id}): {e}"
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_deployer::{ContainerInfo, ContainerStatus, PortMapping, Protocol};

    fn row(container_port: Option<i32>, host_port: Option<i32>) -> deployment_containers::Model {
        serde_json::from_value(serde_json::json!({
            "id": 41,
            "deployment_id": 12,
            "node_id": 3,
            "container_id": "abc123",
            "container_name": "shop-web-1",
            "container_port": container_port,
            "host_port": host_port,
            "health_state": "unknown",
            "status": CONTAINER_STATUS_FAILED_OVER,
            "deployed_at": "2026-01-01T00:00:00Z",
            "created_at": "2026-01-01T00:00:00Z",
            "deleted_at": "2026-01-01T00:05:00Z",
        }))
        .expect("container fixture matches the entity")
    }

    fn info(status: ContainerStatus, deploy_id: &str, ports: &[(u16, u16)]) -> ContainerInfo {
        ContainerInfo {
            container_id: "abc123".into(),
            container_name: "shop-web-1".into(),
            status,
            ports: ports
                .iter()
                .map(|(container_port, host_port)| PortMapping {
                    host_port: *host_port,
                    container_port: *container_port,
                    protocol: Protocol::Tcp,
                    host_ip: None,
                })
                .collect(),
            labels: [
                ("sh.temps.managed", "true"),
                ("sh.temps.project_id", "5"),
                ("sh.temps.deploy_id", deploy_id),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            ..ContainerInfo::default()
        }
    }

    #[test]
    fn a_running_replica_on_its_routed_port_still_serves() {
        let row = row(Some(3000), Some(32012));
        assert_eq!(
            replica_on_node(
                &row,
                &info(ContainerStatus::Running, "12", &[(3000, 32012)]),
                5
            ),
            ReplicaOnNode::Serves { host_port: None }
        );
    }

    /// The reported failure: a worker powered off past the failover grace
    /// came back, its agent restarted the replicas once the mesh interface
    /// existed, and Docker gave each a new host port. They were all dropped
    /// as gone. The same container on a new port is the same replica: it is
    /// put back on the port it publishes now.
    #[test]
    fn a_replica_restarted_on_a_new_host_port_still_serves_there() {
        let row = row(Some(3000), Some(32012));
        assert_eq!(
            replica_on_node(
                &row,
                &info(ContainerStatus::Running, "12", &[(3000, 41877)]),
                5
            ),
            ReplicaOnNode::Serves {
                host_port: Some(41877)
            }
        );
        // Another container port published is not the routed one.
        assert_eq!(
            replica_on_node(
                &row,
                &info(ContainerStatus::Running, "12", &[(9090, 41877)]),
                5
            ),
            ReplicaOnNode::Gone
        );
    }

    #[test]
    fn a_replica_that_changed_is_dropped() {
        let row = row(Some(3000), Some(32012));
        for (case, info, project_id) in [
            (
                "stopped",
                info(ContainerStatus::Exited, "12", &[(3000, 32012)]),
                5,
            ),
            (
                "another deployment",
                info(ContainerStatus::Running, "13", &[(3000, 32012)]),
                5,
            ),
            (
                "another project",
                info(ContainerStatus::Running, "12", &[(3000, 32012)]),
                6,
            ),
            (
                "the routed port no longer published",
                info(ContainerStatus::Running, "12", &[]),
                5,
            ),
        ] {
            assert_eq!(
                replica_on_node(&row, &info, project_id),
                ReplicaOnNode::Gone,
                "{case}"
            );
        }
    }

    /// Only a row still out of routing is put back: one a cleanup already
    /// settled keeps its outcome.
    #[tokio::test]
    async fn only_a_failed_over_row_is_put_back_into_routing() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{preset::Preset, upstream_config::UpstreamList};
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping: Docker runtime unavailable: {error}");
                return;
            }
            Err(error) => panic!("could not create the test database: {error}"),
        };
        let db = database.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("Shop".into()),
            slug: Set("shop".into()),
            repo_owner: Set("owner".into()),
            repo_name: Set("repo".into()),
            main_branch: Set("main".into()),
            preset: Set(Preset::NextJs),
            directory: Set("/".into()),
            created_at: Set(now),
            updated_at: Set(now),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".into()),
            slug: Set("production".into()),
            host: Set("shop.example.test".into()),
            subdomain: Set("shop".into()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("environment");
        let deployment = deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set("shop-1".into()),
            state: Set("completed".into()),
            metadata: Set(Some(deployments::DeploymentMetadata::default())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("deployment");
        let serve = |current: Option<i32>| {
            let mut serving: environments::ActiveModel = environment.clone().into();
            serving.current_deployment_id = Set(current);
            serving.update(db.as_ref())
        };
        serve(Some(deployment.id)).await.expect("serving");
        let mut rows = Vec::new();
        for (name, status) in [
            ("failed-over", CONTAINER_STATUS_FAILED_OVER),
            ("recovering", CONTAINER_STATUS_FAILED_OVER_RECOVERING),
            (
                "settled",
                crate::services::node_service::CONTAINER_STATUS_RETIRED,
            ),
        ] {
            let row = deployment_containers::ActiveModel {
                deployment_id: Set(deployment.id),
                container_id: Set(name.into()),
                container_name: Set(name.into()),
                container_port: Set(Some(3000)),
                host_port: Set(Some(32000)),
                status: Set(Some(status.into())),
                created_at: Set(now),
                deployed_at: Set(now),
                deleted_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("container row");
            rows.push(row.id);
        }

        // The deployment has a runtime health revision, and the failover
        // retired the first replica's assignment.
        let revision = uuid::Uuid::new_v4();
        let retired = uuid::Uuid::new_v4();
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO runtime_health_revisions (id, project_id, environment_id, deployment_id, \
             configuration) VALUES ($1, $2, $3, $4, '{}'::jsonb)",
            [
                revision.into(),
                project.id.into(),
                environment.id.into(),
                deployment.id.into(),
            ],
        ))
        .await
        .expect("revision");
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO runtime_health_assignments (id, revision_id, container_record_id, \
             retired_at) VALUES ($1, $2, $3, clock_timestamp())",
            [retired.into(), revision.into(), rows[0].into()],
        ))
        .await
        .expect("retired assignment");
        // What the replica reported before its node was lost.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO runtime_health_samples (assignment_id, epoch, sequence, state, reason, \
             valid_until) SELECT id, epoch, 1, 'unhealthy', 'timeout', clock_timestamp() \
             FROM runtime_health_assignments WHERE id = $1",
            [retired.into()],
        ))
        .await
        .expect("sample from before the outage");
        let epoch_before = |db: Arc<temps_database::DbConnection>| async move {
            db.query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT epoch FROM runtime_health_assignments WHERE id = $1",
                [retired.into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<i64>("", "epoch")
            .unwrap()
        };
        let retired_epoch = epoch_before(db.clone()).await;

        assert!(reinstate_failed_over_row(db.as_ref(), rows[0], None)
            .await
            .unwrap());
        // Restarted by its rebooted node on a new host port: routed there.
        assert!(reinstate_failed_over_row(db.as_ref(), rows[1], Some(41877))
            .await
            .unwrap());
        assert_eq!(
            deployment_containers::Entity::find_by_id(rows[1])
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("row")
                .host_port,
            Some(41877)
        );
        assert!(!reinstate_failed_over_row(db.as_ref(), rows[2], None)
            .await
            .unwrap());
        // Twice is a no-op: it is already back.
        assert!(!reinstate_failed_over_row(db.as_ref(), rows[0], None)
            .await
            .unwrap());

        // Each replica back in routing has a live health assignment again,
        // the first one a fresh one in place of the retired.
        let assignments = db
            .query_all(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT id, container_record_id, retired_at IS NULL AS live \
                 FROM runtime_health_assignments ORDER BY container_record_id",
                [],
            ))
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.try_get::<uuid::Uuid>("", "id").unwrap(),
                    row.try_get::<i32>("", "container_record_id").unwrap(),
                    row.try_get::<bool>("", "live").unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            assignments
                .iter()
                .map(|(_, row, live)| (*row, *live))
                .collect::<Vec<_>>(),
            vec![(rows[0], true), (rows[1], true)],
            "the settled row gets none"
        );
        assert_eq!(
            assignments[0].0, retired,
            "the retired assignment is revived, not replaced"
        );
        assert_ne!(
            epoch_before(db.clone()).await,
            retired_epoch,
            "under a new epoch, so no report from before the outage is accepted"
        );
        let samples = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT COUNT(*) AS n FROM runtime_health_samples WHERE assignment_id = $1",
                [retired.into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<i64>("", "n")
            .unwrap();
        assert_eq!(samples, 1, "what it reported before the outage is kept");

        let stored: Vec<(Option<String>, bool)> = deployment_containers::Entity::find()
            .filter(deployment_containers::Column::Id.is_in(rows.clone()))
            .order_by_asc(deployment_containers::Column::Id)
            .all(db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.status, row.deleted_at.is_none()))
            .collect();
        assert_eq!(
            stored,
            vec![
                (Some("running".to_string()), true),
                (Some("running".to_string()), true),
                (
                    Some(crate::services::node_service::CONTAINER_STATUS_RETIRED.to_string()),
                    false
                ),
            ]
        );

        // A promotion moved the environment on: a failed-over replica of
        // the deployment it no longer serves stays out of routing.
        let superseded = deployment_containers::ActiveModel {
            deployment_id: Set(deployment.id),
            container_id: Set("superseded".into()),
            container_name: Set("superseded".into()),
            status: Set(Some(CONTAINER_STATUS_FAILED_OVER.into())),
            created_at: Set(now),
            deployed_at: Set(now),
            deleted_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("container row");
        serve(None).await.expect("moved on");
        assert!(!reinstate_failed_over_row(db.as_ref(), superseded.id, None)
            .await
            .unwrap());
        let kept = deployment_containers::Entity::find_by_id(superseded.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("row");
        assert_eq!(
            kept.status.as_deref(),
            Some(CONTAINER_STATUS_FAILED_OVER),
            "still out of routing"
        );
    }

    /// A paused deployment's failed-over replica is left out of routing,
    /// untouched and without asking its node. A deployment with no recorded
    /// image is rebuilt from its source to replace a missing replica, and
    /// one that is gone is reported as impossible to restore, not an error.
    #[tokio::test]
    async fn a_paused_deployment_waits_and_a_source_built_one_is_rebuilt() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{nodes, preset::Preset, upstream_config::UpstreamList};
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping: Docker runtime unavailable: {error}");
                return;
            }
            Err(error) => panic!("could not create the test database: {error}"),
        };
        let db = database.connection_arc();
        let now = chrono::Utc::now();
        let project = projects::ActiveModel {
            name: Set("Shop".into()),
            slug: Set("shop".into()),
            repo_owner: Set("owner".into()),
            repo_name: Set("repo".into()),
            main_branch: Set("main".into()),
            preset: Set(Preset::NextJs),
            directory: Set("/".into()),
            created_at: Set(now),
            updated_at: Set(now),
            is_deleted: Set(false),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".into()),
            slug: Set("production".into()),
            host: Set("shop.example.test".into()),
            subdomain: Set("shop".into()),
            upstreams: Set(UpstreamList::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("environment");
        // The worker's address answers nothing: the pass must not ask it.
        let node = nodes::ActiveModel {
            name: Set("worker-back".into()),
            token_hash: Set("unused".into()),
            token_encrypted: Set(None),
            address: Set("https://127.0.0.1:1".into()),
            private_address: Set("127.0.0.1".into()),
            role: Set("worker".into()),
            status: Set("active".into()),
            labels: Set(serde_json::json!({})),
            capacity: Set(serde_json::json!({})),
            dns_resolver_consecutive_failures: Set(0),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("node");
        let deployment = |state: &'static str, image: Option<&'static str>| {
            deployments::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(environment.id),
                slug: Set(format!("shop-{state}")),
                state: Set(state.into()),
                metadata: Set(Some(deployments::DeploymentMetadata {
                    external_image_ref: image.map(str::to_string),
                    ..Default::default()
                })),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
        };
        let paused = deployment("paused", Some("registry.example.test/shop:1"))
            .await
            .expect("paused deployment");
        let from_source = deployment("completed", None)
            .await
            .expect("source deployment");
        let row = deployment_containers::ActiveModel {
            deployment_id: Set(paused.id),
            node_id: Set(Some(node.id)),
            container_id: Set("paused-replica".into()),
            container_name: Set("paused-replica".into()),
            container_port: Set(Some(3000)),
            host_port: Set(Some(32000)),
            status: Set(Some(CONTAINER_STATUS_FAILED_OVER.into())),
            created_at: Set(now),
            deployed_at: Set(now),
            deleted_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("container row");

        let service = super::super::tests::create_deployment_service_for_test(db.clone());
        assert_eq!(
            service
                .bring_back_failed_over_replica(row.id, project.id)
                .await
                .expect("a paused deployment is not an error"),
            ReturnedReplica::Postponed
        );
        let stored = deployment_containers::Entity::find_by_id(row.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("row");
        assert_eq!(
            (stored.status.as_deref(), stored.deleted_at.is_some()),
            (Some(CONTAINER_STATUS_FAILED_OVER), true),
            "still out of routing"
        );

        let mut queued = service.queue_service.subscribe();
        assert_eq!(
            service
                .restore_failover_capacity(project.id, environment.id, from_source.id)
                .await
                .expect("a Git project can be rebuilt"),
            CapacityRestore::Rebuilt
        );
        let rebuild = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match queued.recv().await {
                    Ok(temps_core::Job::GitPushEvent(job)) => break job,
                    Ok(_) => continue,
                    Err(e) => panic!("queue closed before the rebuild was queued: {e}"),
                }
            }
        })
        .await
        .expect("the rebuild is queued");
        assert_eq!(rebuild.recovery_of_deployment_id, Some(from_source.id));
        assert!(matches!(
            service
                .restore_failover_capacity(project.id, environment.id, i32::MAX)
                .await
                .expect("a deployment that is gone has nothing to replace"),
            CapacityRestore::Impossible { .. }
        ));
    }

    #[test]
    fn a_replica_that_publishes_nothing_is_compared_on_ownership_and_state() {
        let row = row(None, None);
        assert_eq!(
            replica_on_node(&row, &info(ContainerStatus::Running, "12", &[]), 5),
            ReplicaOnNode::Serves { host_port: None }
        );
    }
}
