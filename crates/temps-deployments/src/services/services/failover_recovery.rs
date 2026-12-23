// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a node failover needs to know about an environment before it queues
//! a recovery redeploy: its names, for the operator, and the node pin and
//! label selector its placement resolves to, so a redeploy the pin makes
//! impossible is not queued at all.

use super::redeploy::check_redeploy_plan_batch;
use super::*;
use temps_config::deployment_config::DeploymentConfigExt;

/// An environment's placement as a recovery redeploy would resolve it: the
/// environment's `target_nodes` / `target_labels`, else the project's (the
/// deploy path's resolution, `DeploymentConfigExt::merge`).
#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryPlacement {
    pub project_id: i32,
    pub project_slug: String,
    pub environment_id: i32,
    pub environment_name: String,
    /// Node IDs the environment is pinned to; `None` when it is not pinned.
    pub target_nodes: Option<Vec<i32>>,
    /// Label selector the nodes must match; `None` when there is none.
    pub target_labels: Option<serde_json::Value>,
}

impl RecoveryPlacement {
    /// `<project>/<environment>`, how alarms name the environment.
    pub fn label(&self) -> String {
        format!("{}/{}", self.project_slug, self.environment_name)
    }

    /// Console path of the environment's settings, where its placement is.
    pub fn settings_path(&self) -> String {
        format!(
            "/projects/{}/environments?environment={}&view=settings",
            self.project_slug, self.environment_id
        )
    }

    fn resolve(environment: &environments::Model, project: &projects::Model) -> Self {
        let configs = [
            environment.deployment_config.as_ref(),
            project.deployment_config.as_ref(),
        ];
        Self {
            project_id: project.id,
            project_slug: project.slug.clone(),
            environment_id: environment.id,
            environment_name: environment.name.clone(),
            target_nodes: configs
                .iter()
                .flatten()
                .find_map(|config| config.configured_target_nodes().map(<[i32]>::to_vec)),
            target_labels: configs
                .iter()
                .flatten()
                .find_map(|config| config.configured_target_labels().cloned()),
        }
    }
}

impl DeploymentService {
    /// The [`RecoveryPlacement`] of each environment in `environment_ids`
    /// that still exists, in one query. Deleted environments and projects are
    /// left out: there is nothing to recover. At most
    /// [`MAX_REDEPLOY_PLAN_BATCH`] IDs per call.
    pub async fn recovery_placements(
        &self,
        environment_ids: &[i32],
    ) -> Result<Vec<RecoveryPlacement>, DeploymentError> {
        recovery_placements_in(self.db.as_ref(), environment_ids).await
    }
}

/// [`DeploymentService::recovery_placements`] over `db`.
pub(crate) async fn recovery_placements_in(
    db: &temps_database::DbConnection,
    environment_ids: &[i32],
) -> Result<Vec<RecoveryPlacement>, DeploymentError> {
    if environment_ids.is_empty() {
        return Ok(Vec::new());
    }
    check_redeploy_plan_batch(environment_ids.len())?;
    let rows = environments::Entity::find()
        .filter(environments::Column::Id.is_in(environment_ids.to_vec()))
        .filter(environments::Column::DeletedAt.is_null())
        .find_also_related(projects::Entity)
        .all(db)
        .await
        .map_err(|e| DeploymentError::DatabaseError {
            reason: format!(
                "Failed to load environments {environment_ids:?} and their projects to check \
                 where their failover recovery can run: {e}"
            ),
        })?;
    Ok(rows
        .iter()
        .filter_map(|(environment, project)| {
            let project = project.as_ref().filter(|project| !project.is_deleted)?;
            Some(RecoveryPlacement::resolve(environment, project))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::deployment_config::DeploymentConfig;

    fn config(
        target_nodes: Option<Vec<i32>>,
        labels: Option<serde_json::Value>,
    ) -> DeploymentConfig {
        DeploymentConfig {
            target_nodes,
            target_labels: labels,
            ..Default::default()
        }
    }

    fn environment(id: i32, deployment_config: Option<DeploymentConfig>) -> environments::Model {
        let mut environment: environments::Model = serde_json::from_value(serde_json::json!({
            "id": id,
            "project_id": 1,
            "name": "production",
            "slug": "production",
            "subdomain": "app",
            "host": "",
            "upstreams": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "is_preview": false,
            "protected": false,
            "sleeping": false
        }))
        .expect("environment fixture matches the entity");
        environment.deployment_config = deployment_config;
        environment
    }

    fn project(deployment_config: Option<DeploymentConfig>) -> projects::Model {
        let mut project = crate::jobs::temps_yaml::test_support::uploaded_source_project(1);
        project.slug = "shop".to_string();
        project.deployment_config = deployment_config;
        project
    }

    #[test]
    fn the_environment_pin_wins_over_the_project_pin() {
        let placement = RecoveryPlacement::resolve(
            &environment(7, Some(config(Some(vec![3]), None))),
            &project(Some(config(
                Some(vec![4, 5]),
                Some(serde_json::json!({"region": "eu"})),
            ))),
        );
        assert_eq!(placement.target_nodes, Some(vec![3]));
        assert_eq!(
            placement.target_labels,
            Some(serde_json::json!({"region": "eu"})),
            "labels the environment does not set come from the project"
        );
        assert_eq!(placement.label(), "shop/production");
        assert_eq!(
            placement.settings_path(),
            "/projects/shop/environments?environment=7&view=settings"
        );
    }

    #[test]
    fn an_empty_environment_pin_falls_back_to_the_project() {
        let placement = RecoveryPlacement::resolve(
            &environment(7, Some(config(Some(vec![]), Some(serde_json::json!({}))))),
            &project(Some(config(Some(vec![4]), None))),
        );
        assert_eq!(placement.target_nodes, Some(vec![4]));
        assert_eq!(placement.target_labels, None);
    }

    #[test]
    fn an_unpinned_environment_has_no_pin() {
        let placement = RecoveryPlacement::resolve(&environment(7, None), &project(None));
        assert_eq!(placement.target_nodes, None);
        assert_eq!(placement.target_labels, None);
    }

    #[tokio::test]
    async fn recovery_placements_skip_deleted_projects_and_make_one_query() {
        let mut deleted = project(None);
        deleted.id = 2;
        deleted.is_deleted = true;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![
                    (
                        environment(7, Some(config(Some(vec![3]), None))),
                        Some(project(None)),
                    ),
                    (environment(8, None), Some(deleted)),
                ]])
                .into_connection(),
        );
        let placements = recovery_placements_in(db.as_ref(), &[7, 8])
            .await
            .expect("placements load");
        assert_eq!(placements.len(), 1);
        assert_eq!(placements[0].environment_id, 7);
        assert_eq!(placements[0].target_nodes, Some(vec![3]));
        let log = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("db still has owners"))
            .into_transaction_log();
        assert_eq!(log.len(), 1, "one JOIN, not a query per environment");
    }

    #[tokio::test]
    async fn recovery_placements_report_which_environments_failed_to_load() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let error = recovery_placements_in(db.as_ref(), &[7])
            .await
            .expect_err("a database error is returned");
        let message = error.to_string();
        assert!(message.contains("[7]"), "{message}");
        assert!(message.contains("connection reset"), "{message}");
    }

    #[tokio::test]
    async fn recovery_placements_of_nothing_make_no_query() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        assert!(recovery_placements_in(db.as_ref(), &[])
            .await
            .expect("empty")
            .is_empty());
    }
}
