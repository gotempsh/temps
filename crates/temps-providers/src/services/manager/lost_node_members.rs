// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Retiring the cluster members of a node removed as gone for good (F-node-8).
//!
//! Removing a node is refused while a managed service or a cluster member
//! still holds it: deleting the node row would re-home them onto the control
//! plane, where none of their containers or data exist. For a reachable node
//! that is right: move them first. A host that is gone for good cannot move
//! anything, so its forced removal retires its data members instead: each is
//! dropped from its cluster's pg_auto_failover monitor, then its row and DNS
//! record are deleted. The remaining members keep electing a primary, and the operator adds a member
//! on another node to restore the redundancy.
//!
//! A monitor that does not confirm the drop does not stop the retirement:
//! the host is gone and the operator asked for it. The removal reports it,
//! with the command that finishes the job. A cluster's monitor that ran on
//! the node is not retired: the cluster cannot run without it.

use std::collections::HashMap;
use std::time::Duration;

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use temps_entities::{external_services, service_members};
use tracing::{info, warn};

use crate::services::cluster_state::is_role_monitor;
use crate::services::{ExternalServiceError, ExternalServiceManager};

/// Longest one monitor drop may take. A drop waits on the monitor, which may
/// itself be unreachable, and a plain drop of a member that never answers
/// again can wait for it; the removal must still finish.
const MONITOR_DROP_TIMEOUT: Duration = Duration::from_secs(20);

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

impl ExternalServiceManager {
    /// Retire every data member on `node_id`, a node being removed as gone
    /// for good: drop each from its cluster's monitor (bounded by
    /// [`MONITOR_DROP_TIMEOUT`]), then delete its row and DNS record. Two
    /// queries to read them; a member whose row cannot be deleted fails the
    /// call, so the node is not removed while it still holds the member.
    pub async fn retire_members_on_lost_node(
        &self,
        node_id: i32,
    ) -> Result<Vec<RetiredClusterMember>, ExternalServiceError> {
        let members: Vec<service_members::Model> = service_members::Entity::find()
            .filter(service_members::Column::NodeId.eq(node_id))
            .order_by_asc(service_members::Column::Id)
            .all(self.db.as_ref())
            .await?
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
            .await?
            .into_iter()
            .map(|service| (service.id, service.name))
            .collect();

        let mut retired = Vec::with_capacity(members.len());
        for member in members {
            let monitor_drop_error = self.drop_lost_member_from_monitor(&member).await.err();
            service_members::Entity::delete_by_id(member.id)
                .exec(self.db.as_ref())
                .await?;
            if let Err(error) = self
                .dns_registry
                .delete_by_owner(
                    temps_dns::InternalOwnerKind::ServiceMember,
                    i64::from(member.id),
                )
                .await
            {
                warn!(
                    service_id = member.service_id,
                    member_id = member.id,
                    %error,
                    "Could not drop the DNS records of a cluster member retired with its node"
                );
            }
            match &monitor_drop_error {
                None => info!(
                    service_id = member.service_id,
                    member_id = member.id,
                    node_id,
                    member = %member.container_name,
                    "Retired a cluster member with its removed node"
                ),
                Some(error) => warn!(
                    service_id = member.service_id,
                    member_id = member.id,
                    node_id,
                    member = %member.container_name,
                    %error,
                    "Retired a cluster member with its removed node, but its monitor did not \
                     confirm the drop; run `pg_autoctl drop node --force` on the monitor"
                ),
            }
            self.warn_linked_apps_holding_member_addresses(
                member.service_id,
                "member retired with its removed node",
            )
            .await;
            retired.push(RetiredClusterMember {
                service_name: service_names
                    .get(&member.service_id)
                    .cloned()
                    .unwrap_or_else(|| format!("service {}", member.service_id)),
                service_id: member.service_id,
                member_id: member.id,
                container_name: member.container_name,
                monitor_drop_error,
            });
        }
        Ok(retired)
    }

    /// Drop `member` from its cluster's monitor under its container name,
    /// then under the `node-<ordinal>` name older clusters registered it
    /// with. Each attempt is bounded by [`MONITOR_DROP_TIMEOUT`]; the error
    /// says why neither worked.
    async fn drop_lost_member_from_monitor(
        &self,
        member: &service_members::Model,
    ) -> Result<(), String> {
        let names = [
            member.container_name.clone(),
            format!("node-{}", member.ordinal),
        ];
        let mut last_error = String::new();
        for name in names {
            match tokio::time::timeout(
                MONITOR_DROP_TIMEOUT,
                self.drop_node_from_monitor(member.service_id, &name),
            )
            .await
            {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(error)) => last_error = error.to_string(),
                Err(_) => {
                    last_error = format!(
                        "the monitor did not answer within {}s",
                        MONITOR_DROP_TIMEOUT.as_secs()
                    )
                }
            }
        }
        Err(last_error)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bollard::Docker;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use temps_core::EncryptionService;

    use super::*;
    use crate::services::test_support::{encrypted_service_model, service_member_model};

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

    /// F-node-8: the data member on the removed node is retired (its row
    /// deleted) even though its cluster's monitor could not drop it, and the
    /// monitor's answer is reported. The monitor member is left alone.
    #[tokio::test]
    async fn a_lost_node_s_data_member_is_retired_and_its_monitor_answer_reported() {
        let mut replica = service_member_model(8, 3, "replica");
        replica.service_id = 7;
        replica.node_id = Some(4);
        let mut monitor = service_member_model(9, 0, "monitor");
        monitor.service_id = 11;
        monitor.node_id = Some(4);
        let mut service = encrypted_service_model(7, serde_json::json!({}));
        service.name = "orders".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                // Members on the node.
                .append_query_results([vec![replica.clone(), monitor]])
                // Their services.
                .append_query_results([vec![service]])
                // The cluster's members, read by each drop attempt: no
                // monitor among them, so neither drop can run.
                .append_query_results([vec![replica.clone()]])
                .append_query_results([vec![replica]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let Some(manager) = manager(db.clone()) else {
            return;
        };

        let retired = manager
            .retire_members_on_lost_node(4)
            .await
            .expect("retired");
        drop(manager);

        let [member] = retired.as_slice() else {
            panic!("one data member: {retired:?}");
        };
        assert_eq!(
            (
                member.service_id,
                member.member_id,
                member.service_name.as_str()
            ),
            (7, 8, "orders")
        );
        let error = member.monitor_drop_error.as_deref().unwrap_or_default();
        assert!(error.contains("no monitor member"), "{error}");

        let log = Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log();
        let statements: Vec<String> = log
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| s.sql.clone())
            .collect();
        let deletes: Vec<&String> = statements
            .iter()
            .filter(|sql| sql.starts_with("DELETE FROM \"service_members\""))
            .collect();
        assert_eq!(deletes.len(), 1, "{statements:#?}");
    }

    #[tokio::test]
    async fn a_node_without_data_members_retires_nothing() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<service_members::Model>::new()])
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
        let log = Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "only the member lookup runs: {log:?}");
    }

    #[tokio::test]
    async fn a_member_lookup_failure_is_returned() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())])
                .into_connection(),
        );
        let Some(manager) = manager(db) else {
            return;
        };

        let error = manager
            .retire_members_on_lost_node(4)
            .await
            .expect_err("fails");

        assert!(error.to_string().contains("connection reset"), "{error}");
    }
}
