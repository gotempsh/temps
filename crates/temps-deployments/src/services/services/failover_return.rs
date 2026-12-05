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
//! - stopped, gone, or no longer what was routed: whatever is left of it is
//!   removed from the node ([`ReturnedReplica::Dropped`]), and only that
//!   capacity is missing. The caller restores it from the deployment's image
//!   ([`DeploymentService::redeploy_image_for_failover`]), never by a build.

use super::*;
use crate::services::node_service::{
    CONTAINER_STATUS_FAILED_OVER, CONTAINER_STATUS_FAILED_OVER_RECOVERING,
};
use sea_orm::sea_query::Expr;

/// How long inspecting one replica on its node may take.
const REPLICA_INSPECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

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
}

/// Whether `info`, the container Docker reports for `row` on its node, is
/// still the replica that was routed: Temps' container of `project_id` and
/// `row`'s deployment, running, and publishing the port the route dialled.
pub(crate) fn still_serves(
    row: &deployment_containers::Model,
    info: &temps_deployer::ContainerInfo,
    project_id: i32,
) -> bool {
    let label = |key: &str| info.labels.get(key).map(String::as_str);
    let ours = label("sh.temps.managed") == Some("true")
        && label("sh.temps.project_id") == Some(project_id.to_string().as_str())
        && label("sh.temps.deploy_id") == Some(row.deployment_id.to_string().as_str());
    let published = match (row.container_port, row.host_port) {
        (Some(container_port), Some(host_port)) => info.ports.iter().any(|mapping| {
            i32::from(mapping.container_port) == container_port
                && i32::from(mapping.host_port) == host_port
        }),
        // Nothing was published: nothing to compare.
        _ => true,
    };
    ours && published && matches!(info.status, temps_deployer::ContainerStatus::Running)
}

/// Put the failed-over replica `container_row_id` back into routing. Only a
/// row still out of routing changes, so a concurrent cleanup's outcome is
/// never overwritten. Returns whether it changed.
pub(crate) async fn reinstate_failed_over_row(
    db: &temps_database::DbConnection,
    container_row_id: i32,
) -> Result<bool, DeploymentError> {
    let result = deployment_containers::Entity::update_many()
        .col_expr(
            deployment_containers::Column::Status,
            Expr::value(Some("running".to_string())),
        )
        .col_expr(
            deployment_containers::Column::DeletedAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .filter(deployment_containers::Column::Id.eq(container_row_id))
        .filter(deployment_containers::Column::Status.is_in([
            CONTAINER_STATUS_FAILED_OVER,
            CONTAINER_STATUS_FAILED_OVER_RECOVERING,
        ]))
        .exec(db)
        .await
        .map_err(|e| DeploymentError::DatabaseError {
            reason: format!(
                "Failed to put failed-over replica (container row {container_row_id}) back into \
                 routing: {e}"
            ),
        })?;
    Ok(result.rows_affected == 1)
}

impl DeploymentService {
    /// Check the failed-over replica `container_row_id` of a project
    /// `project_id` deployment on its node, now that the node is back, and
    /// put it back into routing or drop it ([`ReturnedReplica`]). An error
    /// (the node could not be asked, a removal failed) leaves the row as it
    /// is, for the next health check.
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

        if info
            .as_ref()
            .is_some_and(|info| still_serves(&row, info, project_id))
        {
            return Ok(
                if reinstate_failed_over_row(self.db.as_ref(), row.id).await? {
                    info!(
                        node_id,
                        project_id,
                        deployment_id = row.deployment_id,
                        container_id = %row.container_id,
                        "Node recovered: its replica still runs the deployment; put it back into \
                         routing without a redeploy"
                    );
                    ReturnedReplica::Reinstated
                } else {
                    ReturnedReplica::AlreadyHandled
                },
            );
        }

        if info.is_some() {
            crate::services::node_service::remove_owned_container(
                deployer.as_ref(),
                &row.container_id,
                project_id,
            )
            .await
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

    /// Restore the capacity a node's dropped replicas left missing from the
    /// deployment's image, without a build: a recovery redeploy (fenced like
    /// every failover recovery) when the deployment runs a recorded image.
    /// Returns `false`, queuing nothing, when the deployment was built from
    /// source: rebuilding it would replace every replica on every node for
    /// the sake of the ones that are missing.
    pub async fn redeploy_image_for_failover(
        &self,
        project_id: i32,
        environment_id: i32,
        deployment_id: i32,
    ) -> Result<bool, DeploymentError> {
        let source = self
            .plan_redeploys(&[(project_id, environment_id, deployment_id)])
            .await?
            .pop()
            .unwrap_or_else(|| {
                Err(DeploymentError::Other(format!(
                    "No redeploy plan was produced for deployment {deployment_id}"
                )))
            })?;
        if !matches!(source, RedeploySource::Image { .. }) {
            return Ok(false);
        }
        self.dispatch_failover_redeploy(project_id, environment_id, deployment_id, source)
            .await?;
        Ok(true)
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
        assert!(still_serves(
            &row,
            &info(ContainerStatus::Running, "12", &[(3000, 32012)]),
            5
        ));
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
                "another host port",
                info(ContainerStatus::Running, "12", &[(3000, 32013)]),
                5,
            ),
        ] {
            assert!(!still_serves(&row, &info, project_id), "{case}");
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

        assert!(reinstate_failed_over_row(db.as_ref(), rows[0])
            .await
            .unwrap());
        assert!(reinstate_failed_over_row(db.as_ref(), rows[1])
            .await
            .unwrap());
        assert!(!reinstate_failed_over_row(db.as_ref(), rows[2])
            .await
            .unwrap());
        // Twice is a no-op: it is already back.
        assert!(!reinstate_failed_over_row(db.as_ref(), rows[0])
            .await
            .unwrap());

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
    }

    #[test]
    fn a_replica_that_publishes_nothing_is_compared_on_ownership_and_state() {
        let row = row(None, None);
        assert!(still_serves(
            &row,
            &info(ContainerStatus::Running, "12", &[]),
            5
        ));
    }
}
