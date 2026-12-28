// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Removing the containers of cluster members whose rows are deleted already.
//!
//! No row holds such a member's name any more. A data volume that is left would
//! be mounted by the next member that gets the name, so the volume is recorded,
//! which reserves the name until `pending_removals` has cleared it.

use std::collections::HashMap;

use temps_entities::service_members;
use temps_service_protocol::removal::GONE_CONTAINER_ID;
use tracing::{debug, error, warn};

use super::member_container::RemovedContainer;
use super::node_loss::{LostNode, OrphanedServiceContainer};
use crate::services::cluster_state::is_role_monitor;
use crate::services::{ExternalServiceManager, ServiceDeletion};

impl ExternalServiceManager {
    /// Remove the containers of `members`, all that were in deleted cluster
    /// `service_id`. One on a node in `lost_nodes` is added to `deletion` as left
    /// there. Best effort: what could not be removed, each with the reason.
    pub(super) async fn remove_containers_of_deleted_members(
        &self,
        service_id: i32,
        members: &[service_members::Model],
        lost_nodes: &HashMap<i32, LostNode>,
        deletion: &mut ServiceDeletion,
    ) -> Vec<String> {
        let mut errors = Vec::new();

        for member in members {
            if let Some(node_id) = member.node_id {
                // An offline node's agent would only time out: record
                // the member's container as left on it instead.
                if let Some(lost) = lost_nodes.get(&node_id).cloned() {
                    warn!(
                        service_id,
                        member_id = member.id,
                        node_id,
                        node_name = %lost.node_name,
                        container = %member.container_name,
                        "Node is offline; not removing the cluster member's container, \
                         recording it as orphaned"
                    );
                    deletion.orphaned_containers.push(OrphanedServiceContainer {
                        node_id,
                        node_name: lost.node_name,
                        container_name: member.container_name.clone(),
                        legacy_container_name: None,
                    });
                    continue;
                }
            }
            let removed = self
                .remove_container_of_member(
                    member.node_id,
                    &member.container_name,
                    member.container_id.as_deref(),
                )
                .await;
            if let Ok(removed) = &removed {
                let monitor = is_role_monitor(&member.role);
                self.reserve_name_of_left_volume(
                    member.node_id,
                    &member.container_name,
                    monitor,
                    removed,
                )
                .await;
            }
            match removed {
                Ok(RemovedContainer::Gone { volumes_left: None }) => {}
                Ok(RemovedContainer::Gone {
                    volumes_left: Some(volumes),
                }) => warn!(
                    service_id,
                    node_id = ?member.node_id,
                    "Failed to remove the data volume of '{}': {}", member.container_name, volumes
                ),
                Ok(RemovedContainer::VolumesNotReported) => warn!(
                    service_id,
                    node_id = ?member.node_id,
                    "Removed container '{}', but its node's agent is too old to report \
                     whether a data volume was left; update the agent",
                    member.container_name
                ),
                // There is nothing local to clean up here: that's
                // expected (control-plane profile), not a failure.
                Ok(RemovedContainer::NoLocalDaemon) => debug!(
                    container_name = %member.container_name,
                    "No local Docker daemon in this process; skipping local cleanup for member"
                ),
                Err(e) => {
                    let msg = match member.node_id {
                        Some(node_id) => format!(
                            "Failed to remove remote container '{}' on node {}: {}",
                            member.container_name, node_id, e
                        ),
                        None => format!(
                            "Failed to remove local container '{}': {}",
                            member.container_name, e
                        ),
                    };
                    error!("{}", msg);
                    errors.push(msg);
                }
            }
        }
        errors
    }

    /// Record the data volume that removing container `container_name` of a
    /// deleted member on worker `node_id` left, or may have left.
    ///
    /// An agent too old to say is taken at its word for a `monitor`, whose name
    /// is fixed: reserving it would refuse a new cluster of the same name on that
    /// worker until the agent is updated. Nothing is recorded for this host.
    pub(super) async fn reserve_name_of_left_volume(
        &self,
        node_id: Option<i32>,
        container_name: &str,
        monitor: bool,
        removed: &RemovedContainer,
    ) {
        let may_be_left = match removed {
            RemovedContainer::Gone { volumes_left } => volumes_left.is_some(),
            RemovedContainer::VolumesNotReported => !monitor,
            RemovedContainer::NoLocalDaemon => false,
        };
        if !may_be_left {
            return;
        }
        let recorded = Self::record_left_container(
            self.db.as_ref(),
            node_id,
            container_name,
            Some(GONE_CONTAINER_ID),
            None,
        )
        .await;
        if let Err(error) = recorded {
            error!(
                ?node_id,
                container = container_name,
                %error,
                "Failed to record the data volume that a deleted cluster member may have left: a \
                 new member of that name on this node would mount it"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use crate::services::test_worker::{TestWorker, NO_ROUTE};
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Arc;
    use temps_entities::orphaned_service_containers;

    type Answer = (&'static str, &'static str);

    /// A worker's answers to the removal by ID and to the one by name.
    const REMOVED: [Answer; 2] = [
        (
            "200 OK",
            r#"{"success":true,"data":{"outcome":"removed"},"error":null}"#,
        ),
        NO_ROUTE,
    ];
    const VOLUME_LEFT: [Answer; 2] = [
        (
            "200 OK",
            r#"{"success":true,"data":{"outcome":"removed","volumes_left":"in use"},"error":null}"#,
        ),
        NO_ROUTE,
    ];
    const OLDER_AGENT: [Answer; 2] = [
        NO_ROUTE,
        (
            "200 OK",
            r#"{"success":true,"data":"removed","error":null}"#,
        ),
    ];
    const BROKEN: [Answer; 2] = [
        (
            "500 Internal Server Error",
            r#"{"success":false,"data":null,"error":"the daemon is restarting"}"#,
        ),
        NO_ROUTE,
    ];

    /// Remove the monitor and data member 1 of deleted cluster 7 from worker 3, which
    /// gives `answers`: what could not be removed, and what was written.
    async fn remove(answers: [Answer; 2]) -> (Vec<String>, Vec<String>) {
        let worker =
            TestWorker::answering(move |path| answers[usize::from(!path.contains("/containers/"))])
                .await;
        let member = |ordinal: i32, role: &str, name: &str| {
            let mut member = service_member_model(100 + ordinal, ordinal, role);
            member.service_id = 7;
            member.node_id = Some(3);
            member.container_name = name.to_string();
            member.container_id = Some(format!("0{ordinal}d0"));
            member
        };
        let members = [
            member(0, "monitor", "postgres-orders-monitor"),
            member(1, "replica", "postgres-orders-1"),
        ];
        let recorded = orphaned_service_containers::Model {
            id: 5,
            node_id: 3,
            container_name: "postgres-orders-1".to_string(),
            container_id: None,
            service_id: None,
            attempts: 0,
            last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let mut mock = MockDatabase::new(DatabaseBackend::Postgres);
        for data_member in [false, true] {
            mock = mock
                .append_query_results([vec![worker.node.clone()]])
                .append_query_results([vec![worker.settings.clone()]]);
            // The answer to a record, where one is expected.
            if answers == VOLUME_LEFT || (answers == OLDER_AGENT && data_member) {
                mock = mock.append_query_results([vec![recorded.clone()]]);
            }
        }
        let db = Arc::new(mock.into_connection());
        let manager = mock_service_manager_with_db(db.clone());
        let errors = manager
            .remove_containers_of_deleted_members(
                7,
                &members,
                &HashMap::new(),
                &mut ServiceDeletion::default(),
            )
            .await;
        drop(manager);
        let written = Arc::try_unwrap(db)
            .expect("database released")
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(ToString::to_string)
            .filter(|sql| !sql.starts_with("SELECT"))
            .collect();
        (errors, written)
    }

    /// No row holds a deleted member's name. A volume that is left on its worker is
    /// recorded, for no service, as one whose container is gone: the name is not
    /// given to a new member before the volume is cleared. An older agent, which
    /// cannot say, reserves a data member's name and not the monitor's fixed one.
    #[tokio::test]
    async fn a_deleted_clusters_left_volume_reserves_its_name() {
        for (answers, names) in [
            (REMOVED, &[][..]),
            (
                VOLUME_LEFT,
                &["'postgres-orders-monitor'", "'postgres-orders-1'"][..],
            ),
            (OLDER_AGENT, &["'postgres-orders-1'"][..]),
        ] {
            let (errors, written) = remove(answers).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(written.len(), names.len(), "{written:?}");
            for (sql, name) in written.iter().zip(names) {
                assert!(
                    sql.starts_with(r#"INSERT INTO "orphaned_service_containers""#),
                    "{sql}"
                );
                let values = sql.split_once("VALUES").expect("values").1;
                assert!(values.contains(name), "{sql}");
                assert!(values.contains(GONE_CONTAINER_ID), "{sql}");
                assert!(values.contains("NULL"), "for no service: {sql}");
            }
        }
    }

    /// A container that could not be removed is reported, as before, for every
    /// member.
    #[tokio::test]
    async fn a_deleted_clusters_container_that_stays_is_reported() {
        let (errors, written) = remove(BROKEN).await;
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[1].contains("postgres-orders-1"), "{errors:?}");
        assert!(errors[1].contains("the daemon is restarting"), "{errors:?}");
        assert!(written.is_empty(), "{written:?}");
    }
}
