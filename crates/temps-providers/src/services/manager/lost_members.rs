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
//! A member is **lost** once its node failed over (lost by `node_loss`'s
//! rule, judged now, *and* given up by the node failover, `failover_at`
//! set; a deleted node row counts too) and the monitor does not report it
//! as a healthy primary, or once the monitor has heard nothing from it for
//! [`MEMBER_SILENT_AFTER_SECS`] while failing its health checks. Missed
//! worker heartbeats alone never make it lost, and neither does anything
//! while the monitor hears it serving writes. Then:
//!
//! * [`ExternalServiceManager::drop_lost_cluster_members`], run by the health
//!   monitor, drops a member marked `unreachable` whose node is still lost
//!   from the monitor with `--force`, so the remaining members can elect a
//!   primary. The node failover already raised the alarm naming it;
//! * removing a lost member works while the monitor answers: it is never
//!   taken for the live primary, it does not count towards the two-member
//!   quorum it no longer provides, and its drop is forced.
//!
//! A dropped primary whose host comes back does not accept writes: cut off
//! from the monitor and its standbys, its keeper stops Postgres (the
//! `the_last_member_is_promoted_once_lost_members_are_force_dropped` Docker
//! test checks this).

use std::collections::{HashMap, HashSet};

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use temps_entities::{external_services, service_members};
use temps_providers_postgres::cluster_membership::MonitorDrop;
use tracing::{info, warn};

use crate::services::*;

/// How long the monitor must have heard nothing from a member failing its
/// health checks before it counts as lost: well past a restart or a brief
/// network blip, which pg_auto_failover itself rides out.
pub(crate) const MEMBER_SILENT_AFTER_SECS: i64 = 60;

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

/// Whether `member` is marked lost with its node: the node failover marks
/// a lost node's members `unreachable` (`mark_services_on_lost_node`), and
/// its recovery puts them back.
fn marked_lost(member: &service_members::Model) -> bool {
    member.status == MEMBER_STATUS_UNREACHABLE
}

/// The data members of a cluster to drop from its monitor: marked lost with
/// a node that still failed over (`lost_nodes`, read now, as the mark lags a
/// returning node; see [`failed_over_node`]), still listed by the monitor,
/// and not reported healthy by it (a member the monitor still reaches, a
/// serving primary above all, is never force-dropped).
pub(crate) fn members_to_drop(
    members: &[service_members::Model],
    lost_nodes: &HashSet<i32>,
    monitor: &[ClusterMemberHealth],
) -> Vec<LostClusterMember> {
    members
        .iter()
        .filter(|member| !is_role_monitor(&member.role) && marked_lost(member))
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
    /// It still counts towards the two data members a cluster needs to
    /// fail over: not lost, and listed by the monitor. A member the monitor
    /// answered without listing (dropped, its container gone) protects
    /// nothing. With the monitor unreadable, every member not lost counts.
    pub in_quorum: bool,
}

/// [`MemberStanding`] of `member` from one monitor read, `node_failed_over`
/// judged by its node now (see [`failed_over_node`]). Whether it is the
/// primary is the monitor's answer (a former primary the monitor replaced
/// is not), or with the monitor unreadable the stored role; a lost member
/// never is. A member the monitor reports as a healthy, recently heard
/// writer is not lost, whatever its node's heartbeat says: its worker's
/// agent may have stopped reporting while PostgreSQL keeps serving.
pub(crate) fn standing_of(
    member: &service_members::Model,
    node_failed_over: bool,
    health: &ClusterHealthReport,
) -> MemberStanding {
    let readable = health.monitor_error.is_none();
    let row = readable
        .then(|| monitor_row(member, &health.members))
        .flatten();
    let serving = row.is_some_and(crate::services::cluster_state::monitor_row_is_healthy_writer);
    let node_lost = node_failed_over && !serving;
    let lost = node_lost || row.is_some_and(monitor_lost_member);
    // Silence alone is not proof the member stopped being the writer: with
    // its node still up, a primary cut off from the monitor keeps taking
    // writes while a standby stays connected. Until its node failed over
    // or the monitor confirms another writer (`member_is_primary_in`), a
    // member reporting a primary state keeps the primary's protection, so
    // nothing force-drops it or deletes its container.
    MemberStanding {
        lost,
        live_primary: !node_lost && ExternalServiceManager::member_is_primary_in(health, member),
        in_quorum: !lost && (!readable || row.is_some()),
    }
}

/// How long one forced `pg_autoctl drop node` may take. A forced drop
/// does not wait for the member, so only a stuck monitor reaches this; the
/// sweep runs inline in the health check and must not hold it up.
pub(crate) const MONITOR_DROP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long one drop may take with the sweep's `deadline` at hand: up to
/// [`MONITOR_DROP_TIMEOUT`], `None` once under a second is left.
pub(crate) fn drop_attempt_within(
    deadline: tokio::time::Instant,
    now: tokio::time::Instant,
) -> Option<std::time::Duration> {
    let left = deadline.saturating_duration_since(now);
    (left >= std::time::Duration::from_secs(1)).then(|| left.min(MONITOR_DROP_TIMEOUT))
}

/// Run one monitor drop within `deadline`: its error, or a timeout, as the
/// reason it failed.
pub(crate) async fn bounded_drop<F>(deadline: std::time::Duration, drop: F) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), ExternalServiceError>>,
{
    match tokio::time::timeout(deadline, drop).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(format!(
            "pg_autoctl drop node did not finish within {}s",
            deadline.as_secs()
        )),
    }
}

/// Of `selected`, the members whose rows `current` still holds unchanged
/// (same id, node and container name) and still marked lost. One removed
/// while the monitor was read, perhaps replaced under the same name on a
/// healthy node, or whose node came back, is not dropped: the drop names a
/// registration, not a row.
pub(crate) fn still_selected(
    selected: Vec<LostClusterMember>,
    current: &[service_members::Model],
) -> Vec<LostClusterMember> {
    selected
        .into_iter()
        .filter(|lost| {
            current.iter().any(|row| {
                row.id == lost.member_id
                    && row.node_id == Some(lost.node_id)
                    && row.container_name == lost.container_name
                    && marked_lost(row)
            })
        })
        .collect()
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

/// Whether `node` (`None`: its row no longer exists) failed over: lost by
/// `node_loss`'s rule now, and given up by the node failover
/// (`failover_at`, set once the grace period passed and cleared only by a
/// heartbeat). A node that only missed heartbeats, or that is offline
/// without a failover, has not: its members may still be serving.
pub(crate) fn failed_over_node(
    node: Option<&temps_entities::nodes::Model>,
    now: chrono::DateTime<chrono::Utc>,
    watching_since: chrono::DateTime<chrono::Utc>,
) -> bool {
    match node {
        None => true,
        Some(node) => {
            node.failover_at.is_some()
                && super::node_loss::lost_node_of(node, now, watching_since).is_some()
        }
    }
}

impl ExternalServiceManager {
    /// The nodes among `node_ids` that failed over (see
    /// [`failed_over_node`]), in one query.
    pub(crate) async fn failed_over_nodes(
        &self,
        node_ids: impl IntoIterator<Item = i32>,
    ) -> Result<HashSet<i32>, ExternalServiceError> {
        let ids: std::collections::BTreeSet<i32> = node_ids.into_iter().collect();
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let now = chrono::Utc::now();
        let watching_since = temps_core::node_liveness::process_watching_since();
        let found: HashMap<i32, temps_entities::nodes::Model> =
            temps_entities::nodes::Entity::find()
                .filter(temps_entities::nodes::Column::Id.is_in(ids.iter().copied()))
                .all(self.db.as_ref())
                .await?
                .into_iter()
                .map(|node| (node.id, node))
                .collect();
        Ok(ids
            .into_iter()
            .filter(|id| failed_over_node(found.get(id), now, watching_since))
            .collect())
    }

    /// [`MemberStanding`] of `member` of cluster `service`: one nodes query
    /// for a member on a worker, and one monitor read.
    pub(crate) async fn member_standing(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
    ) -> Result<MemberStanding, ExternalServiceError> {
        let node_failed_over = match member.node_id {
            Some(node_id) => self.failed_over_nodes([node_id]).await?.contains(&node_id),
            None => false,
        };
        let health = self.cluster_health(service).await;
        Ok(standing_of(member, node_failed_over, &health))
    }

    /// [`MemberStanding`] of every data member among `members`, by member
    /// id, from the monitor read `health`: one nodes query.
    pub(crate) async fn cluster_standings(
        &self,
        members: &[service_members::Model],
        health: &ClusterHealthReport,
    ) -> Result<HashMap<i32, MemberStanding>, ExternalServiceError> {
        let data_members: Vec<&service_members::Model> = members
            .iter()
            .filter(|m| !is_role_monitor(&m.role))
            .collect();
        let failed_over = self
            .failed_over_nodes(data_members.iter().filter_map(|m| m.node_id))
            .await?;
        Ok(data_members
            .into_iter()
            .map(|member| {
                let node_failed_over = member.node_id.is_some_and(|id| failed_over.contains(&id));
                (member.id, standing_of(member, node_failed_over, health))
            })
            .collect())
    }

    /// The node of `member`, read once: lost by `node_loss`'s rule (where its
    /// container cannot be reached), and whether it failed over (see
    /// [`failed_over_node`]). Both come from the same row, so a node that
    /// recovers mid-removal is never judged two ways.
    pub(crate) async fn member_node_state(
        &self,
        member: &service_members::Model,
    ) -> Result<(Option<super::node_loss::LostNode>, bool), ExternalServiceError> {
        let Some(node_id) = member.node_id else {
            return Ok((None, false));
        };
        let node = temps_entities::nodes::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?;
        let now = chrono::Utc::now();
        let watching_since = temps_core::node_liveness::process_watching_since();
        let lost = match &node {
            Some(node) => super::node_loss::lost_node_of(node, now, watching_since),
            None => Some(super::node_loss::LostNode {
                node_id,
                node_name: format!("node-{node_id}"),
            }),
        };
        Ok((lost, failed_over_node(node.as_ref(), now, watching_since)))
    }

    /// The nodes among `members`' that failed over now (see
    /// [`failed_over_node`]).
    async fn lost_node_ids<'a>(
        &self,
        members: impl Iterator<Item = &'a service_members::Model>,
    ) -> Result<HashSet<i32>, ExternalServiceError> {
        self.failed_over_nodes(members.filter_map(|m| m.node_id))
            .await
    }

    /// Drop from the monitor, with `--force`, every data member of running
    /// cluster `service` marked lost with a node that is still lost and that
    /// the monitor still lists, so the remaining members can elect a
    /// primary. The row stays, so the console shows the member as lost
    /// until it is removed and replaced.
    ///
    /// Cost when nothing is lost: one members query. The nodes are read only
    /// for members marked lost, and the monitor only when one's node is still
    /// lost; both are read again after the monitor, with the rows, so a node
    /// that came back or a member removed meanwhile is left alone.
    pub async fn drop_lost_cluster_members(
        &self,
        service: &external_services::Model,
        budget: std::time::Duration,
    ) -> Result<LostMemberSweep, ExternalServiceError> {
        let deadline = tokio::time::Instant::now() + budget;
        if service.topology != "cluster" || service.status != "running" {
            return Ok(LostMemberSweep::default());
        }
        let members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service.id))
            .all(self.db.as_ref())
            .await?;
        let marked: Vec<&service_members::Model> = members
            .iter()
            .filter(|m| !is_role_monitor(&m.role) && marked_lost(m))
            .collect();
        if marked.is_empty() {
            return Ok(LostMemberSweep::default());
        }
        let lost_nodes = self.lost_node_ids(marked.iter().copied()).await?;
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
        let mut sweep = LostMemberSweep::default();
        let selected = members_to_drop(&members, &lost_nodes, &health.members);
        if selected.is_empty() {
            return Ok(sweep);
        }
        // A node that came back while the monitor was read is not dropped,
        // nor a member removed meanwhile: its name may already be reused.
        let current = service_members::Entity::find()
            .filter(service_members::Column::Id.is_in(selected.iter().map(|m| m.member_id)))
            .all(self.db.as_ref())
            .await?;
        let still_lost = self.lost_node_ids(current.iter()).await?;
        let selected: Vec<LostClusterMember> = still_selected(selected, &current)
            .into_iter()
            .filter(|lost| still_lost.contains(&lost.node_id))
            .collect();
        for lost in selected {
            // Whatever this sweep has no time left for is reported as not
            // attempted, beside the failures already recorded, and retried
            // on the next check.
            let Some(attempt) = drop_attempt_within(deadline, tokio::time::Instant::now()) else {
                sweep.failed.push((
                    lost,
                    format!(
                        "not attempted: the sweep's {}s budget ran out",
                        budget.as_secs()
                    ),
                ));
                continue;
            };
            match bounded_drop(
                attempt,
                self.drop_node_from_monitor(service.id, &lost.monitor_name, MonitorDrop::Force),
            )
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
                    sweep.failed.push((lost, error));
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
    use chrono::Utc;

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

    /// A member the node failover marked lost (`unreachable`).
    fn marked_on_node(ordinal: i32, node_id: i32) -> service_members::Model {
        let mut member = on_node(ordinal, node_id);
        member.status = MEMBER_STATUS_UNREACHABLE.to_string();
        member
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
            standing_of(&member, true, &dead),
            MemberStanding {
                lost: true,
                live_primary: false,
                in_quorum: false
            }
        );
        // CodeRabbit on #2306: silent to the monitor with its node still up,
        // it may be a primary cut off from the monitor only, still writing
        // with a standby attached: lost, yet still protected as the primary.
        assert_eq!(
            standing_of(&member, false, &dead),
            MemberStanding {
                lost: true,
                live_primary: true,
                in_quorum: false
            }
        );
        // Once the monitor confirms another writer, it is a former primary.
        let mut promoted = row("postgres-ha-2", 1, 0);
        promoted.reported_state = "wait_primary".to_string();
        promoted.goal_state = "wait_primary".to_string();
        let replaced = report(vec![row("postgres-ha-1", 0, 300), promoted], None);
        assert!(!standing_of(&member, false, &replaced).live_primary);

        let mut live_row = row("postgres-ha-1", 1, 0);
        live_row.goal_state = "primary".to_string();
        let live = report(vec![live_row], None);
        assert_eq!(
            standing_of(&member, false, &live),
            MemberStanding {
                lost: false,
                live_primary: true,
                in_quorum: true
            }
        );
        // Greptile on #2306: its node failed over, yet the monitor hears it
        // serving writes (its worker's agent stopped reporting, PostgreSQL
        // did not): still the protected primary, never lost or dropped.
        assert_eq!(
            standing_of(&member, true, &live),
            MemberStanding {
                lost: false,
                live_primary: true,
                in_quorum: true
            }
        );
        assert!(
            members_to_drop(
                &[marked_on_node(1, 11)],
                &HashSet::from([11]),
                &live.members
            )
            .is_empty(),
            "a healthy primary is never force-dropped"
        );
        // Its node failed over and the monitor no longer hears it write
        // (stale, failing, or unreadable): lost.
        for gone in [
            report(vec![row("postgres-ha-1", 1, 45)], None),
            report(vec![row("postgres-ha-1", 0, 5)], None),
            report(Vec::new(), Some("connection refused")),
        ] {
            assert_eq!(
                standing_of(&member, true, &gone),
                MemberStanding {
                    lost: true,
                    live_primary: false,
                    in_quorum: false
                }
            );
        }
        // Just failing checks (a restart, a brief network fault): not lost,
        // and still the primary, so its removal stays refused.
        let blip = report(vec![row("postgres-ha-1", 0, 10)], None);
        assert_eq!(
            standing_of(&member, false, &blip),
            MemberStanding {
                lost: false,
                live_primary: true,
                in_quorum: true
            }
        );
    }

    /// CodeRabbit on #2306: a sweep never outlives its budget, and what it
    /// has no time left for is reported, not silently skipped.
    #[test]
    fn each_drop_fits_in_what_is_left_of_the_sweep() {
        let now = tokio::time::Instant::now();
        let secs = std::time::Duration::from_secs;
        assert_eq!(
            drop_attempt_within(now + secs(90), now),
            Some(MONITOR_DROP_TIMEOUT)
        );
        assert_eq!(drop_attempt_within(now + secs(12), now), Some(secs(12)));
        assert_eq!(drop_attempt_within(now + secs(90), now + secs(90)), None);
        assert_eq!(
            drop_attempt_within(now + secs(1) / 2, now),
            None,
            "no attempt with under a second left"
        );
    }

    /// Greptile on #2306: missed worker heartbeats are not a failover. A node
    /// counts only once the node failover gave it up (`failover_at`) and it
    /// is still lost; a deleted node row counts too.
    #[test]
    fn only_a_node_given_up_by_the_failover_makes_its_members_lost() {
        let now = Utc::now();
        let watching_since = now - chrono::Duration::hours(1);
        let node = |status: &str, failover: bool| {
            let mut node = crate::services::test_support::nodes_test_model(11);
            node.status = status.to_string();
            node.last_heartbeat = Some(now - chrono::Duration::minutes(10));
            node.failover_at = failover.then_some(now);
            node
        };
        assert!(!failed_over_node(
            Some(&node("offline", false)),
            now,
            watching_since
        ));
        assert!(failed_over_node(
            Some(&node("offline", true)),
            now,
            watching_since
        ));
        assert!(failed_over_node(
            Some(&node("drained", true)),
            now,
            watching_since
        ));
        // Back online: the failover no longer stands.
        assert!(!failed_over_node(
            Some(&node("active", true)),
            now,
            watching_since
        ));
        assert!(failed_over_node(None, now, watching_since));
    }

    /// A member the monitor answered without listing (dropped by the sweep,
    /// its node back online since) protects nothing: it is out of the
    /// quorum, so its removal is never refused for it.
    #[test]
    fn a_member_the_monitor_no_longer_lists_is_out_of_the_quorum() {
        let member = on_node(1, 11);
        let without_it = report(vec![row("postgres-ha-2", 1, 0)], None);
        assert_eq!(
            standing_of(&member, false, &without_it),
            MemberStanding {
                lost: false,
                live_primary: false,
                in_quorum: false
            }
        );
    }

    /// A stuck monitor does not hold the health check: the drop gives up at
    /// its deadline with a reason, and a finished drop passes through.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_drop_gives_up_at_its_deadline() {
        let deadline = std::time::Duration::from_secs(30);
        let stuck = bounded_drop(
            deadline,
            std::future::pending::<Result<(), ExternalServiceError>>(),
        )
        .await;
        assert_eq!(
            stuck,
            Err("pg_autoctl drop node did not finish within 30s".to_string())
        );
        assert_eq!(bounded_drop(deadline, async { Ok(()) }).await, Ok(()));
        let refused = bounded_drop(deadline, async {
            Err(ExternalServiceError::InternalError {
                reason: "monitor refused".to_string(),
            })
        })
        .await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.contains("monitor refused")),
            "{refused:?}"
        );
    }

    /// A member removed while the monitor was read, or replaced under the
    /// same name on another node, is not dropped.
    #[test]
    fn a_member_removed_or_replaced_meanwhile_is_not_dropped() {
        let original = marked_on_node(1, 11);
        let selected = vec![LostClusterMember {
            member_id: original.id,
            container_name: original.container_name.clone(),
            node_id: 11,
            monitor_name: original.container_name.clone(),
        }];
        assert_eq!(
            still_selected(selected.clone(), std::slice::from_ref(&original)).len(),
            1
        );
        // Removed: no row.
        assert!(still_selected(selected.clone(), &[]).is_empty());
        // Replaced: same name, new row on a healthy node.
        let mut replacement = on_node(1, 12);
        replacement.id = original.id + 100;
        assert!(still_selected(selected.clone(), &[replacement]).is_empty());
        // Its node came back: the recovery put it back to running.
        let mut recovered = original.clone();
        recovered.status = "running".to_string();
        assert!(still_selected(selected, &[recovered]).is_empty());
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
                live_primary: true,
                in_quorum: true
            }
        );
        assert_eq!(
            standing_of(&primary, true, &down),
            MemberStanding {
                lost: true,
                live_primary: false,
                in_quorum: false
            }
        );
    }

    /// The reported sequence: the members on lost nodes 11 and 12 are
    /// dropped, the one on node 13 and the monitor are not.
    #[test]
    fn members_on_lost_nodes_the_monitor_cannot_reach_are_dropped() {
        let members = vec![
            cluster_member(0, "monitor", "running"),
            marked_on_node(1, 11),
            marked_on_node(2, 12),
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
        let members = vec![
            marked_on_node(1, 11),
            marked_on_node(2, 11),
            marked_on_node(3, 11),
        ];
        let monitor = vec![row("postgres-ha-2", 1, 0), row("node-3", 0, 300)];
        let dropped = members_to_drop(&members, &HashSet::from([11]), &monitor);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].container_name, "postgres-ha-3");
        assert_eq!(dropped[0].monitor_name, "node-3");

        assert!(members_to_drop(&members, &HashSet::new(), &monitor).is_empty());
    }

    /// Only a member the node failover marked lost is dropped: an offline
    /// node still inside its failover grace period, whose members are not
    /// marked yet, keeps its registrations.
    #[test]
    fn a_member_not_yet_marked_lost_is_not_dropped() {
        let members = vec![on_node(1, 11)];
        let monitor = vec![row("postgres-ha-1", 0, 300)];
        assert!(members_to_drop(&members, &HashSet::from([11]), &monitor).is_empty());
    }
}
