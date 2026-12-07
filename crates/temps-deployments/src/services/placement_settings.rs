// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a deployment's replicas are placed with, read from its environment and
//! project settings in one place.
//!
//! The deploy workflow places replicas with these. A node drain predicts that
//! placement before it moves anything, to decide whether a replica can be
//! replaced elsewhere. Both resolve them here, so the drain can't approve a
//! node pool the redeploy won't use, or refuse one it would.

use std::collections::{BTreeSet, HashMap};

use temps_entities::deployment_config::DeploymentConfig;
use temps_entities::deployment_containers;

use super::workflow_execution_service::resolve_placement_constraints;

/// A deployment's placement settings: where its replicas may go, whether they
/// spread across nodes, and how many there are.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlacementSettings {
    /// The environment's target nodes, else the project's.
    pub(crate) target_nodes: Option<Vec<i32>>,
    /// The environment's target labels, else the project's.
    pub(crate) target_labels: Option<serde_json::Value>,
    /// The environment's setting when it has settings, else the project's,
    /// else on: replicas spread by default.
    pub(crate) anti_affinity: bool,
    /// The environment's replica count when it has settings, else the
    /// project's. `None` when neither has settings.
    pub(crate) replicas: Option<i32>,
}

impl PlacementSettings {
    pub(crate) fn resolve(
        environment: Option<&DeploymentConfig>,
        project: Option<&DeploymentConfig>,
    ) -> Self {
        let (target_nodes, target_labels) = resolve_placement_constraints(environment, project);
        let own = environment.or(project);
        Self {
            target_nodes,
            target_labels,
            anti_affinity: own.is_none_or(|config| config.anti_affinity),
            replicas: own.map(|config| config.replicas),
        }
    }
}

/// The nodes a new deployment's replicas keep off under anti-affinity: those
/// running the outgoing deployment's containers, so a rolling update doesn't
/// stack the new replicas onto the old ones. The control plane (no node id)
/// is never excluded. Sorted and without duplicates.
pub(crate) fn outgoing_replica_nodes<'a>(
    containers: impl IntoIterator<Item = &'a deployment_containers::Model>,
) -> Vec<i32> {
    distinct_nodes(containers.into_iter().map(|container| container.node_id))
}

fn distinct_nodes(node_ids: impl IntoIterator<Item = Option<i32>>) -> Vec<i32> {
    node_ids
        .into_iter()
        .flatten()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The platforms a build recorded an image for, from its
/// `image_tags_by_platform` output. Empty for a single-platform control-plane
/// build, which records no per-platform tags: its one image has to be
/// inspected instead. Sorted.
pub(crate) fn recorded_image_platforms(
    image_tags_by_platform: &HashMap<String, String>,
) -> Vec<String> {
    let mut platforms: Vec<String> = image_tags_by_platform.keys().cloned().collect();
    platforms.sort_unstable();
    platforms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_environment_without_settings_takes_the_projects() {
        let project = DeploymentConfig {
            target_nodes: Some(vec![4]),
            target_labels: Some(serde_json::json!({"gpu": "true"})),
            anti_affinity: false,
            replicas: 3,
            ..Default::default()
        };
        assert_eq!(
            PlacementSettings::resolve(None, Some(&project)),
            PlacementSettings {
                target_nodes: Some(vec![4]),
                target_labels: Some(serde_json::json!({"gpu": "true"})),
                anti_affinity: false,
                replicas: Some(3),
            }
        );
    }

    /// The environment's settings win as a whole for anti-affinity and the
    /// replica count; an empty node pool of its own inherits the project's.
    #[test]
    fn an_environments_own_settings_win() {
        let project = DeploymentConfig {
            target_nodes: Some(vec![4]),
            anti_affinity: false,
            replicas: 3,
            ..Default::default()
        };
        let own = DeploymentConfig {
            target_nodes: Some(vec![]),
            replicas: 2,
            ..Default::default()
        };
        let settings = PlacementSettings::resolve(Some(&own), Some(&project));
        assert_eq!(settings.target_nodes, Some(vec![4]));
        assert!(settings.anti_affinity);
        assert_eq!(settings.replicas, Some(2));
    }

    #[test]
    fn no_settings_anywhere_spreads_without_a_pool_or_a_count() {
        assert_eq!(
            PlacementSettings::resolve(None, None),
            PlacementSettings {
                target_nodes: None,
                target_labels: None,
                anti_affinity: true,
                replicas: None,
            }
        );
    }

    #[test]
    fn outgoing_nodes_leave_out_the_control_plane_and_repeats() {
        assert_eq!(
            distinct_nodes([Some(5), None, Some(2), Some(5)]),
            vec![2, 5]
        );
        assert!(outgoing_replica_nodes(&[]).is_empty());
    }

    #[test]
    fn recorded_platforms_are_the_per_platform_tags() {
        let tags = HashMap::from([
            ("linux/arm64".to_string(), "app:1-arm64".to_string()),
            ("linux/amd64".to_string(), "app:1".to_string()),
        ]);
        assert_eq!(
            recorded_image_platforms(&tags),
            vec!["linux/amd64".to_string(), "linux/arm64".to_string()]
        );
        assert!(recorded_image_platforms(&HashMap::new()).is_empty());
    }
}
