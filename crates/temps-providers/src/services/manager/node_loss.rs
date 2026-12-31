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
use sea_orm::{
    sea_query::Expr, ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    TransactionTrait,
};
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
pub(crate) const NODE_STATUS_OFFLINE: &str = "offline";

/// How recent a node's last heartbeat must be for its lost services to be
/// restored: the window after which a node counts as stale
/// (`temps_nodes::NODE_HEARTBEAT_STALE_SECS`, asserted equal in
/// `temps-deployments`).
pub const LOST_NODE_RECOVERY_HEARTBEAT_SECS: i64 = 90;

/// `metadata.reason` of the alarms raised for services on a lost node. The
/// health monitor closes a standalone service's one by this reason when the
/// service answers again, whichever project it was scoped to.
pub const LOST_NODE_ALARM_REASON: &str = "node_lost";

/// A managed service affected by a lost (or recovered) node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceOnLostNode {
    pub service_id: i32,
    pub service_name: String,
    pub service_type: String,
    /// The cluster member's container on the node; `None` for a standalone
    /// service, which is entirely on it.
    pub member_container: Option<String>,
    /// The member is the cluster's pg_auto_failover monitor, which Temps
    /// never removes: it is brought back with its node, or the cluster is
    /// restored elsewhere.
    pub member_is_monitor: bool,
    /// The project the service's health alarms are scoped to: its first
    /// linked project (lowest id), `None` when it is linked to none.
    pub project_id: Option<i32>,
}

/// How many services and cluster members a recovered node got back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoredLostServices {
    pub services: u64,
    pub members: u64,
}

impl RestoredLostServices {
    pub fn total(&self) -> u64 {
        self.services + self.members
    }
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
    /// The legacy name the container may run as instead, when its name was
    /// never persisted and the node could not be asked which one exists.
    pub legacy_container_name: Option<String>,
}

impl std::fmt::Display for OrphanedServiceContainer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "'{}'", self.container_name)?;
        if let Some(legacy) = &self.legacy_container_name {
            write!(
                f,
                " (or '{legacy}' if it predates container naming; not verified)"
            )?;
        }
        write!(f, " on node '{}' (id {})", self.node_name, self.node_id)
    }
}

/// The data volume of a removed cluster member, left in place because it may be
/// another service's. No row knows of it any more: whoever removes the member
/// is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptVolume {
    pub volume_name: String,
    /// The worker it is on, or `None` for the control plane.
    pub node_id: Option<i32>,
}

impl std::fmt::Display for KeptVolume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "'{}' on ", self.volume_name)?;
        match self.node_id {
            Some(node_id) => write!(f, "node {node_id}"),
            None => f.write_str("the control plane"),
        }
    }
}

/// What deleting a service left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceDeletion {
    /// Containers on offline nodes that were not removed (the service and
    /// its records are gone either way).
    pub orphaned_containers: Vec<OrphanedServiceContainer>,
    /// Projects whose storage credentials on the service were not revoked
    /// because its node was offline. They are valid only against the
    /// orphaned container left there, and go with it.
    pub unrevoked_credential_project_ids: Vec<i32>,
    /// Data volumes of a cluster's members that were not removed.
    pub kept_volumes: Vec<KeptVolume>,
}

/// What removing a cluster member left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterMemberRemoval {
    /// The member's container, when its node was offline and it could not
    /// be removed.
    pub orphaned_container: Option<OrphanedServiceContainer>,
    /// The member's data volume, if it was not removed.
    pub kept_volume: Option<KeptVolume>,
    /// Why the cluster's monitor did not confirm it dropped the member, if
    /// it did not: the monitor may still list it, and needs
    /// `pg_autoctl drop node` by hand.
    pub monitor_drop_error: Option<String>,
}

/// `nodes.status` values an operator sets on a node to move work off it.
/// The health check does not mark such a node offline when it goes silent,
/// so whether it is reachable is judged from its heartbeat.
const DRAIN_STATUSES: [&str; 2] = ["draining", "drained"];

/// `node` is lost when it reports no heartbeat; `None` while it does. An
/// offline node is lost. A draining or drained node is lost when it has
/// been silent for the staleness window, counted from `watching_since` at
/// the earliest (see [`temps_core::node_liveness::heartbeat_is_stale`]):
/// right after a control-plane restart a reachable node's stored heartbeat
/// is old until its next report. That grace is for an outage nobody has
/// seen yet: one already recorded (`failover_at`, cleared only by a
/// heartbeat) stands through a restart. Draining changes where work goes,
/// not whether the node answers.
pub(super) fn lost_node_of(
    node: &nodes::Model,
    now: chrono::DateTime<Utc>,
    watching_since: chrono::DateTime<Utc>,
) -> Option<LostNode> {
    let silent =
        || temps_core::node_liveness::heartbeat_is_stale(node.last_heartbeat, watching_since, now);
    let lost = node.status == NODE_STATUS_OFFLINE
        || (DRAIN_STATUSES.contains(&node.status.as_str())
            && (node.failover_at.is_some() || silent()));
    lost.then(|| LostNode {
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
                Some(node) => lost_node_of(
                    &node,
                    Utc::now(),
                    temps_core::node_liveness::process_watching_since(),
                ),
                None => Some(LostNode {
                    node_id,
                    node_name: format!("node-{node_id}"),
                }),
            },
        )
    }

    /// Which of `node_ids` are lost (see [`Self::lost_node`]), in one query.
    pub(super) async fn lost_nodes(
        &self,
        node_ids: impl IntoIterator<Item = i32>,
    ) -> Result<HashMap<i32, LostNode>, ExternalServiceError> {
        let ids: std::collections::BTreeSet<i32> = node_ids.into_iter().collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let now = Utc::now();
        let watching_since = temps_core::node_liveness::process_watching_since();
        let found: HashMap<i32, nodes::Model> = nodes::Entity::find()
            .filter(nodes::Column::Id.is_in(ids.iter().copied()))
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|node| (node.id, node))
            .collect();
        Ok(ids
            .into_iter()
            .filter_map(|node_id| {
                let lost = match found.get(&node_id) {
                    Some(node) => lost_node_of(node, now, watching_since)?,
                    None => LostNode {
                        node_id,
                        node_name: format!("node-{node_id}"),
                    },
                };
                Some((node_id, lost))
            })
            .collect())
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
    /// Both writes, and the read of what is lost on the node, run in one
    /// transaction, so the result is exactly the rows lost when it commits:
    /// one a concurrent stop changed first is not reported. Rows marked by
    /// an earlier pass are returned too (and left unchanged), so a pass
    /// retried after a failed alarm, or after a failed lookup below, still
    /// sees them; the caller raises an alarm only for those without an open
    /// one.
    ///
    /// `observed_heartbeat` is the node's last heartbeat when the failover
    /// judged it lost. The node row is locked and checked first: if the node
    /// has heartbeated since (it came back while the failover ran), nothing
    /// is marked and nothing is returned. Only a heartbeat counts: a status
    /// change alone (an operator draining the offline node) is no sign the
    /// node is back. A node whose row is gone is lost.
    pub async fn mark_services_on_lost_node(
        &self,
        node_id: i32,
        node_name: &str,
        observed_heartbeat: Option<chrono::DateTime<Utc>>,
    ) -> Result<Vec<ServiceOnLostNode>, ExternalServiceError> {
        let now = Utc::now();
        let txn = self.db.begin().await?;
        let current = nodes::Entity::find_by_id(node_id)
            .lock_exclusive()
            .one(&txn)
            .await?;
        if let Some(current) =
            current.filter(|current| current.last_heartbeat != observed_heartbeat)
        {
            txn.commit().await?;
            info!(
                node_id,
                node_name,
                status = %current.status,
                last_heartbeat = ?current.last_heartbeat,
                "Node heartbeated before its services were marked lost; leaving them as they are"
            );
            return Ok(Vec::new());
        }
        let marked_services = external_services::Entity::update_many()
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
            .filter(external_services::Column::NodeId.eq(node_id))
            .filter(external_services::Column::Topology.ne("cluster"))
            .filter(external_services::Column::Status.is_in(SERVING_SERVICE_STATUSES))
            .exec(&txn)
            .await?
            .rows_affected;
        let marked_members = service_members::Entity::update_many()
            .col_expr(
                service_members::Column::Status,
                Expr::value(MEMBER_STATUS_UNREACHABLE),
            )
            .col_expr(service_members::Column::UpdatedAt, Expr::value(now))
            .filter(service_members::Column::NodeId.eq(node_id))
            .filter(service_members::Column::Status.eq("running"))
            .exec(&txn)
            .await?
            .rows_affected;
        let standalone = external_services::Entity::find()
            .filter(external_services::Column::NodeId.eq(node_id))
            .filter(external_services::Column::Topology.ne("cluster"))
            .filter(external_services::Column::Status.eq(SERVICE_STATUS_UNAVAILABLE))
            .order_by_asc(external_services::Column::Id)
            .all(&txn)
            .await?;
        let members = service_members::Entity::find()
            .filter(service_members::Column::NodeId.eq(node_id))
            .filter(service_members::Column::Status.eq(MEMBER_STATUS_UNREACHABLE))
            .order_by_asc(service_members::Column::Id)
            .all(&txn)
            .await?;
        txn.commit().await?;
        if marked_services + marked_members > 0 {
            warn!(
                node_id,
                node_name,
                standalone_services = marked_services,
                cluster_members = marked_members,
                "Node lost: marked its standalone services unavailable and its cluster members \
                 unreachable"
            );
        }
        if standalone.is_empty() && members.is_empty() {
            return Ok(Vec::new());
        }

        let clusters: HashMap<i32, external_services::Model> = if members.is_empty() {
            HashMap::new()
        } else {
            let service_ids: Vec<i32> = members.iter().map(|m| m.service_id).collect();
            external_services::Entity::find()
                .filter(external_services::Column::Id.is_in(service_ids))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|s| (s.id, s))
                .collect()
        };
        let mut affected: Vec<ServiceOnLostNode> = standalone
            .iter()
            .map(|s| ServiceOnLostNode {
                service_id: s.id,
                service_name: s.name.clone(),
                service_type: s.service_type.clone(),
                member_container: None,
                member_is_monitor: false,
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
                member_is_monitor: is_role_monitor(&member.role),
                project_id: None,
            });
        }
        self.fill_alarm_projects(&mut affected).await?;
        Ok(affected)
    }

    /// Put services and members marked lost back to `running` once their
    /// node sends heartbeats again, in one transaction. A cluster member
    /// that was force-dropped from its monitor meanwhile
    /// (`monitor_dropped_at`) is not: it cannot rejoin, so it stays lost.
    ///
    /// Alarms are not touched here. A service with an open down alarm (the
    /// lost-node one, or an earlier one) has its failure counter raised to
    /// at least the alert threshold, so the health monitor's next probe
    /// decides. One without (its lost-node alarm was never recorded) starts
    /// counting from zero, so a service that did not come back still reaches
    /// the threshold and raises a down alarm. A healthy probe is a recovery and closes the service's down
    /// alarm (the lost-node one included); a failing one keeps it open. A
    /// restore can therefore never close the alarm of a service that did not
    /// come back, and nothing is left half done if a later step fails.
    ///
    /// Only rows still marked lost change, and only on a node that has
    /// heartbeated since its outage: not offline, its failover stamp
    /// cleared (only a heartbeat clears it), and a heartbeat within
    /// [`LOST_NODE_RECOVERY_HEARTBEAT_SECS`]. A status change alone (an
    /// operator draining an offline node) restores nothing. Which nodes are
    /// back is read once, and both updates use that list, so a node going
    /// offline meanwhile cannot leave its services restored and its members
    /// not (or the reverse).
    pub async fn restore_services_on_recovered_nodes(
        &self,
    ) -> Result<RestoredLostServices, ExternalServiceError> {
        let now = Utc::now();
        let txn = self.db.begin().await?;
        // Only nodes that still have something marked lost: the query is
        // driven by those rows (none on almost every tick), not by every
        // healthy node.
        let lost_services = sea_orm::sea_query::Query::select()
            .column(external_services::Column::NodeId)
            .from(external_services::Entity)
            .and_where(external_services::Column::Status.eq(SERVICE_STATUS_UNAVAILABLE))
            .and_where(external_services::Column::NodeId.is_not_null())
            .to_owned();
        let lost_members = sea_orm::sea_query::Query::select()
            .column(service_members::Column::NodeId)
            .from(service_members::Entity)
            .and_where(service_members::Column::Status.eq(MEMBER_STATUS_UNREACHABLE))
            .and_where(service_members::Column::NodeId.is_not_null())
            .to_owned();
        let online_nodes: Vec<i32> = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .filter(
                Condition::any()
                    .add(nodes::Column::Id.in_subquery(lost_services))
                    .add(nodes::Column::Id.in_subquery(lost_members)),
            )
            .filter(nodes::Column::Status.ne(NODE_STATUS_OFFLINE))
            .filter(nodes::Column::FailoverAt.is_null())
            .filter(
                nodes::Column::LastHeartbeat
                    .gte(now - chrono::Duration::seconds(LOST_NODE_RECOVERY_HEARTBEAT_SECS)),
            )
            .into_tuple()
            .all(&txn)
            .await?;
        if online_nodes.is_empty() {
            txn.commit().await?;
            return Ok(RestoredLostServices::default());
        }
        let services = external_services::Entity::update_many()
            .col_expr(external_services::Column::Status, Expr::value("running"))
            .col_expr(
                external_services::Column::ErrorMessage,
                Expr::value(Option::<String>::None),
            )
            .col_expr(
                external_services::Column::ConsecutiveHealthFailures,
                Expr::cust_with_values(
                    "CASE WHEN EXISTS (SELECT 1 FROM \"alarms\" \
                       WHERE \"alarms\".\"service_id\" = \"external_services\".\"id\" \
                       AND \"alarms\".\"alarm_type\" = $1 \
                       AND \"alarms\".\"status\" IN ('firing', 'acknowledged')) \
                     THEN GREATEST(\"consecutive_health_failures\", $2) ELSE 0 END",
                    [
                        sea_orm::Value::from("external_service_down"),
                        sea_orm::Value::from(
                            crate::health_monitor::CONSECUTIVE_FAILURES_BEFORE_ALERT,
                        ),
                    ],
                ),
            )
            .col_expr(external_services::Column::UpdatedAt, Expr::value(now))
            .filter(external_services::Column::Status.eq(SERVICE_STATUS_UNAVAILABLE))
            .filter(external_services::Column::NodeId.is_in(online_nodes.clone()))
            .exec(&txn)
            .await?
            .rows_affected;
        let members = service_members::Entity::update_many()
            .col_expr(service_members::Column::Status, Expr::value("running"))
            .col_expr(service_members::Column::UpdatedAt, Expr::value(now))
            .filter(service_members::Column::Status.eq(MEMBER_STATUS_UNREACHABLE))
            .filter(service_members::Column::NodeId.is_in(online_nodes))
            // F-ha-18: a member force-dropped from its monitor while lost
            // cannot rejoin as it is (its keeper asks for a node id the
            // monitor no longer knows, over a diverged data directory), so
            // it stays marked lost until it is removed and replaced.
            .filter(service_members::Column::MonitorDroppedAt.is_null())
            .exec(&txn)
            .await?
            .rows_affected;
        txn.commit().await?;

        let restored = RestoredLostServices { services, members };
        if restored.total() > 0 {
            info!(
                services,
                cluster_members = members,
                "Node back: restored the services and cluster members marked lost to running"
            );
        }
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

    /// CodeRabbit on #2287: a service whose container name was never
    /// persisted may run under its legacy name. Without the node to ask,
    /// the orphan report names both and says the choice is not verified.
    #[test]
    fn an_orphan_with_an_unverified_legacy_name_names_both() {
        let mut orphan = OrphanedServiceContainer {
            node_id: 4,
            node_name: "worker-4".to_string(),
            container_name: "postgres-orders".to_string(),
            legacy_container_name: Some("orders".to_string()),
        };
        assert_eq!(
            orphan.to_string(),
            "'postgres-orders' (or 'orders' if it predates container naming; not verified) \
             on node 'worker-4' (id 4)"
        );
        orphan.legacy_container_name = None;
        assert_eq!(
            orphan.to_string(),
            "'postgres-orders' on node 'worker-4' (id 4)"
        );
    }

    #[test]
    fn only_an_offline_node_is_lost() {
        let now = Utc::now();
        let watched = now - chrono::Duration::hours(1);
        let heartbeat = |mut node: nodes::Model, secs_ago: i64| {
            node.last_heartbeat = Some(now - chrono::Duration::seconds(secs_ago));
            node
        };
        let lost = Some(LostNode {
            node_id: 4,
            node_name: "worker-4".to_string(),
        });
        assert_eq!(
            lost_node_of(&heartbeat(node(4, "active"), 10), now, watched),
            None
        );
        assert_eq!(
            lost_node_of(&heartbeat(node(4, "draining"), 10), now, watched),
            None
        );
        assert_eq!(
            lost_node_of(&heartbeat(node(4, "offline"), 10), now, watched),
            lost
        );
    }

    /// Greptile on #2287: draining a node does not mark it offline when it
    /// goes silent (and draining an offline node changes its status without
    /// bringing it back), so a draining or drained node is judged by its
    /// heartbeat.
    #[test]
    fn a_silent_draining_or_drained_node_is_lost() {
        let now = Utc::now();
        let watched = now - chrono::Duration::hours(1);
        for status in ["draining", "drained"] {
            let mut silent = node(4, status);
            silent.last_heartbeat =
                Some(now - chrono::Duration::seconds(LOST_NODE_RECOVERY_HEARTBEAT_SECS + 1));
            assert!(lost_node_of(&silent, now, watched).is_some(), "{status}");
            silent.last_heartbeat = None;
            assert!(
                lost_node_of(&silent, now, watched).is_some(),
                "{status}, never heard"
            );
            silent.last_heartbeat = Some(now - chrono::Duration::seconds(5));
            assert!(
                lost_node_of(&silent, now, watched).is_none(),
                "{status}, heartbeating"
            );
        }
    }

    /// CodeRabbit on #2287: right after the control plane starts watching
    /// heartbeats, a reachable drained node's stored heartbeat is still old,
    /// so it is not lost until the whole window has been watched. An offline
    /// node is lost at once.
    #[test]
    fn a_drained_node_is_not_lost_within_the_observation_window() {
        let now = Utc::now();
        let just_started = now - chrono::Duration::seconds(30);
        for status in ["draining", "drained"] {
            let mut quiet = node(4, status);
            quiet.last_heartbeat = Some(now - chrono::Duration::hours(2));
            assert!(
                lost_node_of(&quiet, now, just_started).is_none(),
                "{status}, not watched long enough"
            );
        }
        assert!(lost_node_of(&node(4, "offline"), now, just_started).is_some());
    }

    /// Greptile on #2287: an outage already recorded (a failover stamp,
    /// which only a heartbeat clears) stands through a control-plane
    /// restart, so a drained node failed over before it is still lost
    /// within the observation window.
    #[test]
    fn a_recorded_outage_stands_through_the_observation_window() {
        let now = Utc::now();
        let just_started = now - chrono::Duration::seconds(30);
        for status in ["draining", "drained"] {
            let mut failed_over = node(4, status);
            failed_over.last_heartbeat = Some(now - chrono::Duration::hours(2));
            failed_over.failover_at = Some(now - chrono::Duration::hours(1));
            assert!(
                lost_node_of(&failed_over, now, just_started).is_some(),
                "{status}"
            );
        }
    }

    /// Mock transaction log as `sql values` strings, one per logged entry
    /// (a transaction's statements one per line).
    fn logged_sql(db: Arc<sea_orm::DatabaseConnection>) -> Vec<String> {
        Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log()
            .iter()
            .map(|t| {
                t.statements()
                    .iter()
                    .map(|stmt| format!("{} {:?}", stmt.sql, stmt.values))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    }

    /// F-node-5: a standalone service on a failed-over node is marked
    /// `unavailable` (and named, with its alarm project), a cluster member
    /// there `unreachable`. Both writes and the read of what is lost share
    /// one transaction, so the result is what is lost when it commits.
    #[tokio::test]
    async fn failover_marks_standalone_services_unavailable_and_members_unreachable() {
        let standalone = worker_service(11, 4, SERVICE_STATUS_UNAVAILABLE);
        let mut cluster = worker_service(12, 4, "running");
        cluster.topology = "cluster".to_string();
        cluster.node_id = None;
        let mut member = cluster_member(2, "replica", MEMBER_STATUS_UNREACHABLE);
        member.service_id = 12;
        member.node_id = Some(4);
        let lost = node(4, NODE_STATUS_OFFLINE);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![lost.clone()]])
                .append_exec_results([exec(1), exec(1)])
                .append_query_results([vec![standalone]])
                .append_query_results([vec![member]])
                .append_query_results([vec![cluster]])
                .append_query_results([vec![link(11, 3), link(11, 5)]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };

        let affected = manager
            .mark_services_on_lost_node(4, "worker-4", lost.last_heartbeat)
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
        let sql = logged_sql(db);
        assert_eq!(sql.len(), 3, "one transaction, then two lookups: {sql:?}");
        let txn: Vec<&str> = sql[0].lines().collect();
        assert!(
            txn.len() == 7 && txn[0].starts_with("BEGIN") && txn[6].starts_with("COMMIT"),
            "{}",
            sql[0]
        );
        assert!(
            txn[1].contains("FROM \"nodes\"") && txn[1].contains("FOR UPDATE"),
            "the outage is checked first, under the node's row lock: {}",
            txn[1]
        );
        let txn = &txn[1..];
        assert!(
            txn[1].contains("UPDATE \"external_services\"")
                && txn[1].contains(SERVICE_STATUS_UNAVAILABLE)
                && txn[1].contains("worker-4"),
            "{}",
            txn[1]
        );
        assert!(
            txn[2].contains("UPDATE \"service_members\"")
                && txn[2].contains(MEMBER_STATUS_UNREACHABLE),
            "{}",
            txn[2]
        );
        assert!(
            txn[3].starts_with("SELECT") && txn[3].contains(SERVICE_STATUS_UNAVAILABLE),
            "the result is read after the writes, inside the transaction: {}",
            txn[3]
        );
        assert!(
            txn[4].starts_with("SELECT") && txn[4].contains(MEMBER_STATUS_UNREACHABLE),
            "{}",
            txn[4]
        );
    }

    /// A lookup failing after the marking committed loses nothing: the
    /// rows stay lost, and the next pass returns them again (see
    /// [`a_repeated_failover_pass_returns_the_rows_already_lost`]) and
    /// raises their alarms.
    #[tokio::test]
    async fn a_failed_lookup_after_marking_leaves_the_rows_for_the_next_pass() {
        let mut member = cluster_member(2, "replica", MEMBER_STATUS_UNREACHABLE);
        member.service_id = 12;
        member.node_id = Some(4);
        let lost = node(4, NODE_STATUS_OFFLINE);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![lost.clone()]])
                .append_exec_results([exec(0), exec(1)])
                .append_query_results([Vec::<external_services::Model>::new()])
                .append_query_results([vec![member]])
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        manager
            .mark_services_on_lost_node(4, "worker-4", lost.last_heartbeat)
            .await
            .expect_err("the cluster lookup fails");
        drop(manager);
        let sql = logged_sql(db);
        assert!(
            sql[0]
                .lines()
                .last()
                .is_some_and(|l| l.starts_with("COMMIT")),
            "{sql:?}"
        );
    }

    /// A repeated failover pass (one retried after a failed alarm) returns
    /// the rows already marked lost, so their alarms can still be raised;
    /// its writes match no row.
    #[tokio::test]
    async fn a_repeated_failover_pass_returns_the_rows_already_lost() {
        let mut cluster = worker_service(12, 4, "running");
        cluster.topology = "cluster".to_string();
        cluster.node_id = None;
        let mut member = cluster_member(2, "replica", MEMBER_STATUS_UNREACHABLE);
        member.service_id = 12;
        member.node_id = Some(4);
        let lost = node(4, NODE_STATUS_OFFLINE);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![lost.clone()]])
                .append_exec_results([exec(0), exec(0)])
                .append_query_results([vec![worker_service(11, 4, SERVICE_STATUS_UNAVAILABLE)]])
                .append_query_results([vec![member]])
                .append_query_results([vec![cluster]])
                .append_query_results([vec![link(11, 3)]])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let affected = manager
            .mark_services_on_lost_node(4, "worker-4", lost.last_heartbeat)
            .await
            .expect("marking succeeds");
        assert_eq!(affected.len(), 2, "{affected:?}");
        assert_eq!(affected[0].project_id, Some(3));
    }

    /// A node with nothing on it costs one transaction and no lookups.
    #[tokio::test]
    async fn a_node_without_services_changes_nothing() {
        let lost = node(4, NODE_STATUS_OFFLINE);
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![lost.clone()]])
                .append_exec_results([exec(0), exec(0)])
                .append_query_results([Vec::<external_services::Model>::new()])
                .append_query_results([Vec::<service_members::Model>::new()])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let affected = manager
            .mark_services_on_lost_node(4, "worker-4", lost.last_heartbeat)
            .await
            .expect("marking succeeds");
        assert!(affected.is_empty());
        drop(manager);
        assert_eq!(logged_sql(db).len(), 1, "only the transaction runs");
    }

    /// CodeRabbit on #2287: the failover judged the node lost before it
    /// moved the node's workloads; a node that heartbeated meanwhile has
    /// nothing marked, whatever its status says.
    #[tokio::test]
    async fn a_node_that_came_back_during_the_failover_is_not_marked() {
        let observed = node(4, NODE_STATUS_OFFLINE);
        let newer = observed
            .last_heartbeat
            .map(|at| at + chrono::Duration::seconds(30))
            .or(Some(Utc::now()));
        let mut active = node(4, "active");
        active.last_heartbeat = newer;
        let mut offline_again = observed.clone();
        offline_again.last_heartbeat = newer;
        for current in [active, offline_again] {
            let db = Arc::new(
                MockDatabase::new(DatabaseBackend::Postgres)
                    .append_query_results([vec![current]])
                    .into_connection(),
            );
            let Some(manager) = mock_manager(db.clone()) else {
                println!("Docker client configuration unavailable, skipping");
                return;
            };
            let affected = manager
                .mark_services_on_lost_node(4, "worker-4", observed.last_heartbeat)
                .await
                .expect("checking succeeds");
            assert!(affected.is_empty());
            drop(manager);
            let sql = logged_sql(db);
            assert_eq!(sql.len(), 1, "{sql:?}");
            assert!(
                !sql[0].contains("UPDATE \"external_services\"")
                    && !sql[0].contains("UPDATE \"service_members\""),
                "nothing is marked: {}",
                sql[0]
            );
        }
    }

    /// CodeRabbit on #2287: an operator draining the offline node during its
    /// failover sends no heartbeat, so the node is still lost and its
    /// services are marked.
    #[tokio::test]
    async fn a_node_drained_during_the_failover_is_still_marked() {
        let observed = node(4, NODE_STATUS_OFFLINE);
        let mut drained = observed.clone();
        drained.status = "draining".to_string();
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![drained]])
                .append_exec_results([exec(0), exec(0)])
                .append_query_results([Vec::<external_services::Model>::new()])
                .append_query_results([Vec::<service_members::Model>::new()])
                .into_connection(),
        );
        let Some(manager) = mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        manager
            .mark_services_on_lost_node(4, "worker-4", observed.last_heartbeat)
            .await
            .expect("marking succeeds");
        drop(manager);
        let sql = logged_sql(db);
        assert!(
            sql[0].contains("UPDATE \"external_services\""),
            "the services are marked: {}",
            sql[0]
        );
    }

    /// Both updates run in one transaction, only for rows on nodes that
    /// heartbeated since their outage (read once, so both updates use the
    /// same nodes, and only among nodes with rows still marked lost, so an
    /// idle tick reads no healthy node), and the failure counter is raised to the alert
    /// threshold (not reset) so the health monitor's next probe closes the
    /// alarm only if the service is really back.
    #[tokio::test]
    async fn a_recovered_node_puts_its_services_and_members_back_to_running() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![std::collections::BTreeMap::from([(
                    "id",
                    sea_orm::Value::Int(Some(4)),
                )])]])
                .append_exec_results([exec(1), exec(2)])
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
        assert_eq!(
            restored,
            RestoredLostServices {
                services: 1,
                members: 2
            }
        );
        drop(manager);
        let log = Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log();
        assert_eq!(log.len(), 1, "one transaction: {log:?}");
        let statements: Vec<String> = log[0]
            .statements()
            .iter()
            .map(|stmt| format!("{} {:?}", stmt.sql, stmt.values))
            .collect();
        let updates: Vec<&String> = statements
            .iter()
            .filter(|sql| sql.starts_with("UPDATE"))
            .collect();
        assert_eq!(updates.len(), 2, "{statements:?}");
        let online = statements
            .iter()
            .find(|sql| sql.starts_with("SELECT"))
            .expect("the recovered nodes are read first");
        assert!(
            online.contains("FROM \"nodes\"")
                && online.contains("FROM \"external_services\"")
                && online.contains("FROM \"service_members\""),
            "driven by the rows still marked lost: {online}"
        );
        assert!(
            online.contains("FROM \"nodes\"")
                && online.contains("\"status\" <>")
                && online.contains("offline")
                && online.contains("\"failover_at\" IS NULL")
                && online.contains("\"last_heartbeat\" >="),
            "{online}"
        );
        assert!(
            updates[0].contains("UPDATE \"external_services\"")
                && updates[0].contains("GREATEST(\"consecutive_health_failures\"")
                && updates[0].contains("EXISTS (SELECT 1 FROM \"alarms\"")
                && updates[0].contains("ELSE 0 END")
                && updates[0].contains("\"node_id\" IN ($"),
            "{}",
            updates[0]
        );
        assert!(
            updates[1].contains("UPDATE \"service_members\"")
                && updates[1].contains("\"node_id\" IN ($")
                && updates[1].contains("\"monitor_dropped_at\" IS NULL"),
            "a member dropped from its monitor stays lost (F-ha-18): {}",
            updates[1]
        );
        assert!(
            !updates.iter().any(|sql| sql.contains("FROM \"nodes\"")),
            "both updates use the nodes read once: {updates:?}"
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
        assert!(
            message.contains("together with its project links (unlink=true"),
            "a storage service cannot be unlinked without its agent, so the delete takes the \
             links: {message}"
        );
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
                legacy_container_name: None,
            }]
        );
        let row = external_services::Entity::find_by_id(service.id)
            .one(db.as_ref())
            .await
            .expect("query");
        assert!(row.is_none(), "the service is gone");
    }

    /// CodeRabbit on #2287: deleting a linked S3 service on an offline node
    /// first revoked each link's credentials through that node's agent,
    /// failed, and could never succeed. Its credentials exist only in the
    /// container left on the node, so they are recorded with it instead.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_linked_storage_service_on_a_lost_node_is_deleted_without_its_agent() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{preset::Preset, projects};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node = insert_node(db.as_ref(), "lost-worker", "offline").await;
        let parameters = serde_json::json!({
            "backend": "garage",
            "container_name": "assets-container",
        });
        let service = external_services::ActiveModel {
            name: Set("assets".to_string()),
            service_type: Set("s3".to_string()),
            status: Set(SERVICE_STATUS_UNAVAILABLE.to_string()),
            topology: Set("standalone".to_string()),
            node_id: Set(Some(node.id)),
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
        .insert(db.as_ref())
        .await
        .expect("insert service");
        let project = projects::ActiveModel {
            name: Set("storefront".to_string()),
            preset: Set(Preset::Static),
            slug: Set(format!("storefront-{}", Utc::now().timestamp_millis())),
            directory: Set(".".to_string()),
            main_branch: Set("main".to_string()),
            repo_name: Set("test-repo".to_string()),
            repo_owner: Set("test-owner".to_string()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let mut linked: project_services::ActiveModel = link(service.id, project.id).into();
        linked.id = sea_orm::ActiveValue::NotSet;
        linked.insert(db.as_ref()).await.expect("link");

        let started = std::time::Instant::now();
        let deletion = manager
            .delete_service_and_links(service.id, &[project.id])
            .await
            .expect("deleting a linked service on a lost node succeeds");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "no agent call is waited for: {:?}",
            started.elapsed()
        );
        assert_eq!(deletion.unrevoked_credential_project_ids, vec![project.id]);
        assert_eq!(
            deletion
                .orphaned_containers
                .iter()
                .map(|c| c.container_name.as_str())
                .collect::<Vec<_>>(),
            vec!["assets-container"]
        );
        assert!(external_services::Entity::find_by_id(service.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .is_none());
    }

    /// CodeRabbit on #2287: the node lookup ran after the deletion was
    /// committed, so a failed lookup returned an error for a service that
    /// was already gone, skipping its cleanup and audit with no way to
    /// retry. Every node is resolved first: a failed lookup leaves the
    /// service in place.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_failed_node_lookup_leaves_the_service_to_delete_again() {
        use sea_orm::ConnectionTrait;
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node = insert_node(db.as_ref(), "lost-worker", "offline").await;
        let service =
            insert_worker_service(&manager, db.as_ref(), "orders-db", node.id, "standalone").await;
        // Make every read of the nodes table fail, in this test's schema.
        db.execute_unprepared("ALTER TABLE nodes RENAME TO nodes_unreadable")
            .await
            .expect("hide the nodes table");

        manager
            .delete_service(service.id)
            .await
            .expect_err("the node lookup fails");
        let row = external_services::Entity::find_by_id(service.id)
            .one(db.as_ref())
            .await
            .expect("query");
        assert!(
            row.is_some(),
            "the service stays, so deleting it again can finish"
        );
    }

    /// CodeRabbit on #2287: a restore raises the failure counter to the
    /// alert threshold only for a service with an open down alarm, which
    /// its next healthy probe then closes. One whose lost-node alarm was
    /// never recorded starts from zero, so if it did not come back its
    /// probes reach the threshold and raise a down alarm (the monitor fires
    /// on exactly the threshold).
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_restore_keeps_the_alert_threshold_only_for_an_open_alarm() {
        use sea_orm::{ActiveModelTrait, Set};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node = insert_node(db.as_ref(), "returning-worker", "offline").await;
        let mut alarmed = Vec::new();
        for name in ["alarmed-db", "unalarmed-db"] {
            let service =
                insert_worker_service(&manager, db.as_ref(), name, node.id, "standalone").await;
            let mut lost: external_services::ActiveModel = service.into();
            lost.status = Set(SERVICE_STATUS_UNAVAILABLE.to_string());
            lost.consecutive_health_failures = Set(5);
            alarmed.push(lost.update(db.as_ref()).await.expect("mark lost"));
        }
        let now = Utc::now();
        temps_entities::alarms::ActiveModel {
            service_id: Set(Some(alarmed[0].id)),
            alarm_type: Set("external_service_down".to_string()),
            severity: Set("critical".to_string()),
            status: Set("acknowledged".to_string()),
            title: Set("Service 'alarmed-db' unavailable".to_string()),
            fired_at: Set(now),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert alarm");
        let mut back: nodes::ActiveModel = node.into();
        back.status = Set("active".to_string());
        back.failover_at = Set(None);
        back.last_heartbeat = Set(Some(now));
        back.update(db.as_ref()).await.expect("node back");

        let restored = manager
            .restore_services_on_recovered_nodes()
            .await
            .expect("restore");
        assert_eq!(restored.services, 2);
        let failures = |id: i32| {
            let db = db.clone();
            async move {
                external_services::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .expect("query")
                    .expect("service")
                    .consecutive_health_failures
            }
        };
        assert_eq!(failures(alarmed[0].id).await, 5, "kept, never lowered");
        assert_eq!(failures(alarmed[1].id).await, 0, "counts afresh");
    }

    /// Greptile on #2322: a member force-dropped while its node comes back
    /// ends lost whichever runs first, the node's recovery or the drop's
    /// record, and a member being removed keeps that status.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_member_dropped_as_its_node_returns_ends_lost_whichever_runs_first() {
        use sea_orm::{ActiveModelTrait, Set};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node = insert_node(db.as_ref(), "returning-worker", "offline").await;
        let cluster =
            insert_worker_service(&manager, db.as_ref(), "orders-ha", node.id, "cluster").await;
        let insert = |ordinal: i32, status: &str| service_members::ActiveModel {
            service_id: Set(cluster.id),
            node_id: Set(Some(node.id)),
            role: Set("replica".to_string()),
            container_name: Set(format!("orders-ha-{ordinal}")),
            status: Set(status.to_string()),
            ordinal: Set(ordinal),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let restored_first = insert(1, MEMBER_STATUS_UNREACHABLE)
            .insert(db.as_ref())
            .await
            .expect("insert member");
        let removing = insert(2, crate::services::MEMBER_REMOVING_STATUS)
            .insert(db.as_ref())
            .await
            .expect("insert member being removed");
        let node_id = node.id;
        let mut back: nodes::ActiveModel = node.into();
        back.status = Set("active".to_string());
        back.failover_at = Set(None);
        back.last_heartbeat = Set(Some(Utc::now()));
        back.update(db.as_ref()).await.expect("node back");

        // The node's recovery runs first, then the drop is recorded.
        manager
            .restore_services_on_recovered_nodes()
            .await
            .expect("restore");
        let read = |id: i32| {
            let db = db.clone();
            async move {
                service_members::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .expect("query")
                    .expect("member")
            }
        };
        assert_eq!(read(restored_first.id).await.status, "running");
        manager
            .record_monitor_drop(
                cluster.id,
                restored_first.id,
                &restored_first.container_name,
                node_id,
            )
            .await
            .expect("record the drop");
        manager
            .record_monitor_drop(cluster.id, removing.id, &removing.container_name, node_id)
            .await
            .expect("record the drop");
        let dropped = read(restored_first.id).await;
        assert_eq!(dropped.status, MEMBER_STATUS_UNREACHABLE);
        assert!(dropped.monitor_dropped_at.is_some());
        // CodeRabbit on #2322: the record names the registration the sweep
        // selected; on another node (a replacement under the same name), or
        // for a row that is gone, it is refused and the drop called off.
        assert!(matches!(
            manager
                .record_monitor_drop(
                    cluster.id,
                    restored_first.id,
                    &restored_first.container_name,
                    node_id + 1000,
                )
                .await,
            Err(crate::services::ExternalServiceError::ClusterMemberNotFound { .. })
        ));
        assert!(matches!(
            manager
                .record_monitor_drop(cluster.id, restored_first.id + 1000, "orders-ha-9", node_id)
                .await,
            Err(crate::services::ExternalServiceError::ClusterMemberNotFound { .. })
        ));
        let still_removing = read(removing.id).await;
        assert_eq!(
            still_removing.status,
            crate::services::MEMBER_REMOVING_STATUS
        );
        // Later recovery passes leave it lost.
        manager
            .restore_services_on_recovered_nodes()
            .await
            .expect("restore again");
        assert_eq!(
            read(restored_first.id).await.status,
            MEMBER_STATUS_UNREACHABLE
        );
    }

    /// Greptile on #2322: a drop called off takes back only its own record.
    /// Attempt A's drop timed out here and may still run on the monitor;
    /// attempt B, on the next sweep, records and is called off. A's record
    /// survives B's take-back, so the member's recovery still leaves it
    /// lost; with no earlier record, the take-back clears it.
    #[cfg(feature = "docker-tests")]
    #[tokio::test]
    async fn a_drop_called_off_never_erases_an_earlier_attempts_record() {
        use sea_orm::{ActiveModelTrait, Set};
        let (manager, test_db) = setup_test_manager_or_skip!();
        let db = test_db.db.clone();
        let node = insert_node(db.as_ref(), "partitioned-worker", "offline").await;
        let cluster =
            insert_worker_service(&manager, db.as_ref(), "ledger-ha", node.id, "cluster").await;
        let insert = |ordinal: i32| service_members::ActiveModel {
            service_id: Set(cluster.id),
            node_id: Set(Some(node.id)),
            role: Set("replica".to_string()),
            container_name: Set(format!("ledger-ha-{ordinal}")),
            status: Set(MEMBER_STATUS_UNREACHABLE.to_string()),
            ordinal: Set(ordinal),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        };
        let member = insert(1).insert(db.as_ref()).await.expect("insert member");
        let fresh = insert(2).insert(db.as_ref()).await.expect("insert member");
        let dropped_at = |id: i32| {
            let db = db.clone();
            async move {
                service_members::Entity::find_by_id(id)
                    .one(db.as_ref())
                    .await
                    .expect("query")
                    .expect("member")
                    .monitor_dropped_at
            }
        };

        // Attempt A records its drop; the drop then times out here.
        let a = manager
            .record_monitor_drop(cluster.id, member.id, &member.container_name, node.id)
            .await
            .expect("record attempt A");
        assert_eq!(a.previous, None);
        assert_eq!(dropped_at(member.id).await, Some(a.written_at));
        // Attempt B records, then a writer appears and B is called off.
        let b = manager
            .record_monitor_drop(cluster.id, member.id, &member.container_name, node.id)
            .await
            .expect("record attempt B");
        assert_eq!(b.previous, Some(a.written_at), "B sees A's record");
        assert_eq!(dropped_at(member.id).await, Some(b.written_at));
        manager
            .take_back_monitor_drop(cluster.id, member.id, b)
            .await
            .expect("take back attempt B");
        assert_eq!(
            dropped_at(member.id).await,
            Some(a.written_at),
            "A's record, covering a drop that may still run, survives B's take-back"
        );
        // A take-back whose record was since replaced changes nothing.
        manager
            .take_back_monitor_drop(cluster.id, member.id, b)
            .await
            .expect("take back B again");
        assert_eq!(dropped_at(member.id).await, Some(a.written_at));
        // The node returns: the member stays lost, as A's drop may have run.
        let mut back: nodes::ActiveModel = node.into();
        back.status = Set("active".to_string());
        back.failover_at = Set(None);
        back.last_heartbeat = Set(Some(Utc::now()));
        back.update(db.as_ref()).await.expect("node back");
        manager
            .restore_services_on_recovered_nodes()
            .await
            .expect("restore");
        let after = service_members::Entity::find_by_id(member.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("member");
        assert_eq!(after.status, MEMBER_STATUS_UNREACHABLE);

        // With no earlier record, a take-back clears its own.
        let only = manager
            .record_monitor_drop(
                cluster.id,
                fresh.id,
                &fresh.container_name,
                fresh.node_id.unwrap_or_default(),
            )
            .await
            .expect("record");
        manager
            .take_back_monitor_drop(cluster.id, fresh.id, only)
            .await
            .expect("take back");
        assert_eq!(dropped_at(fresh.id).await, None);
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
        // F-ha-18: a member the sweep force-dropped from the monitor while
        // its node was lost.
        let dropped = service_members::ActiveModel {
            service_id: Set(cluster.id),
            node_id: Set(Some(node.id)),
            role: Set("replica".to_string()),
            container_name: Set("orders-ha-1".to_string()),
            status: Set("running".to_string()),
            ordinal: Set(1),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert dropped member");
        // A service an operator stopped is neither marked nor reported.
        let stopped =
            insert_worker_service(&manager, db.as_ref(), "reports-db", node.id, "standalone").await;
        let mut stop: external_services::ActiveModel = stopped.clone().into();
        stop.status = Set("stopped".to_string());
        stop.update(db.as_ref()).await.expect("stop");

        let affected = manager
            .mark_services_on_lost_node(node.id, &node.name, node.last_heartbeat)
            .await
            .expect("mark");
        assert_eq!(affected.len(), 3, "{affected:?}");
        assert!(affected.iter().all(|s| s.service_id != stopped.id));
        let mut drop_recorded: service_members::ActiveModel = dropped.clone().into();
        drop_recorded.monitor_dropped_at = Set(Some(Utc::now()));
        drop_recorded
            .update(db.as_ref())
            .await
            .expect("record the drop");
        let stopped_row = external_services::Entity::find_by_id(stopped.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("service");
        assert_eq!(stopped_row.status, "stopped");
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
        let again = manager
            .mark_services_on_lost_node(node.id, &node.name, node.last_heartbeat)
            .await
            .expect("mark again");
        assert_eq!(
            again, affected,
            "a repeated pass returns the same lost rows, so a failed alarm is retried"
        );

        let refused = manager
            .ensure_service_node_reachable(&reloaded)
            .await
            .expect_err("a deploy needing it is refused");
        assert!(refused.to_string().contains("lost-worker"), "{refused}");

        // Still offline: nothing is restored.
        assert_eq!(
            manager
                .restore_services_on_recovered_nodes()
                .await
                .expect("restore")
                .total(),
            0
        );

        // CodeRabbit on #2287: an operator draining the offline node changes
        // its status without a heartbeat. Its failover stamp stays and its
        // last heartbeat is old, so nothing is restored.
        let mut drained: nodes::ActiveModel = node.clone().into();
        drained.status = Set("draining".to_string());
        drained.failover_at = Set(Some(Utc::now()));
        drained.last_heartbeat = Set(Some(Utc::now() - chrono::Duration::minutes(30)));
        drained.update(db.as_ref()).await.expect("node drained");
        assert_eq!(
            manager
                .restore_services_on_recovered_nodes()
                .await
                .expect("restore")
                .total(),
            0,
            "a drained node that never heartbeated keeps its services lost"
        );

        // A heartbeat clears the failover stamp and refreshes the node.
        let mut back: nodes::ActiveModel = node.into();
        back.status = Set("active".to_string());
        back.failover_at = Set(None);
        back.last_heartbeat = Set(Some(Utc::now()));
        back.update(db.as_ref()).await.expect("node back");
        let restored = manager
            .restore_services_on_recovered_nodes()
            .await
            .expect("restore");
        assert_eq!(
            restored,
            RestoredLostServices {
                services: 1,
                members: 1
            }
        );
        let reloaded = external_services::Entity::find_by_id(standalone.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("service");
        assert_eq!(reloaded.status, "running");
        assert_eq!(reloaded.error_message, None);
        assert_eq!(
            reloaded.consecutive_health_failures, 0,
            "no down alarm is open, so its probes count afresh (see \
             a_restore_keeps_the_alert_threshold_only_for_an_open_alarm)"
        );
        let member_row = service_members::Entity::find_by_id(member.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("member");
        assert_eq!(member_row.status, "running");
        let dropped_row = service_members::Entity::find_by_id(dropped.id)
            .one(db.as_ref())
            .await
            .expect("query")
            .expect("dropped member");
        assert_eq!(
            dropped_row.status, MEMBER_STATUS_UNREACHABLE,
            "a member dropped from its monitor is not put back to running"
        );
        assert_eq!(
            manager
                .restore_services_on_recovered_nodes()
                .await
                .expect("restore again")
                .total(),
            0,
            "and later passes leave it lost"
        );
    }
}
