// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The stop grace period a deployment's containers get when Temps stops
//! them (a superseded deployment after a redeploy or rollback, or an
//! operator's stop, pause or restart), the teardown budget that has to cover
//! it, and the graceful stop and removal of a legacy container.

use sea_orm::EntityTrait;

/// The grace period an environment's containers get between SIGTERM and
/// SIGKILL whenever Temps stops one that served traffic: the environment's
/// stop timeout, else the project's, else 60 s when it has a public port
/// (ADR-143) and the platform default (10 s) when it does not. A
/// failed lookup falls back to the default, with a warning: the stop must
/// still happen.
pub(crate) async fn environment_stop_grace(
    db: &sea_orm::DatabaseConnection,
    environment_id: i32,
) -> std::time::Duration {
    let configured = async {
        let configured = configured_stop_timeout(db, environment_id).await?;
        if configured.seconds.is_some() || !configured.may_hold_a_port {
            return Ok::<_, sea_orm::DbErr>(configured.seconds);
        }
        Ok(
            temps_entities::workload_public_ports::environment_claim_node(db, environment_id)
                .await?
                .map(|_| temps_core::public_ports::STOP_TIMEOUT_WITH_PORT_SECONDS),
        )
    }
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(
            environment_id,
            %error,
            "Could not read the stop timeout; stopping containers with the default grace period"
        );
        None
    });
    std::time::Duration::from_secs(
        temps_config::deployment_config::resolve_stop_timeout_seconds(configured),
    )
}

/// What an environment's settings, and its project's, say about stopping it.
pub(crate) struct ConfiguredStopTimeout {
    pub(crate) seconds: Option<i32>,
    may_hold_a_port: bool,
}

pub(crate) async fn configured_stop_timeout(
    db: &sea_orm::DatabaseConnection,
    environment_id: i32,
) -> Result<ConfiguredStopTimeout, sea_orm::DbErr> {
    let Some(environment) = temps_entities::environments::Entity::find_by_id(environment_id)
        .one(db)
        .await?
    else {
        return Ok(ConfiguredStopTimeout {
            seconds: None,
            may_hold_a_port: false,
        });
    };
    let may_hold_a_port = pinned_to_one_node(&environment);
    let own = environment
        .deployment_config
        .as_ref()
        .and_then(|config| config.stop_timeout_seconds);
    let seconds = match own {
        Some(seconds) => Some(seconds),
        None => temps_entities::projects::Entity::find_by_id(environment.project_id)
            .one(db)
            .await?
            .and_then(|project| project.deployment_config)
            .and_then(|config| config.stop_timeout_seconds),
    };
    Ok(ConfiguredStopTimeout {
        seconds,
        may_hold_a_port,
    })
}

/// Whether `environment` could have a public port: claiming one pins it to
/// its server. Asked first, so others cost no extra query.
fn pinned_to_one_node(environment: &temps_entities::environments::Model) -> bool {
    environment
        .deployment_config
        .as_ref()
        .and_then(|config| config.target_nodes.as_ref())
        .is_some_and(|nodes| nodes.len() == 1)
}

/// [`environment_stop_grace`] for several environments in two queries, one for
/// the environments and one for their projects, and a third for the public
/// ports of those pinned to one server. An environment missing from
/// the answer, or a failed read, gets the platform default, with a warning.
pub(crate) async fn stop_graces(
    db: &sea_orm::DatabaseConnection,
    environment_ids: &[i32],
) -> std::collections::HashMap<i32, std::time::Duration> {
    use sea_orm::{ColumnTrait, QueryFilter};
    let configured = async {
        let environments = temps_entities::environments::Entity::find()
            .filter(temps_entities::environments::Column::Id.is_in(environment_ids.to_vec()))
            .all(db)
            .await?;
        let project_ids: Vec<i32> = environments
            .iter()
            .map(|environment| environment.project_id)
            .collect();
        let projects: std::collections::HashMap<i32, Option<i32>> =
            temps_entities::projects::Entity::find()
                .filter(temps_entities::projects::Column::Id.is_in(project_ids))
                .all(db)
                .await?
                .into_iter()
                .map(|project| {
                    let seconds = project
                        .deployment_config
                        .and_then(|config| config.stop_timeout_seconds);
                    (project.id, seconds)
                })
                .collect();
        let pinned: Vec<i32> = environments
            .iter()
            .filter(|environment| pinned_to_one_node(environment))
            .map(|environment| environment.id)
            .collect();
        let with_ports = if pinned.is_empty() {
            std::collections::HashSet::new()
        } else {
            temps_entities::workload_public_ports::environments_with_claims(db, &pinned).await?
        };
        let environments: Vec<(i32, i32, Option<i32>)> = environments
            .into_iter()
            .map(|environment| {
                let own = environment
                    .deployment_config
                    .as_ref()
                    .and_then(|config| config.stop_timeout_seconds)
                    .or_else(|| {
                        let inherited = projects.get(&environment.project_id).copied().flatten();
                        inherited.or(with_ports
                            .contains(&environment.id)
                            .then_some(temps_core::public_ports::STOP_TIMEOUT_WITH_PORT_SECONDS))
                    });
                (environment.id, environment.project_id, own)
            })
            .collect();
        Ok::<_, sea_orm::DbErr>((environments, projects))
    }
    .await;
    let (environments, projects) = configured.unwrap_or_else(|error| {
        tracing::warn!(
            %error,
            "Could not read the stop timeouts; stopping containers with the default grace period"
        );
        (Vec::new(), std::collections::HashMap::new())
    });
    resolve_stop_graces(environment_ids, &environments, &projects)
}

/// Each environment's grace period from its own stop timeout, else its
/// project's, else the platform default.
fn resolve_stop_graces(
    environment_ids: &[i32],
    environments: &[(i32, i32, Option<i32>)],
    projects: &std::collections::HashMap<i32, Option<i32>>,
) -> std::collections::HashMap<i32, std::time::Duration> {
    let configured: std::collections::HashMap<i32, Option<i32>> = environments
        .iter()
        .map(|(id, project_id, own)| {
            (
                *id,
                own.or_else(|| projects.get(project_id).copied().flatten()),
            )
        })
        .collect();
    environment_ids
        .iter()
        .map(|id| {
            let seconds = temps_config::deployment_config::resolve_stop_timeout_seconds(
                configured.get(id).copied().flatten(),
            );
            (*id, std::time::Duration::from_secs(seconds))
        })
        .collect()
}

/// How long one container's stop-and-remove may take before the sweep gives
/// up on it: `base`, which already covers the default 10 s grace, plus any
/// grace beyond that. A long stop timeout must not be cut short by the
/// teardown's own ceiling.
pub(crate) fn teardown_budget(
    base: std::time::Duration,
    grace: std::time::Duration,
) -> std::time::Duration {
    let default_grace = std::time::Duration::from_secs(
        temps_config::deployment_config::resolve_stop_timeout_seconds(None),
    );
    base.saturating_add(grace.saturating_sub(default_grace))
}

impl super::MarkDeploymentCompleteJob {
    /// Stop (best effort) and remove a legacy container through its node's
    /// deployer. An already-removed container counts as removed.
    pub(super) async fn stop_and_remove_container(
        &self,
        deployer: &dyn temps_deployer::ContainerDeployer,
        container_id: &str,
        stop_grace: std::time::Duration,
    ) -> Result<(), String> {
        // Stop container first, giving in-flight requests the stop timeout.
        match deployer
            .stop_container_with_grace(container_id, stop_grace)
            .await
        {
            Ok(_) => {
                self.log(format!("Stopped container {}", container_id))
                    .await
                    .ok();
            }
            Err(e) => {
                self.log(format!("Failed to stop container {}: {}", container_id, e))
                    .await
                    .ok();
            }
        }

        // Remove container from Docker. A container that is already gone
        // (pruned, removed by hand, lost with its node's disk) is torn down:
        // retrying could never succeed and would keep the deployment in the
        // sweep forever.
        match deployer.remove_container(container_id).await {
            Ok(_) => {
                self.log(format!("Removed container {}", container_id))
                    .await
                    .ok();
            }
            Err(temps_deployer::DeployerError::ContainerNotFound(_)) => {
                self.log(format!(
                    "Container {} was already removed from Docker",
                    container_id
                ))
                .await
                .ok();
            }
            Err(e) => {
                self.log(format!(
                    "Failed to remove container {}: {}",
                    container_id, e
                ))
                .await
                .ok();
                return Err(format!("Failed to remove container {container_id}: {e}"));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graces_come_from_the_environment_then_its_project_then_the_default() {
        let projects = std::collections::HashMap::from([(1, Some(45)), (2, None)]);
        let environments = [(10, 1, Some(5)), (11, 1, None), (12, 2, None)];
        let graces = resolve_stop_graces(&[10, 11, 12, 13], &environments, &projects);
        let secs = |id: i32| graces.get(&id).map(|grace| grace.as_secs());
        assert_eq!(secs(10), Some(5), "the environment's own timeout wins");
        assert_eq!(secs(11), Some(45), "else the project's");
        let default = temps_config::deployment_config::resolve_stop_timeout_seconds(None);
        assert_eq!(secs(12), Some(default), "else the default");
        assert_eq!(
            secs(13),
            Some(default),
            "a missing environment gets the default"
        );
    }

    #[test]
    fn teardown_budget_grows_with_a_grace_period_longer_than_the_default() {
        let base = std::time::Duration::from_secs(super::super::CONTAINER_TEARDOWN_TIMEOUT_SECS);
        assert_eq!(
            teardown_budget(base, std::time::Duration::from_secs(10)),
            base,
            "the default grace keeps today's ceiling"
        );
        assert_eq!(
            teardown_budget(base, std::time::Duration::from_secs(1)),
            base
        );
        assert_eq!(
            teardown_budget(base, std::time::Duration::from_secs(600)),
            base + std::time::Duration::from_secs(590)
        );
    }
}
