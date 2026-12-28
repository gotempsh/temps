// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Retiring the cluster members of a node removed as gone for good (F-node-8).
//!
//! Removing a node is refused while a managed service or a cluster member
//! still holds it: deleting the node row would re-home them onto the control
//! plane, where none of their containers or data exist. For a reachable node
//! that is right: move them first. A host that is gone for good cannot move
//! anything, so its forced removal retires its data members instead.
//!
//! Each member goes through the one member-removal path,
//! [`ExternalServiceManager::remove_cluster_member`], so it gets that path's
//! safety rules (never the confirmed primary, the quorum check under the
//! cluster's lock), its time-bounded forced monitor drop, and its record of
//! the container left on the lost host. On top of that, the node must still
//! be lost by a read taken right before each member's removal is admitted: a
//! worker that comes back while an earlier member is retired, or while the
//! removal cleaned up containers, keeps its members, and the removal stops
//! there. A removal already admitted finishes like any other; the member's
//! node is read again before its container step, so a node back by then has
//! the container removed rather than left running without a member row.
//!
//! A cluster's monitor that ran on the node is not retired: the cluster
//! cannot run without it.

use std::collections::HashMap;

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use temps_core::problemdetails::Problem;
use temps_entities::{external_services, service_members};
use temps_providers_core::service_errors::service_operation_refused;
use tracing::{info, warn};

use crate::services::cluster_state::is_role_monitor;
use crate::services::{ExternalServiceError, ExternalServiceManager};

/// A data member retired with its removed node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredClusterMember {
    pub service_id: i32,
    pub service_name: String,
    pub member_id: i32,
    pub container_name: String,
    /// Why the cluster's monitor did not confirm it dropped the member, if
    /// it did not.
    pub monitor_drop_error: Option<String>,
}

/// Retiring a lost node's members stopped at one member. The members in
/// `retired` were retired before it and stay retired; the rest, this one
/// included, were not touched.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct LostMemberRetirementStopped {
    pub retired: Vec<RetiredClusterMember>,
    pub error: ExternalServiceError,
}

impl LostMemberRetirementStopped {
    /// Whether a safety rule kept the member (its node came back, it is the
    /// confirmed primary, the cluster would lose quorum, its monitor has not
    /// confirmed it is dropped, or it is busy) or the monitor's node refused the
    /// step (see [`Self::refusal`]), rather than something failing.
    pub fn member_kept(&self) -> bool {
        self.error.refused_service_operation()
            || matches!(
                self.error,
                ExternalServiceError::DataSafetyRefusal { .. }
                    | ExternalServiceError::ParameterValidationFailed { .. }
                    | ExternalServiceError::ClusterMemberProvisioning { .. }
                    | ExternalServiceError::ClusterNotSettled { .. }
                    | ExternalServiceError::ClusterBusy { .. }
                    | ExternalServiceError::LockTimeout { .. }
                    | ExternalServiceError::ClusterMemberRemovalNeedsMonitor { .. }
                    | ExternalServiceError::ClusterMemberRemovalUnconfirmed { .. }
                    | ExternalServiceError::ClusterMemberRemovalIncomplete { .. }
            )
    }

    /// The answer when the node that runs the cluster's monitor refused to drop
    /// the member, by its host policy or because its agent is too old: the same
    /// as for any other request it stops, so the operator is told which node to
    /// see to. `None` for any other reason.
    pub fn refusal(&self) -> Option<Problem> {
        service_operation_refused(&self.error)
    }
}

impl ExternalServiceManager {
    /// Retire every data member on `node_id`, a node being removed as gone
    /// for good, one at a time through the member-removal path, each only
    /// while the node is still lost (see the module docs). Stops at the
    /// first member it cannot retire, returning those already retired with
    /// the reason.
    pub async fn retire_members_on_lost_node(
        &self,
        node_id: i32,
    ) -> Result<Vec<RetiredClusterMember>, LostMemberRetirementStopped> {
        let stopped = |retired: Vec<RetiredClusterMember>, error: ExternalServiceError| {
            LostMemberRetirementStopped { retired, error }
        };
        let members: Vec<service_members::Model> = service_members::Entity::find()
            .filter(service_members::Column::NodeId.eq(node_id))
            .order_by_asc(service_members::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(|error| stopped(Vec::new(), error.into()))?
            .into_iter()
            .filter(|member| !is_role_monitor(&member.role))
            .collect();
        if members.is_empty() {
            return Ok(Vec::new());
        }
        let service_names: HashMap<i32, String> = external_services::Entity::find()
            .filter(
                external_services::Column::Id.is_in(members.iter().map(|member| member.service_id)),
            )
            .all(self.db.as_ref())
            .await
            .map_err(|error| stopped(Vec::new(), error.into()))?
            .into_iter()
            .map(|service| (service.id, service.name))
            .collect();

        let mut retired = Vec::with_capacity(members.len());
        for member in members {
            let removal = match self
                .remove_cluster_member_scoped(member.service_id, member.id, Some(node_id))
                .await
            {
                Ok(removal) => removal,
                Err(error) => {
                    warn!(
                        service_id = member.service_id,
                        member_id = member.id,
                        node_id,
                        member = %member.container_name,
                        %error,
                        "Stopped retiring the cluster members of a node being removed"
                    );
                    return Err(stopped(retired, error));
                }
            };
            info!(
                service_id = member.service_id,
                member_id = member.id,
                node_id,
                member = %member.container_name,
                monitor_dropped = removal.monitor_drop_error.is_none(),
                "Retired a cluster member with its removed node"
            );
            retired.push(RetiredClusterMember {
                service_name: service_names
                    .get(&member.service_id)
                    .cloned()
                    .unwrap_or_else(|| format!("service {}", member.service_id)),
                service_id: member.service_id,
                member_id: member.id,
                container_name: member.container_name,
                monitor_drop_error: removal.monitor_drop_error,
            });
        }
        Ok(retired)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bollard::Docker;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::EncryptionService;

    use super::*;
    use crate::services::test_support::{
        encrypted_service_model, nodes_test_model, service_member_model,
    };

    fn manager(db: Arc<sea_orm::DatabaseConnection>) -> Option<ExternalServiceManager> {
        let Ok(docker) = Docker::connect_with_local_defaults() else {
            println!("Docker client configuration unavailable, skipping");
            return None;
        };
        Some(ExternalServiceManager::new(
            db.clone(),
            Arc::new(EncryptionService::new_from_password(
                "lost-node-members-test",
            )),
            Arc::new(docker),
            Arc::new(temps_dns::DnsRegistry::new(db)),
        ))
    }

    fn statements(db: Arc<sea_orm::DatabaseConnection>) -> Vec<String> {
        Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| s.sql.clone())
            .collect()
    }

    /// A worker that heartbeats again while its forced removal is under
    /// way keeps its members: the node is read again right before each
    /// member's removal is admitted, and found back.
    #[tokio::test]
    async fn a_node_that_came_back_keeps_its_members() {
        let mut replica = service_member_model(8, 3, "replica");
        replica.node_id = Some(4);
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.name = "orders".to_string();
        service.topology = "cluster".to_string();
        let mut node = nodes_test_model(4);
        node.status = "active".to_string();
        node.last_heartbeat = Some(chrono::Utc::now());
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Members on the node, and their services.
                .append_query_results([vec![replica.clone()]])
                .append_query_results([vec![service.clone()]])
                // The member removal: the service, the member, the
                // cluster's members for its health (no monitor) and for
                // their standings, the members' nodes for which failed
                // over, and the member's own node, read right before the
                // removal is admitted, which reports again.
                .append_query_results([vec![service]])
                .append_query_results([vec![replica.clone()]])
                .append_query_results([vec![replica.clone()]])
                .append_query_results([vec![replica]])
                .append_query_results([vec![node.clone()]])
                .append_query_results([vec![node]])
                .into_connection(),
        );
        let Some(manager) = manager(db.clone()) else {
            return;
        };

        let stopped = manager
            .retire_members_on_lost_node(4)
            .await
            .expect_err("kept");
        drop(manager);

        assert!(stopped.retired.is_empty());
        assert!(stopped.member_kept(), "{:?}", stopped.error);
        let message = stopped.to_string();
        assert!(message.contains("'orders'"), "{message}");
        assert!(message.contains("node 4 is reachable again"), "{message}");
        let writes: Vec<String> = statements(db)
            .into_iter()
            .filter(|sql| !sql.starts_with("SELECT"))
            .collect();
        assert!(writes.is_empty(), "nothing is written: {writes:#?}");
    }

    /// The node that runs the cluster's monitor refused the drop: the member was
    /// kept, nothing failed, and the answer names that node. So was one whose
    /// drop the monitor has not confirmed, with no refusal to pass on.
    #[test]
    fn a_refused_drop_keeps_the_member_and_names_the_node() {
        let stopped = |error| LostMemberRetirementStopped {
            retired: Vec::new(),
            error,
        };
        let outdated = stopped(ExternalServiceError::ServiceOperationUnsupported {
            node: "worker-b".to_string(),
            operation: "drop_cluster_node",
        });
        assert!(outdated.member_kept());
        let problem = outdated.refusal().expect("a refusal");
        assert_eq!(problem.status_code, axum::http::StatusCode::CONFLICT);
        assert_eq!(problem.body["error_code"], "NODE_AGENT_UPDATE_REQUIRED");
        assert_eq!(problem.body["node"], "worker-b");

        let denied = stopped(ExternalServiceError::HostPolicyDenied {
            source: temps_host_policy::HostPolicyDenied {
                capability: temps_host_policy::HostCapability::ContainerExec,
                node: "worker-b".to_string(),
            },
        });
        assert!(denied.member_kept());
        assert_eq!(
            denied.refusal().map(|problem| problem.status_code),
            Some(axum::http::StatusCode::FORBIDDEN)
        );

        let unconfirmed = stopped(ExternalServiceError::ClusterMemberRemovalIncomplete {
            service_id: 7,
            member_id: 8,
            container_name: "orders-node-2".to_string(),
            reason: "the failover monitor has not confirmed that it dropped the member".to_string(),
        });
        assert!(unconfirmed.member_kept() && unconfirmed.refusal().is_none());
    }

    #[tokio::test]
    async fn a_node_without_data_members_retires_nothing() {
        let monitor = {
            let mut monitor = service_member_model(9, 0, "monitor");
            monitor.node_id = Some(4);
            monitor
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![monitor]])
                .into_connection(),
        );
        let Some(manager) = manager(db.clone()) else {
            return;
        };

        let retired = manager
            .retire_members_on_lost_node(4)
            .await
            .expect("nothing to retire");
        drop(manager);

        assert!(retired.is_empty());
        assert_eq!(statements(db).len(), 1, "only the member lookup runs");
    }

    #[tokio::test]
    async fn a_member_lookup_failure_is_a_failure_not_a_kept_member() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let Some(manager) = manager(db) else {
            return;
        };

        let stopped = manager
            .retire_members_on_lost_node(4)
            .await
            .expect_err("fails");

        assert!(!stopped.member_kept());
        assert!(
            stopped.to_string().contains("connection reset"),
            "{stopped}"
        );
    }
}
