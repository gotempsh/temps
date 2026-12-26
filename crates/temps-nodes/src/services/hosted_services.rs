// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The managed services, and the cluster members of managed services, that
//! run on a node (F-node-2).
//!
//! Draining moves a node's deployment containers; it does not move a managed
//! service or a member of an HA cluster (a PostgreSQL standby, its monitor).
//! Those rows hold the node through their `node_id`, and removing the node
//! would silently re-home them onto the control plane
//! ([`super::node_service::NodeError::HostsManagedServices`]). So a node that
//! still hosts any is never reported removable, and the drain status, the
//! node list and the drain itself name each one, so the operator knows what
//! to move first.

use std::collections::HashMap;

use sea_orm::{ConnectionTrait, DbBackend, FromQueryResult, Statement};

/// A managed service on a node, or a member of one: what stands between a
/// drained node and its removal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, FromQueryResult)]
pub struct NodeHostedService {
    pub node_id: i32,
    pub service_id: i32,
    pub service_name: String,
    /// `postgres`, `redis`, ...
    pub service_type: String,
    /// The cluster member's container on the node; `None` for a service that
    /// runs on the node as a whole.
    pub member: Option<String>,
    /// The member's role in its cluster (`primary`, `replica`, `monitor`).
    pub member_role: Option<String>,
}

impl NodeHostedService {
    /// `postgres 'orders' (id 4) member 'orders-node-2' (replica)`, or
    /// `redis 'cache' (id 7)` for a standalone service.
    pub fn describe(&self) -> String {
        let service = format!(
            "{} '{}' (id {})",
            self.service_type, self.service_name, self.service_id
        );
        match (&self.member, &self.member_role) {
            (Some(member), Some(role)) => format!("{service} member '{member}' ({role})"),
            (Some(member), None) => format!("{service} member '{member}'"),
            _ => service,
        }
    }
}

/// How many hosted services a message names before it counts the rest.
pub const MAX_NAMED_HOSTED_SERVICES: usize = 10;

/// The services on one node, or on every node, each listed once: a cluster
/// member on the node, or a service whose own `node_id` is the node and that
/// has no member there. A cluster service with members anywhere is held only
/// by them: its own `node_id` is where it was created, which its members may
/// all have left (the node's last member removed, or retired with the node),
/// and removing the node re-anchors it on a member's node
/// ([`super::node_service::NodeService`]'s removal). Every status counts: any
/// row holds the node.
fn hosted_services_statement(node_id: Option<i32>) -> Statement {
    let (service_filter, member_filter, values) = match node_id {
        Some(node_id) => (
            "s.node_id = $1",
            "m.node_id = $1",
            vec![sea_orm::Value::from(node_id)],
        ),
        None => ("s.node_id IS NOT NULL", "m.node_id IS NOT NULL", Vec::new()),
    };
    Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            "SELECT s.node_id AS node_id, s.id AS service_id, s.name AS service_name, \
                    s.service_type AS service_type, NULL::text AS member, \
                    NULL::text AS member_role \
             FROM external_services s \
             WHERE {service_filter} \
               AND NOT EXISTS (SELECT 1 FROM service_members here \
                               WHERE here.service_id = s.id AND here.node_id = s.node_id) \
               AND NOT (s.topology = 'cluster' \
                        AND EXISTS (SELECT 1 FROM service_members anywhere \
                                    WHERE anywhere.service_id = s.id)) \
             UNION ALL \
             SELECT m.node_id AS node_id, s.id AS service_id, s.name AS service_name, \
                    s.service_type AS service_type, m.container_name AS member, \
                    m.role AS member_role \
             FROM service_members m \
             JOIN external_services s ON s.id = m.service_id \
             WHERE {member_filter} \
             ORDER BY node_id, service_id, member NULLS FIRST"
        ),
        values,
    )
}

/// The managed services and cluster members on `node_id`. One query.
pub async fn hosted_services_on<C: ConnectionTrait>(
    db: &C,
    node_id: i32,
) -> Result<Vec<NodeHostedService>, sea_orm::DbErr> {
    NodeHostedService::find_by_statement(hosted_services_statement(Some(node_id)))
        .all(db)
        .await
}

/// [`hosted_services_on`] for every node, by node ID. One query.
pub async fn hosted_services_by_node<C: ConnectionTrait>(
    db: &C,
) -> Result<HashMap<i32, Vec<NodeHostedService>>, sea_orm::DbErr> {
    let rows = NodeHostedService::find_by_statement(hosted_services_statement(None))
        .all(db)
        .await?;
    let mut by_node: HashMap<i32, Vec<NodeHostedService>> = HashMap::new();
    for row in rows {
        by_node.entry(row.node_id).or_default().push(row);
    }
    Ok(by_node)
}

/// The first [`MAX_NAMED_HOSTED_SERVICES`] of `hosted`, described and joined,
/// then how many more there are.
pub fn describe_hosted(hosted: &[NodeHostedService]) -> String {
    let mut named: Vec<String> = hosted
        .iter()
        .take(MAX_NAMED_HOSTED_SERVICES)
        .map(NodeHostedService::describe)
        .collect();
    let more = hosted.len().saturating_sub(MAX_NAMED_HOSTED_SERVICES);
    if more > 0 {
        named.push(format!("and {more} more"));
    }
    named.join(", ")
}

/// What blocks the removal of `node_name` while `hosted` run on it, and how
/// to clear it. Empty for none.
pub fn hosted_services_blocker(node_name: &str, hosted: &[NodeHostedService]) -> Option<String> {
    if hosted.is_empty() {
        return None;
    }
    let has_member = hosted.iter().any(|h| h.member.is_some());
    let has_standalone = hosted.iter().any(|h| h.member.is_none());
    let how = match (has_member, has_standalone) {
        (true, false) => {
            "Add a member on another node, then remove this one from the service's Members \
             tab"
        }
        (false, true) => "Delete the service, or recreate it on another node",
        _ => {
            "Add a member on another node and remove this one from the service's Members tab, \
             and delete or recreate the other services elsewhere"
        }
    };
    Some(format!(
        "Node '{node_name}' still hosts managed services that draining does not move: {}. \
         {how}, before removing the node.",
        describe_hosted(hosted)
    ))
}

/// A cluster member retired with a node removed as gone for good (F-node-8).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RetiredMember {
    pub service_id: i32,
    pub service_name: String,
    /// The member's container, which lived on the removed host.
    pub member: String,
    /// Why its cluster's monitor did not confirm it dropped the member, if it
    /// did not. The member's row is gone either way; a monitor that still
    /// lists it needs `pg_autoctl drop node --force` by hand.
    pub monitor_drop_error: Option<String>,
}

impl RetiredMember {
    /// `member 'orders-node-2' of postgres service 'orders' (id 4)`, and the
    /// monitor's answer when it did not drop it.
    pub fn describe(&self) -> String {
        let member = format!(
            "member '{}' of service '{}' (id {})",
            self.member, self.service_name, self.service_id
        );
        match &self.monitor_drop_error {
            None => format!("{member}, dropped from its cluster's monitor"),
            Some(error) => format!(
                "{member}; its cluster's monitor did not confirm the drop ({error}), so run \
                 `pg_autoctl drop node --force --name {}` on the monitor",
                self.member
            ),
        }
    }
}

/// Retiring the cluster members of a node removed as gone stopped at one
/// member, so the node was not removed.
#[derive(Debug, thiserror::Error)]
#[error("Could not retire the cluster members on node {node_id} before removing it: {reason}")]
pub struct MemberRetirementError {
    pub node_id: i32,
    pub reason: String,
    /// A safety rule kept the member (its node came back, it is the
    /// confirmed primary, the cluster would lose quorum), rather than
    /// something failing.
    pub member_kept: bool,
    /// The answer the node running the cluster's monitor gave when it refused
    /// the drop (its host policy, or an agent too old for it), which is also
    /// the answer to the node's removal. A refusal keeps the member.
    pub refusal: Option<Box<temps_core::problemdetails::Problem>>,
    /// Members retired before it stopped. They stay retired.
    pub retired: Vec<RetiredMember>,
}

/// Retires the cluster members on a node that is gone for good, so its
/// forced removal can go ahead (F-node-8). Implemented by the managed
/// services crate; the node API holds it as a trait so it does not depend on
/// that crate.
#[async_trait::async_trait]
pub trait LostNodeMembers: Send + Sync {
    /// Remove every data member on `node_id` from its cluster through the
    /// member-removal path, each only while the node is still lost by a
    /// fresh read, so the node no longer holds them. A monitor that does not
    /// confirm the drop does not stop the retirement; it is reported in
    /// [`RetiredMember::monitor_drop_error`]. A cluster's monitor that ran on
    /// the node is not retired: the cluster cannot run without it, so the
    /// node stays held by that service until it is deleted.
    async fn retire_members_on_lost_node(
        &self,
        node_id: i32,
    ) -> Result<Vec<RetiredMember>, MemberRetirementError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase};

    fn member(service_id: i32, member: &str, role: &str) -> NodeHostedService {
        NodeHostedService {
            node_id: 3,
            service_id,
            service_name: "orders-db".to_string(),
            service_type: "postgres".to_string(),
            member: Some(member.to_string()),
            member_role: Some(role.to_string()),
        }
    }

    fn row(hosted: &NodeHostedService) -> std::collections::BTreeMap<String, sea_orm::Value> {
        std::collections::BTreeMap::from([
            ("node_id".to_string(), hosted.node_id.into()),
            ("service_id".to_string(), hosted.service_id.into()),
            (
                "service_name".to_string(),
                hosted.service_name.clone().into(),
            ),
            (
                "service_type".to_string(),
                hosted.service_type.clone().into(),
            ),
            ("member".to_string(), hosted.member.clone().into()),
            ("member_role".to_string(), hosted.member_role.clone().into()),
        ])
    }

    fn standalone(service_id: i32, name: &str) -> NodeHostedService {
        NodeHostedService {
            node_id: 3,
            service_id,
            service_name: name.to_string(),
            service_type: "redis".to_string(),
            member: None,
            member_role: None,
        }
    }

    #[test]
    fn a_retired_member_says_whether_its_monitor_dropped_it() {
        let dropped = RetiredMember {
            service_id: 4,
            service_name: "orders".to_string(),
            member: "orders-node-2".to_string(),
            monitor_drop_error: None,
        };
        assert_eq!(
            dropped.describe(),
            "member 'orders-node-2' of service 'orders' (id 4), dropped from its cluster's monitor"
        );
        let kept = RetiredMember {
            monitor_drop_error: Some("monitor unreachable".to_string()),
            ..dropped
        };
        let described = kept.describe();
        assert!(described.contains("monitor unreachable"), "{described}");
        assert!(
            described.contains("pg_autoctl drop node --force --name orders-node-2"),
            "{described}"
        );
    }

    #[test]
    fn a_member_is_named_with_its_service_and_role() {
        assert_eq!(
            member(4, "orders-db-node-2", "replica").describe(),
            "postgres 'orders-db' (id 4) member 'orders-db-node-2' (replica)"
        );
        assert_eq!(standalone(7, "cache").describe(), "redis 'cache' (id 7)");
    }

    #[test]
    fn the_blocker_names_each_service_and_says_how_to_clear_it() {
        assert_eq!(hosted_services_blocker("w2", &[]), None);

        let members = hosted_services_blocker("w2", &[member(4, "orders-db-node-2", "replica")])
            .expect("a member blocks");
        assert!(members.contains("Node 'w2'"), "{members}");
        assert!(members.contains("member 'orders-db-node-2'"), "{members}");
        assert!(members.contains("Members tab"), "{members}");
        assert!(!members.contains("Delete the service"), "{members}");

        let services = hosted_services_blocker("w2", &[standalone(7, "cache")]).expect("blocks");
        assert!(services.contains("redis 'cache' (id 7)"), "{services}");
        assert!(services.contains("Delete the service"), "{services}");

        let both = hosted_services_blocker(
            "w2",
            &[
                member(4, "orders-db-node-2", "replica"),
                standalone(7, "cache"),
            ],
        )
        .expect("blocks");
        assert!(both.contains("Members tab") && both.contains("delete or recreate"));
    }

    #[test]
    fn a_long_list_is_cut_and_counted() {
        let hosted: Vec<_> = (1..=13)
            .map(|id| member(id, &format!("db-{id}"), "replica"))
            .collect();
        let described = describe_hosted(&hosted);
        assert!(described.contains("member 'db-10'"), "{described}");
        assert!(!described.contains("member 'db-11'"), "{described}");
        assert!(described.ends_with("and 3 more"), "{described}");
    }

    #[test]
    fn one_node_is_filtered_by_its_id_and_every_node_by_any() {
        let one = hosted_services_statement(Some(3));
        assert!(one.sql.contains("s.node_id = $1"), "{}", one.sql);
        assert!(one.sql.contains("m.node_id = $1"), "{}", one.sql);
        assert_eq!(one.values.map(|v| v.0.len()), Some(1));
        // A cluster service anchored on the node with a member there is
        // listed once, by its member.
        assert!(one.sql.contains("NOT EXISTS"), "{}", one.sql);

        let all = hosted_services_statement(None);
        assert!(all.sql.contains("s.node_id IS NOT NULL"), "{}", all.sql);
        assert!(all.sql.contains("m.node_id IS NOT NULL"), "{}", all.sql);
    }

    #[tokio::test]
    async fn every_node_s_services_are_grouped_by_node() {
        let mut other = standalone(9, "queue");
        other.node_id = 5;
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![
                row(&member(4, "orders-db-node-2", "replica")),
                row(&standalone(7, "cache")),
                row(&other),
            ]])
            .into_connection();

        let by_node = hosted_services_by_node(&db).await.expect("read");

        assert_eq!(by_node.get(&3).map(Vec::len), Some(2));
        assert_eq!(by_node.get(&5), Some(&vec![other]));
    }

    #[tokio::test]
    async fn a_database_error_is_returned() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
            .into_connection();

        let error = hosted_services_on(&db, 3).await.expect_err("fails");

        assert!(error.to_string().contains("connection reset"), "{error}");
    }
}
