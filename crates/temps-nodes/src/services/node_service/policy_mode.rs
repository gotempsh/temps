// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether a worker enforces network policy, for the features that must
//! step aside where it does (the PostgreSQL HA primary endpoint forwards
//! from the host, which an app's policy does not see).

use super::*;
use temps_entities::node_network_policy_modes;

/// `nodes.network_policy_mode` of a node whose packet filter applies the
/// policy (`NodeMode::Enforce` in `temps-workload-netpol`).
const ENFORCE: &str = "enforce";

impl NodeService {
    /// Whether worker `node_id` enforces network policy now.
    pub async fn enforces_network_policy(&self, node_id: i32) -> Result<bool, NodeError> {
        let node = node_network_policy_modes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(NodeError::NotFoundById { node_id })?;
        Ok(node.network_policy_mode == ENFORCE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn mode(node_id: i32, mode: &str) -> node_network_policy_modes::Model {
        node_network_policy_modes::Model {
            id: node_id,
            name: format!("worker-{node_id}"),
            role: "worker".to_string(),
            status: "active".to_string(),
            network_policy_mode: mode.to_string(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn service(rows: Vec<node_network_policy_modes::Model>) -> NodeService {
        NodeService::new(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([rows])
                .into_connection(),
        ))
    }

    #[tokio::test]
    async fn only_the_enforce_mode_enforces() {
        assert!(service(vec![mode(3, "enforce")])
            .enforces_network_policy(3)
            .await
            .unwrap());
        for other in ["legacy", "off", "shadow"] {
            assert!(!service(vec![mode(3, other)])
                .enforces_network_policy(3)
                .await
                .unwrap());
        }
    }

    #[tokio::test]
    async fn an_unknown_node_is_not_found_with_its_id() {
        assert!(matches!(
            service(Vec::new()).enforces_network_policy(42).await,
            Err(NodeError::NotFoundById { node_id: 42 })
        ));
    }
}
