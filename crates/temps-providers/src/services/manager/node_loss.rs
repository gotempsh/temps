// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Managed services on a node that stopped sending heartbeats.
//!
//! A worker can disappear without warning (its host deleted, its network
//! cut). The node health check marks it `offline` and, past the failover
//! grace period, fails its deployments over. Without this module its managed
//! services stayed `running` in Temps: no alarm, every deploy of a linked
//! project waited for the dead agent to time out, and deleting the service
//! answered 500 after trying to reach that agent.
//!
//! Here a lost node's standalone services become `unavailable` and its
//! cluster members `unreachable` (both restored to `running` once the node
//! sends heartbeats again), deploys fail at once with the service and node
//! named, and deletion skips the agent and reports what was left on the host.

use crate::services::*;
use chrono::Utc;
use sea_orm::{sea_query::Expr, ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder};
use std::collections::HashMap;
use temps_entities::{external_services, nodes, project_services, service_members};
use tracing::{info, warn};

/// `external_services.status` of a service whose node is offline: it may
/// still exist on that host, but nothing can reach it.
pub const SERVICE_STATUS_UNAVAILABLE: &str = "unavailable";

/// `service_members.status` of a cluster member whose node is offline.
pub const MEMBER_STATUS_UNREACHABLE: &str = "unreachable";

/// Lifecycle statuses of a service that is meant to be serving. A stopped,
/// failed or still-provisioning service keeps its status when its node is
/// lost: it was not serving anyway, and its own flow settles it.
const SERVING_SERVICE_STATUSES: [&str; 3] = ["running", "starting", "restarting"];

/// `nodes.status` of a node with no recent heartbeat.
const NODE_STATUS_OFFLINE: &str = "offline";

/// A managed service affected by a lost (or recovered) node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceOnLostNode {
    pub service_id: i32,
    pub service_name: String,
    pub service_type: String,
    /// The cluster member's container on the node; `None` for a standalone
    /// service, which is entirely on it.
    pub member_container: Option<String>,
    /// The project the service's health alarms are scoped to: its first
    /// linked project (lowest id), `None` when it is linked to none.
    pub project_id: Option<i32>,
}

/// A node a service, or a member, runs on that is offline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostNode {
    pub node_id: i32,
    pub node_name: String,
}

/// A container Temps could not remove because the node it is on is offline.
/// If that host still exists, the container (and its volume) are still
/// there; remove them by hand with `docker rm -f`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanedServiceContainer {
    pub node_id: i32,
    pub node_name: String,
    pub container_name: String,
}

impl std::fmt::Display for OrphanedServiceContainer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' on node '{}' (id {})",
            self.container_name, self.node_name, self.node_id
        )
    }
}

/// What deleting a service left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceDeletion {
    /// Containers on offline nodes that were not removed (the service and
    /// its records are gone either way).
    pub orphaned_containers: Vec<OrphanedServiceContainer>,
}

/// What removing a cluster member left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterMemberRemoval {
    /// The member's container, when its node was offline and it could not
    /// be removed.
    pub orphaned_container: Option<OrphanedServiceContainer>,
}

/// `node` is lost when it reports no heartbeat; `None` while it does.
pub(super) fn lost_node_of(node: &nodes::Model) -> Option<LostNode> {
    (node.status == NODE_STATUS_OFFLINE).then(|| LostNode {
        node_id: node.id,
        node_name: node.name.clone(),
    })
}

/// The error a deploy (or anything else that needs the service's data) gets
/// for a service on a lost node.
pub(super) fn service_node_lost(
    service: &external_services::Model,
    node: &LostNode,
) -> ExternalServiceError {
    ExternalServiceError::ServiceNodeLost {
        service_id: service.id,
        service_name: service.name.clone(),
        node_id: node.node_id,
        node_name: node.node_name.clone(),
    }
}

impl ExternalServiceManager {
    /// The node `node_id`, when it is offline. A node row that no longer
    /// exists counts as lost too: nothing can be sent to it.
    pub(super) async fn lost_node(
        &self,
        node_id: i32,
    ) -> Result<Option<LostNode>, ExternalServiceError> {
        Ok(
            match nodes::Entity::find_by_id(node_id)
                .one(self.db.as_ref())
                .await?
            {
                Some(node) => lost_node_of(&node),
                None => Some(LostNode {
                    node_id,
                    node_name: format!("node-{node_id}"),
                }),
            },
        )
    }

    /// Refuse to use a standalone service whose node is offline, naming the
    /// service and node, instead of waiting for its agent to time out.
    pub(super) async fn ensure_service_node_reachable(
        &self,
        service: &external_services::Model,
    ) -> Result<(), ExternalServiceError> {
        let Some(node_id) = service.node_id else {
            return Ok(());
        };
        match self.lost_node(node_id).await? {
            Some(node) => Err(service_node_lost(service, &node)),
            None => Ok(()),
        }
    }

    /// Record that `node_id` is lost for the managed services on it: its
    /// serving standalone services become `unavailable`, its running
    /// cluster members `unreachable`. Called when the node is failed over.
    ///
    /// Idempotent: only rows still serving change, and only those are
    /// returned, so a repeated failover pass raises no second alarm.
    pub async fn mark_services_on_lost_node(
        &self,
        node_id: i32,
        node_name: &str,
    ) -> Result<Vec<ServiceOnLostNode>, ExternalServiceError> {
        let standalone = external_services::Entity::find()
            .filter(external_services::Column::NodeId.eq(node_id))
            .filter(external_services::Column::Topology.ne("cluster"))
            .filter(external_services::Column::Status.is_in(SERVING_SERVICE_STATUSES))
            .order_by_asc(external_services::Column::Id)
            .all(self.db.as_ref())
            .await?;
        let members = service_members::Entity::find()
            .filter(service_members::Column::NodeId.eq(node_id))
            .filter(service_members::Column::Status.eq("running"))
            .order_by_asc(service_members::Column::Id)
            .all(self.db.as_ref())
            .await?;
        if standalone.is_empty() && members.is_empty() {
            return Ok(Vec::new());
        }

        let now = Utc::now();
        if !standalone.is_empty() {
            let ids: Vec<i32> = standalone.iter().map(|s| s.id).collect();
            external_services::Entity::update_many()
                .col_expr(
                    external_services::Column::Status,
                    Expr::value(SERVICE_STATUS_UNAVAILABLE),
                )
                .col_expr(
                    external_services::Column::ErrorMessage,
                    Expr::value(format!(
                        "Node '{node_name}' (id {node_id}) is offline and was failed over; \
                         this service cannot be reached until the node sends heartbeats again"
                    )),
                )
                .col_expr(external_services::Column::UpdatedAt, Expr::value(now))
                .filter(external_services::Column::Id.is_in(ids))
                .filter(external_services::Column::Status.is_in(SERVING_SERVICE_STATUSES))
                .exec(self.db.as_ref())
                .await?;
        }

        let mut clusters = HashMap::new();
        if !members.is_empty() {
            let ids: Vec<i32> = members.iter().map(|m| m.id).collect();
            service_members::Entity::update_many()
                .col_expr(
                    service_members::Column::Status,
                    Expr::value(MEMBER_STATUS_UNREACHABLE),
                )
                .col_expr(service_members::Column::UpdatedAt, Expr::value(now))
                .filter(service_members::Column::Id.is_in(ids))
                .filter(service_members::Column::Status.eq("running"))
                .exec(self.db.as_ref())
                .await?;
            let service_ids: Vec<i32> = members.iter().map(|m| m.service_id).collect();
            clusters = external_services::Entity::find()
                .filter(external_services::Column::Id.is_in(service_ids))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|s| (s.id, s))
                .collect();
        }

        let mut affected: Vec<ServiceOnLostNode> = standalone
            .iter()
            .map(|s| ServiceOnLostNode {
                service_id: s.id,
                service_name: s.name.clone(),
                service_type: s.service_type.clone(),
                member_container: None,
                project_id: None,
            })
            .collect();
        for member in &members {
            let Some(cluster) = clusters.get(&member.service_id) else {
                continue;
            };
            affected.push(ServiceOnLostNode {
                service_id: cluster.id,
                service_name: cluster.name.clone(),
                service_type: cluster.service_type.clone(),
                member_container: Some(member.container_name.clone()),
                project_id: None,
            });
        }
        self.fill_alarm_projects(&mut affected).await?;

        warn!(
            node_id,
            node_name,
            standalone_services = standalone.len(),
            cluster_members = members.len(),
            "Node lost: marked its standalone services unavailable and its cluster members \
             unreachable"
        );
        Ok(affected)
    }

    /// Put services and members marked lost back to `running` once their
    /// node sends heartbeats again. The health monitor probes them from its
    /// next pass and alarms if they did not come back with the node.
    ///
    /// O(changes): only rows still marked lost are read.
    pub async fn restore_services_on_recovered_nodes(
        &self,
    ) -> Result<Vec<ServiceOnLostNode>, ExternalServiceError> {
        let online_nodes = sea_orm::sea_query::Query::select()
            .column(nodes::Column::Id)
            .from(nodes::Entity)
            .and_where(nodes::Column::Status.ne(NODE_STATUS_OFFLINE))
            .to_owned();
        let services = external_services::Entity::find()
            .filter(external_services::Column::Status.eq(SERVICE_STATUS_UNAVAILABLE))
            .filter(external_services::Column::NodeId.in_subquery(online_nodes.clone()))
            .order_by_asc(external_services::Column::Id)
            .all(self.db.as_ref())
            .await?;
        let members = service_members::Entity::find()
            .filter(service_members::Column::Status.eq(MEMBER_STATUS_UNREACHABLE))
            .filter(service_members::Column::NodeId.in_subquery(online_nodes))
            .order_by_asc(service_members::Column::Id)
            .all(self.db.as_ref())
            .await?;
        if services.is_empty() && members.is_empty() {
            return Ok(Vec::new());
        }

        let now = Utc::now();
        if !services.is_empty() {
            external_services::Entity::update_many()
                .col_expr(external_services::Column::Status, Expr::value("running"))
                .col_expr(
                    external_services::Column::ErrorMessage,
                    Expr::value(Option::<String>::None),
                )
                // The health monitor counted every tick the service was
                // unavailable as a failure, and alarms only when the count
                // reaches its threshold: start over, so a service that did
                // not come back with its node raises a fresh alarm.
                .col_expr(
                    external_services::Column::ConsecutiveHealthFailures,
                    Expr::value(0),
                )
                .col_expr(external_services::Column::UpdatedAt, Expr::value(now))
                .filter(external_services::Column::Id.is_in(services.iter().map(|s| s.id)))
                .filter(external_services::Column::Status.eq(SERVICE_STATUS_UNAVAILABLE))
                .exec(self.db.as_ref())
                .await?;
        }
        if !members.is_empty() {
            service_members::Entity::update_many()
                .col_expr(service_members::Column::Status, Expr::value("running"))
                .col_expr(service_members::Column::UpdatedAt, Expr::value(now))
                .filter(service_members::Column::Id.is_in(members.iter().map(|m| m.id)))
                .filter(service_members::Column::Status.eq(MEMBER_STATUS_UNREACHABLE))
                .exec(self.db.as_ref())
                .await?;
        }

        let mut restored: Vec<ServiceOnLostNode> = services
            .iter()
            .map(|s| ServiceOnLostNode {
                service_id: s.id,
                service_name: s.name.clone(),
                service_type: s.service_type.clone(),
                member_container: None,
                project_id: None,
            })
            .collect();
        restored.extend(members.iter().map(|m| ServiceOnLostNode {
            service_id: m.service_id,
            service_name: String::new(),
            service_type: String::new(),
            member_container: Some(m.container_name.clone()),
            project_id: None,
        }));
        self.fill_alarm_projects(&mut restored).await?;
        info!(
            services = services.len(),
            cluster_members = members.len(),
            "Node back: restored the services and cluster members marked lost to running"
        );
        Ok(restored)
    }

    /// Set each entry's `project_id` to the service's first linked project,
    /// in one query.
    async fn fill_alarm_projects(
        &self,
        services: &mut [ServiceOnLostNode],
    ) -> Result<(), ExternalServiceError> {
        if services.is_empty() {
            return Ok(());
        }
        let ids: Vec<i32> = services.iter().map(|s| s.service_id).collect();
        let links = project_services::Entity::find()
            .filter(Condition::all().add(project_services::Column::ServiceId.is_in(ids)))
            .order_by_asc(project_services::Column::ProjectId)
            .all(self.db.as_ref())
            .await?;
        let mut first: HashMap<i32, i32> = HashMap::new();
        for link in links {
            first.entry(link.service_id).or_insert(link.project_id);
        }
        for service in services.iter_mut() {
            service.project_id = first.get(&service.service_id).copied();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::sync::Arc;

    fn node(id: i32, status: &str) -> nodes::Model {
        let mut node = nodes_test_model(id);
        node.status = status.to_string();
        node
    }

    fn worker_service(id: i32, node_id: i32, status: &str) -> external_services::Model {
        let mut service = encrypted_service_model(id, serde_json::json!({}));
        service.node_id = Some(node_id);
        service.status = status.to_string();
        service
    }

    fn link(service_id: i32, project_id: i32) -> project_services::Model {
        project_services::Model {
            id: project_id * 100 + service_id,
            project_id,
            service_id,
            database_provisioning_mode: "project_environment".to_string(),
            custom_database_name: None,
            env_aliases: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn exec(rows: u64) -> MockExecResult {
        MockExecResult {
            last_insert_id: 0,
            rows_affected: rows,
        }
    }

    #[test]
    fn only_an_offline_node_is_lost() {
        assert_eq!(lost_node_of(&node(4, "active")), None);
        assert_eq!(lost_node_of(&node(4, "draining")), None);
        assert_eq!(
            lost_node_of(&node(4, "offline")),
            Some(LostNode {
                node_id: 4,
                node_name: "worker-4".to_string()
            })
        );
    }

    /// F-node-5: a standalone service on a failed-over node is marked
    /// `unavailable` (and named, with its alarm project), a cluster member
    /// there `unreachable`.
    #[tokio::test]
    async fn failover_marks_standalone_services_unavailable_and_members_unreachable() {
        let standalone = worker_service(11, 4, "running");
        let mut cluster = worker_service(12, 4, "running");
        cluster.topology = "cluster".to_string();
        cluster.node_id = None;
        let mut member = cluster_member(2, "replica", "running");
        member.service_id = 12;
        member.node_id = Some(4);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![standalone]])
                .append_query_results([vec![member]])
                .append_exec_results([exec(1), exec(1)])
                .append_query_results([vec![cluster]])
                .append_query_results([vec![link(11, 3), link(11, 5)]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };

        let affected = manager
            .mark_services_on_lost_node(4, "worker-4")
            .await
            .expect("marking succeeds");

        assert_eq!(affected.len(), 2, "{affected:?}");
        assert_eq!(affected[0].service_id, 11);
        assert_eq!(affected[0].member_container, None);
        assert_eq!(affected[0].project_id, Some(3), "first linked project");
        assert_eq!(affected[1].service_id, 12);
        assert_eq!(
            affected[1].member_container.as_deref(),
            Some("postgres-ha-2")
        );
        assert_eq!(affected[1].project_id, None);

        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log();
        let sql: Vec<String> = log
            .iter()
            .map(|t| {
                t.statements()
                    .iter()
                    .map(|stmt| format!("{} {:?}", stmt.sql, stmt.values))
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .collect();
        assert!(
            sql[2].contains("UPDATE \"external_services\"")
                && sql[2].contains(SERVICE_STATUS_UNAVAILABLE)
                && sql[2].contains("worker-4"),
            "{}",
            sql[2]
        );
        assert!(
            sql[3].contains("UPDATE \"service_members\"")
                && sql[3].contains(MEMBER_STATUS_UNREACHABLE),
            "{}",
            sql[3]
        );
    }

    /// A repeated failover pass finds nothing still serving: no writes and
    /// nothing returned, so no second alarm.
    #[tokio::test]
    async fn a_repeated_failover_pass_changes_nothing() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([Vec::<external_services::Model>::new()])
                .append_query_results([Vec::<service_members::Model>::new()])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let affected = manager
            .mark_services_on_lost_node(4, "worker-4")
            .await
            .expect("marking succeeds");
        assert!(affected.is_empty());
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log();
        assert_eq!(log.len(), 2, "only the two lookups run");
    }

    #[tokio::test]
    async fn a_recovered_node_puts_its_services_and_members_back_to_running() {
        let service = worker_service(11, 4, SERVICE_STATUS_UNAVAILABLE);
        let mut member = cluster_member(2, "replica", MEMBER_STATUS_UNREACHABLE);
        member.node_id = Some(4);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![service]])
                .append_query_results([vec![member]])
                .append_exec_results([exec(1), exec(1)])
                .append_query_results([vec![link(11, 3)]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let restored = manager
            .restore_services_on_recovered_nodes()
            .await
            .expect("restoring succeeds");
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].project_id, Some(3));
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log();
        let sql: Vec<String> = log
            .iter()
            .map(|t| {
                t.statements()
                    .iter()
                    .map(|stmt| format!("{} {:?}", stmt.sql, stmt.values))
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .collect();
        assert!(
            sql[0].contains("\"status\" <>") && sql[0].contains("offline"),
            "only services on nodes back online: {}",
            sql[0]
        );
        assert!(
            sql[2].contains("UPDATE \"external_services\"") && sql[2].contains("running"),
            "{}",
            sql[2]
        );
        assert!(
            sql[3].contains("UPDATE \"service_members\"") && sql[3].contains("running"),
            "{}",
            sql[3]
        );
    }

    /// F-node-5: a deploy that needs a service on a lost node fails at once,
    /// naming the service, the node and what to do, without calling its
    /// agent.
    #[tokio::test]
    async fn a_service_on_an_offline_node_is_refused_with_an_actionable_error() {
        let service = worker_service(11, 4, SERVICE_STATUS_UNAVAILABLE);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![node(4, "offline")]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let error = manager
            .ensure_service_node_reachable(&service)
            .await
            .expect_err("an offline node is refused");
        assert!(
            matches!(
                &error,
                ExternalServiceError::ServiceNodeLost {
                    service_id: 11,
                    node_id: 4,
                    ..
                }
            ),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("worker-4"), "{message}");
        assert!(message.contains(&service.name), "{message}");
        assert!(message.contains("unlink the service"), "{message}");
    }

    #[tokio::test]
    async fn a_service_on_an_active_node_is_used() {
        let service = worker_service(11, 4, "running");
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![node(4, "active")]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        manager
            .ensure_service_node_reachable(&service)
            .await
            .expect("an active node is used");
    }

    #[cfg(feature = "docker-tests")]
    async fn insert_node(
        db: &sea_orm::DatabaseConnection,
        name: &str,
        status: &str,
    ) -> nodes::Model {
        use sea_orm::{ActiveModelTrait, Set};
        nodes::ActiveModel {
            name: Set(name.to_string()),
            token_hash: Set("unused".to_string()),
            address: Set("https://10.100.0.9:3100".to_string()),
            private_address: Set("10.100.0.9".to_string()),
            role: Set("worker".to_string()),
            status: Set(status.to_string()),
            labels: Set(serde_json::json!({})),
            capacity: Set(serde_json::json!({})),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert node")
    }

    #[cfg(feature = "docker-tests")]
    async fn insert_worker_service(
        manager: &ExternalServiceManager,
        db: &sea_orm::DatabaseConnection,
        name: &str,
        node_id: i32,
        topology: &str,
    ) -> external_services::Model {
        use sea_orm::{ActiveModelTrait, Set};
        let parameters = serde_json::json!({
            "host": "localhost",
            "port": "45432",
            "database": "app",
            "username": "app",
            "password": "lost-node-test-password",
            "docker_image": "postgres:17-alpine",
            "container_name": format!("{name}-container"),
        });
        external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set(topology.to_string()),
            node_id: Set((topology != "cluster").then_some(node_id)),
            config: Set(Some(
                manager
                    .encryption_service
                    .encrypt_string(&parameters.to_string())
                    .expect("encrypt parameters"),
            )),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert service")
    }

    /// F-node-5 against a real database: the service on the deleted node is
    /// deleted at once (no agent call), and the container left on that host
    /// is reported as orphaned. Before, this answered 500 after ~30s.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn deleting_a_service_on_a_lost_node_succeeds_and_reports_the_orphan() {
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node = insert_node(db.as_ref(), "lost-worker", "offline").await;
        let service =
            insert_worker_service(&manager, db.as_ref(), "orders-db", node.id, "standalone").await;

        let started = std::time::Instant::now();
        let deletion = manager
            .delete_service(service.id)
            .await
            .expect("deleting a service on a lost node succeeds");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "no agent call is waited for: {:?}",
            started.elapsed()
        );
        assert_eq!(
            deletion.orphaned_containers,
            vec![OrphanedServiceContainer {
                node_id: node.id,
                node_name: "lost-worker".to_string(),
                container_name: "orders-db-container".to_string(),
            }]
        );
        let row = external_services::Entity::find_by_id(service.id)
            .one(db.as_ref())
            .await
            .expect("query");
        assert!(row.is_none(), "the service is gone");
    }

    /// The marking and restoring SQL against a real database, end to end:
    /// failover marks, a deploy is refused naming the node, the node's
    /// heartbeat restores.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_lost_node_marks_its_services_and_a_recovered_one_restores_them() {
        use sea_orm::{ActiveModelTrait, Set};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node = insert_node(db.as_ref(), "lost-worker", "offline").await;
        let standalone =
            insert_worker_service(&manager, db.as_ref(), "orders-db", node.id, "standalone").await;
        let cluster =
            insert_worker_service(&manager, db.as_ref(), "orders-ha", node.id, "cluster").await;
        let member = service_members::ActiveModel {
            service_id: Set(cluster.id),
            node_id: Set(Some(node.id)),
            role: Set("replica".to_string()),
            container_name: Set("orders-ha-2".to_string()),
            status: Set("running".to_string()),
            ordinal: Set(2),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert member");

        let affected = manager
            .mark_services_on_lost_node(node.id, &node.name)
            .await
            .expect("mark");
        assert_eq!(affected.len(), 2, "{affected:?}");
        let reloaded = external_services::Entity::find_by_id(standalone.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("service");
        assert_eq!(reloaded.status, SERVICE_STATUS_UNAVAILABLE);
        assert!(reloaded
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("lost-worker")));
        let cluster_row = external_services::Entity::find_by_id(cluster.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("cluster");
        assert_eq!(cluster_row.status, "running", "the cluster keeps serving");
        let member_row = service_members::Entity::find_by_id(member.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("member");
        assert_eq!(member_row.status, MEMBER_STATUS_UNREACHABLE);
        assert!(
            manager
                .mark_services_on_lost_node(node.id, &node.name)
                .await
                .expect("mark again")
                .is_empty(),
            "a repeated pass changes nothing"
        );

        let refused = manager
            .ensure_service_node_reachable(&reloaded)
            .await
            .expect_err("a deploy needing it is refused");
        assert!(refused.to_string().contains("lost-worker"), "{refused}");

        // Still offline: nothing is restored.
        assert!(manager
            .restore_services_on_recovered_nodes()
            .await
            .expect("restore")
            .is_empty());

        let mut back: nodes::ActiveModel = node.into();
        back.status = Set("active".to_string());
        back.update(db.as_ref()).await.expect("node back");
        let restored = manager
            .restore_services_on_recovered_nodes()
            .await
            .expect("restore");
        assert_eq!(restored.len(), 2, "{restored:?}");
        let reloaded = external_services::Entity::find_by_id(standalone.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("service");
        assert_eq!(reloaded.status, "running");
        assert_eq!(reloaded.error_message, None);
        assert_eq!(reloaded.consecutive_health_failures, 0);
        let member_row = service_members::Entity::find_by_id(member.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("member");
        assert_eq!(member_row.status, "running");
    }
}
