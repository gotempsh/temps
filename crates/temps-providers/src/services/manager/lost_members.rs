// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! PostgreSQL HA members lost with their host (F-ha-11, F-ha-12).
//!
//! pg_auto_failover keeps every registered data member in its failover
//! decisions: before it promotes a standby it waits for each candidate to
//! report its WAL position (`report_lsn`). A member whose host was deleted
//! never reports, and it still reads as the `primary` it last was. With one
//! such member the cluster fails over once; with two, it never elects a
//! primary again until they are dropped from the monitor, and a plain
//! `pg_autoctl drop node` waits for a confirmation a lost member never sends.
//!
//! So a member is **lost** once Temps has given its node up (offline past the
//! failover grace period, its workloads already moved: `failover_at` set) or
//! the monitor has heard nothing from it for [`MEMBER_SILENT_AFTER_SECS`]
//! while failing its health checks. Then:
//!
//! * [`ExternalServiceManager::drop_lost_cluster_members`], run by the health
//!   monitor, drops a member whose node is confirmed lost from the monitor
//!   with `--force`, so the remaining members can elect a primary, and the
//!   caller raises a [`temps_alarms`] alarm naming it;
//! * removing a lost member always works: it is never taken for the live
//!   primary, it does not count towards the two-member quorum it no longer
//!   provides, and its drop is forced.
//!
//! A dropped primary whose host comes back does not accept writes: cut off
//! from the monitor and its standbys, its keeper stops Postgres (the
//! `the_last_member_is_promoted_once_lost_members_are_force_dropped` Docker
//! test checks this).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use temps_entities::{external_services, nodes, service_members};
use temps_providers_postgres::cluster_membership::MonitorDrop;
use tracing::{info, warn};

use crate::services::*;

/// How long the monitor must have heard nothing from a member failing its
/// health checks before it counts as lost: well past a restart or a brief
/// network blip, which pg_auto_failover itself rides out.
pub(crate) const MEMBER_SILENT_AFTER_SECS: i64 = 60;

/// Whether Temps has given a node up: offline, and past the failover grace
/// period that moved its workloads elsewhere.
pub(crate) fn node_confirmed_lost(status: &str, failover_at: Option<DateTime<Utc>>) -> bool {
    status == "offline" && failover_at.is_some()
}

/// Whether the monitor has stopped hearing from a member: its health checks
/// fail (`health` 0) and it has not reported for
/// [`MEMBER_SILENT_AFTER_SECS`].
pub(crate) fn monitor_lost_member(health: &ClusterMemberHealth) -> bool {
    health.health == 0 && health.seconds_since_report >= MEMBER_SILENT_AFTER_SECS
}

/// The monitor's row for `member`, registered under its container name or,
/// for clusters created before members were named after their container,
/// as `node-<ordinal>`.
pub(crate) fn monitor_row<'a>(
    member: &service_members::Model,
    monitor: &'a [ClusterMemberHealth],
) -> Option<&'a ClusterMemberHealth> {
    let legacy = format!("node-{}", member.ordinal);
    monitor
        .iter()
        .find(|row| row.nodename == member.container_name)
        .or_else(|| monitor.iter().find(|row| row.nodename == legacy))
}

/// A data member lost with its node that the monitor still lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostClusterMember {
    pub member_id: i32,
    pub container_name: String,
    pub node_id: i32,
    /// The name the monitor lists it under.
    pub monitor_name: String,
}

/// The data members of a cluster to drop from its monitor: on a node in
/// `lost_nodes`, still listed by the monitor, and not reported healthy by
/// it (a node Temps lost track of whose member the monitor still reaches is
/// left alone).
pub(crate) fn members_to_drop(
    members: &[service_members::Model],
    lost_nodes: &HashSet<i32>,
    monitor: &[ClusterMemberHealth],
) -> Vec<LostClusterMember> {
    members
        .iter()
        .filter(|member| !is_role_monitor(&member.role))
        .filter_map(|member| {
            let node_id = member.node_id.filter(|id| lost_nodes.contains(id))?;
            let row = monitor_row(member, monitor).filter(|row| row.health != 1)?;
            Some(LostClusterMember {
                member_id: member.id,
                container_name: member.container_name.clone(),
                node_id,
                monitor_name: row.nodename.clone(),
            })
        })
        .collect()
}

/// What removing or promoting a data member needs to know about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemberStanding {
    /// Lost with its node, or silent to the monitor (see the module docs).
    pub lost: bool,
    /// The writable primary right now. Never a lost member, whatever it
    /// last reported.
    pub live_primary: bool,
}

/// [`MemberStanding`] of `member` from one monitor read. With the monitor
/// unreadable only Temps' own view is left: a member on a confirmed-lost
/// node is lost, and otherwise the stored role decides whether it may be
/// the primary.
pub(crate) fn standing_of(
    member: &service_members::Model,
    node_lost: bool,
    health: &ClusterHealthReport,
) -> MemberStanding {
    if health.monitor_error.is_some() {
        return MemberStanding {
            lost: node_lost,
            live_primary: !node_lost && is_role_primary(&member.role),
        };
    }
    let row = monitor_row(member, &health.members);
    let lost = node_lost || row.is_some_and(monitor_lost_member);
    // A failed health check alone is not proof the member stopped being the
    // writer: until it counts as lost, a member reporting a primary state
    // keeps the primary's protection.
    MemberStanding {
        lost,
        live_primary: !lost
            && row.is_some_and(|row| live_state_is_writable_primary(Some(&row.reported_state))),
    }
}

/// What one sweep of a cluster's lost members did.
#[derive(Debug, Default)]
pub struct LostMemberSweep {
    /// Dropped from the monitor this time.
    pub dropped: Vec<LostClusterMember>,
    /// Still listed: the drop failed, with why.
    pub failed: Vec<(LostClusterMember, String)>,
    /// The monitor could not be read, so nothing was decided.
    pub monitor_error: Option<String>,
}

impl ExternalServiceManager {
    /// The ids among `node_ids` of nodes Temps has given up
    /// ([`node_confirmed_lost`]). One query; none for an empty set.
    pub(crate) async fn confirmed_lost_nodes(
        &self,
        node_ids: impl IntoIterator<Item = i32>,
    ) -> Result<HashSet<i32>, ExternalServiceError> {
        let node_ids: HashSet<i32> = node_ids.into_iter().collect();
        if node_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let rows: Vec<(i32, String, Option<DateTime<Utc>>)> = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .column(nodes::Column::Status)
            .column(nodes::Column::FailoverAt)
            .filter(nodes::Column::Id.is_in(node_ids))
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        Ok(rows
            .into_iter()
            .filter(|(_, status, failover_at)| node_confirmed_lost(status, *failover_at))
            .map(|(id, _, _)| id)
            .collect())
    }

    /// [`MemberStanding`] of `member` of cluster `service`: one nodes query
    /// for a member on a worker, and one monitor read.
    pub(crate) async fn member_standing(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
    ) -> Result<MemberStanding, ExternalServiceError> {
        let node_lost = match member.node_id {
            Some(node_id) => self
                .confirmed_lost_nodes([node_id])
                .await?
                .contains(&node_id),
            None => false,
        };
        let health = self.cluster_health(service).await;
        Ok(standing_of(member, node_lost, &health))
    }

    /// Drop from the monitor, with `--force`, every data member of running
    /// cluster `service` whose node is confirmed lost and that the monitor
    /// still lists, so the remaining members can elect a primary. The row
    /// stays, so the console shows the member as lost until it is removed
    /// and replaced.
    ///
    /// Cost when nothing is lost: one members query and, when members run on
    /// workers, one nodes query. The monitor is read only when a node is
    /// lost, and the lost nodes are read again after it, so one that came
    /// back meanwhile is left alone.
    pub async fn drop_lost_cluster_members(
        &self,
        service: &external_services::Model,
    ) -> Result<LostMemberSweep, ExternalServiceError> {
        if service.topology != "cluster" || service.status != "running" {
            return Ok(LostMemberSweep::default());
        }
        let members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service.id))
            .all(self.db.as_ref())
            .await?;
        let lost_nodes = self
            .confirmed_lost_nodes(
                members
                    .iter()
                    .filter(|m| !is_role_monitor(&m.role))
                    .filter_map(|m| m.node_id),
            )
            .await?;
        if lost_nodes.is_empty() {
            return Ok(LostMemberSweep::default());
        }
        let health = self.cluster_health(service).await;
        if let Some(error) = health.monitor_error {
            return Ok(LostMemberSweep {
                monitor_error: Some(error),
                ..LostMemberSweep::default()
            });
        }
        // A node that came back while the monitor was read is not dropped:
        // only nodes still lost after the read are.
        let still_lost = self
            .confirmed_lost_nodes(lost_nodes.iter().copied())
            .await?;
        let lost_nodes: HashSet<i32> = lost_nodes.intersection(&still_lost).copied().collect();
        let mut sweep = LostMemberSweep::default();
        for lost in members_to_drop(&members, &lost_nodes, &health.members) {
            match self
                .drop_node_from_monitor(service.id, &lost.monitor_name, MonitorDrop::Force)
                .await
            {
                Ok(()) => {
                    warn!(
                        service_id = service.id,
                        member_id = lost.member_id,
                        node_id = lost.node_id,
                        member = %lost.container_name,
                        "Dropped a cluster member lost with its node from the pg_auto_failover \
                         monitor, so the remaining members can elect a primary; remove it and \
                         add a replica on another node to restore the cluster's redundancy"
                    );
                    sweep.dropped.push(lost);
                }
                Err(error) => {
                    warn!(
                        service_id = service.id,
                        member_id = lost.member_id,
                        node_id = lost.node_id,
                        member = %lost.container_name,
                        error = %error,
                        "Could not drop a cluster member lost with its node from the monitor; \
                         retrying on the next health check"
                    );
                    sweep.failed.push((lost, error.to_string()));
                }
            }
        }
        if !sweep.dropped.is_empty() {
            info!(
                service_id = service.id,
                dropped = sweep.dropped.len(),
                "Dropped lost members from the cluster's monitor"
            );
        }
        Ok(sweep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::cluster_member;

    fn row(name: &str, health: i32, seconds_since_report: i64) -> ClusterMemberHealth {
        ClusterMemberHealth {
            nodename: name.to_string(),
            nodehost: name.to_string(),
            nodeport: 5432,
            reported_state: "primary".to_string(),
            goal_state: "demoted".to_string(),
            health,
            seconds_since_report,
            candidate_priority: 50,
            replication_quorum: true,
            sync_state: None,
            replay_lag_ms: None,
        }
    }

    fn on_node(ordinal: i32, node_id: i32) -> service_members::Model {
        let mut member = cluster_member(ordinal, "replica", "running");
        member.node_id = Some(node_id);
        member
    }

    #[test]
    fn a_node_is_lost_only_once_it_outlasted_the_failover_grace_period() {
        assert!(node_confirmed_lost("offline", Some(Utc::now())));
        assert!(
            !node_confirmed_lost("offline", None),
            "offline, not yet given up"
        );
        assert!(!node_confirmed_lost("active", Some(Utc::now())));
        assert!(!node_confirmed_lost("draining", None));
    }

    #[test]
    fn the_monitor_loses_a_member_after_a_minute_of_failed_checks() {
        assert!(monitor_lost_member(&row("a", 0, 60)));
        assert!(!monitor_lost_member(&row("a", 0, 59)), "a restart");
        assert!(!monitor_lost_member(&row("a", 1, 600)), "healthy, idle");
        assert!(
            !monitor_lost_member(&row("a", -1, 600)),
            "never checked yet"
        );
    }

    fn report(
        members: Vec<ClusterMemberHealth>,
        monitor_error: Option<&str>,
    ) -> ClusterHealthReport {
        ClusterHealthReport {
            configured_standbys: 1,
            down_members: Vec::new(),
            checked_at: Utc::now(),
            monitor_response_ms: 5,
            members,
            monitor_error: monitor_error.map(str::to_string),
        }
    }

    /// F-ha-11: the dead old primary still reads `primary` in the monitor.
    /// It is lost, never the live primary, so its removal is not refused.
    #[test]
    fn a_dead_primary_is_lost_not_the_live_primary() {
        let member = on_node(1, 11);
        let dead = report(vec![row("postgres-ha-1", 0, 300)], None);
        assert_eq!(
            standing_of(&member, false, &dead),
            MemberStanding {
                lost: true,
                live_primary: false
            }
        );

        let mut live_row = row("postgres-ha-1", 1, 0);
        live_row.goal_state = "primary".to_string();
        let live = report(vec![live_row], None);
        assert_eq!(
            standing_of(&member, false, &live),
            MemberStanding {
                lost: false,
                live_primary: true
            }
        );
        // Its node given up: lost, whatever the monitor last heard.
        assert_eq!(
            standing_of(&member, true, &live),
            MemberStanding {
                lost: true,
                live_primary: false
            }
        );
        // Just failing checks (a restart, a brief network fault): not lost,
        // and still the primary, so its removal stays refused.
        let blip = report(vec![row("postgres-ha-1", 0, 10)], None);
        assert_eq!(
            standing_of(&member, false, &blip),
            MemberStanding {
                lost: false,
                live_primary: true
            }
        );
    }

    /// With the monitor unreadable, only a confirmed-lost node decides; the
    /// stored role guards the rest, as before.
    #[test]
    fn an_unreadable_monitor_leaves_only_the_nodes_verdict() {
        let mut primary = on_node(1, 11);
        primary.role = "primary".to_string();
        let down = report(Vec::new(), Some("connection refused"));
        assert_eq!(
            standing_of(&primary, false, &down),
            MemberStanding {
                lost: false,
                live_primary: true
            }
        );
        assert_eq!(
            standing_of(&primary, true, &down),
            MemberStanding {
                lost: true,
                live_primary: false
            }
        );
    }

    /// The reported sequence: the members on lost nodes 11 and 12 are
    /// dropped, the one on node 13 and the monitor are not.
    #[test]
    fn members_on_lost_nodes_the_monitor_cannot_reach_are_dropped() {
        let members = vec![
            cluster_member(0, "monitor", "running"),
            on_node(1, 11),
            on_node(2, 12),
            on_node(3, 13),
        ];
        let monitor = vec![
            row("postgres-ha-1", 0, 900),
            row("postgres-ha-2", 0, 120),
            row("postgres-ha-3", 1, 0),
        ];
        let lost = HashSet::from([11, 12]);
        let dropped = members_to_drop(&members, &lost, &monitor);
        assert_eq!(
            dropped
                .iter()
                .map(|m| (m.container_name.as_str(), m.node_id))
                .collect::<Vec<_>>(),
            vec![("postgres-ha-1", 11), ("postgres-ha-2", 12)]
        );
    }

    /// A member the monitor already forgot, or still reaches, is not dropped;
    /// one registered under the legacy `node-N` name is dropped by that name.
    #[test]
    fn only_listed_unreachable_members_are_dropped_by_the_name_they_are_listed_under() {
        let members = vec![on_node(1, 11), on_node(2, 11), on_node(3, 11)];
        let monitor = vec![row("postgres-ha-2", 1, 0), row("node-3", 0, 300)];
        let dropped = members_to_drop(&members, &HashSet::from([11]), &monitor);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].container_name, "postgres-ha-3");
        assert_eq!(dropped[0].monitor_name, "node-3");

        assert!(members_to_drop(&members, &HashSet::new(), &monitor).is_empty());
    }
}
