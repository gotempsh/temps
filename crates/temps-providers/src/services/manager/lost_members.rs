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
//!   primary, but only while none is a writable primary (F-ha-18): a lost
//!   member left registered rejoins by itself when its node returns, a
//!   dropped one never does. The drop is recorded on the member's row, and
//!   its node's recovery leaves a dropped member marked lost. The node
//!   failover already raised the alarm naming it;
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

/// Whether the monitor hears a writable primary now: a fresh, healthy row
/// (see [`monitor_row_is_fresh`]) in a primary state (`single`, `primary`,
/// `wait_primary`, ...). Such a cluster has nothing left to elect.
///
/// [`monitor_row_is_fresh`]: crate::services::cluster_state::monitor_row_is_fresh
pub(crate) fn monitor_has_live_writer(monitor: &[ClusterMemberHealth]) -> bool {
    monitor.iter().any(|row| {
        crate::services::cluster_state::monitor_row_is_fresh(row)
            && crate::services::cluster_state::live_state_is_writable_primary(Some(
                &row.reported_state,
            ))
    })
}

/// The data members of a cluster to drop from its monitor: marked lost with
/// a node that still failed over (`lost_nodes`, read now, as the mark lags a
/// returning node; see [`failed_over_node`]), so lost by the one rule
/// ([`lost_with_its_node`]: the monitor does not vouch for it), and still
/// listed by the monitor. A forced drop cannot be undone, so on top of that
/// rule a member whose PostgreSQL the monitor's check still reaches
/// (health 1, even with its keeper silent) is never force-dropped: a
/// serving primary above all.
///
/// None at all while the monitor hears a writable primary
/// ([`monitor_has_live_writer`], F-ha-18): the drop exists so the remaining
/// members can elect one, and with one serving there is nothing to elect.
/// A lost member left registered rejoins by itself when its node returns:
/// pg_auto_failover assigns it `demoted` and then `catchingup`, rewinding a
/// former primary's diverged WAL, while a dropped one can never rejoin. If
/// the writer is lost later, the next sweep finds none and drops then.
///
/// A member whose keeper still reports to the monitor is never dropped
/// either: see the unwritable-primary failover (F-ha-20), which handles a
/// primary that reports but takes no writes and defers to this sweep once
/// its keeper goes quiet.
///
/// [`lost_with_its_node`]: crate::services::cluster_state::lost_with_its_node
pub(crate) fn members_to_drop(
    members: &[service_members::Model],
    lost_nodes: &HashSet<i32>,
    monitor: &[ClusterMemberHealth],
) -> Vec<LostClusterMember> {
    if monitor_has_live_writer(monitor) {
        return Vec::new();
    }
    members
        .iter()
        .filter(|member| !is_role_monitor(&member.role) && marked_lost(member))
        .filter_map(|member| {
            let node_id = member.node_id.filter(|id| lost_nodes.contains(id))?;
            let row = monitor_row(member, monitor).filter(|row| {
                crate::services::cluster_state::lost_with_its_node(
                    true,
                    crate::services::cluster_state::monitor_row_is_fresh(row),
                ) && row.health != 1
                    // Its keeper still reports, so it is not lost to
                    // pg_auto_failover (it reports its WAL position and
                    // blocks no election). A primary like that taking no
                    // writes is the unwritable-primary failover's to
                    // handle (F-ha-20), which leaves it able to rejoin; a
                    // forced drop never would. The two never both act:
                    // that failover holds once the keeper stops reporting.
                    && !crate::services::cluster_state::keeper_reports(row)
            })?;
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
/// never is. A member the monitor reports as healthy and recently heard is
/// not lost, whatever its node's heartbeat says: its worker's agent may
/// have stopped reporting while PostgreSQL keeps serving.
pub(crate) fn standing_of(
    member: &service_members::Model,
    node_failed_over: bool,
    health: &ClusterHealthReport,
) -> MemberStanding {
    let readable = health.monitor_error.is_none();
    let row = readable
        .then(|| monitor_row(member, &health.members))
        .flatten();
    // One predicate for "the monitor vouches for it": a fresh, healthy row
    // (a primary or a standby), whatever its worker's heartbeat says.
    let serving = row.is_some_and(crate::services::cluster_state::monitor_row_is_fresh);
    let node_lost = crate::services::cluster_state::lost_with_its_node(node_failed_over, serving);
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

/// How long recording a drop on the member's row may take, on its own
/// bound rather than the drop's: within the health monitor's grace past the
/// sweep budget.
pub(crate) const MARK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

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

/// `lost` if it is still to be dropped given its row `current`, the nodes
/// that failed over and the monitor's rows, all read again: the same row,
/// still marked, its node still failed over, and still listed and not
/// healthy (see [`members_to_drop`]). The monitor name is taken fresh.
pub(crate) fn rechecked(
    lost: LostClusterMember,
    current: &service_members::Model,
    failed_over: &HashSet<i32>,
    monitor: &[ClusterMemberHealth],
) -> Option<LostClusterMember> {
    let current = std::slice::from_ref(current);
    let lost = still_selected(vec![lost], current).pop()?;
    members_to_drop(current, failed_over, monitor)
        .into_iter()
        .find(|fresh| fresh.member_id == lost.member_id && fresh.node_id == lost.node_id)
}

/// Force-drop each of `selected` within the sweep's `deadline`, checking
/// it again with `recheck` right before its own drop: one that recovered
/// while an earlier drop ran is skipped. What there is no time left for,
/// or that cannot be checked, is recorded as failed, beside the failures
/// already recorded, and retried on the next health check.
///
/// Each drop is recorded on the member's row with `mark` *before* it runs,
/// under its own [`MARK_TIMEOUT`] (F-ha-18): a member dropped without the
/// record would be put back to `running` when its node returns, so a
/// record that fails or times out calls the drop off (retried on the next
/// health check). The member is checked again only after its record, so a
/// writer appearing meanwhile still calls the drop off; the record is then
/// taken back with `unmark`. The record has its own bound, never shared
/// with the drop's, so a slow record never cancels a drop that went
/// through. The re-check stops [`MARK_TIMEOUT`] before `deadline`, so a
/// take-back after it still fits, and the drop gets what is left of the
/// budget, up to [`MONITOR_DROP_TIMEOUT`]. A record left behind (a drop that failed, a take-back that did
/// not finish) is on a member the monitor still lists; the health probe
/// clears it once the monitor vouches for that member again (see
/// `drop_marks_the_monitor_contradicts`).
#[allow(
    clippy::too_many_arguments,
    reason = "the sweep's state, its bounds and the three steps it runs per member"
)]
pub(crate) async fn drop_each_rechecked<R, RF, K, M, MF, U, UF, D, DF>(
    sweep: &mut LostMemberSweep,
    service_id: i32,
    selected: Vec<LostClusterMember>,
    deadline: tokio::time::Instant,
    budget: std::time::Duration,
    mut recheck: R,
    mut mark: M,
    mut unmark: U,
    mut drop: D,
) where
    R: FnMut(LostClusterMember) -> RF,
    RF: std::future::Future<Output = Result<Option<LostClusterMember>, String>>,
    M: FnMut(LostClusterMember) -> MF,
    MF: std::future::Future<Output = Result<K, ExternalServiceError>>,
    U: FnMut(LostClusterMember, K) -> UF,
    UF: std::future::Future<Output = Result<(), ExternalServiceError>>,
    D: FnMut(LostClusterMember) -> DF,
    DF: std::future::Future<Output = Result<(), ExternalServiceError>>,
{
    let out_of_time = || {
        format!(
            "not attempted: the sweep's {}s budget ran out",
            budget.as_secs()
        )
    };
    // The re-check ends early enough that taking the record back after it
    // still fits in the sweep's budget.
    let recheck_by = deadline.checked_sub(MARK_TIMEOUT).unwrap_or(deadline);
    for lost in selected {
        // Nothing is recorded for a member the sweep has no time left to
        // drop.
        if drop_attempt_within(deadline, tokio::time::Instant::now()).is_none() {
            sweep.failed.push((lost, out_of_time()));
            continue;
        }
        // 1. Record the drop first: a drop never runs unrecorded.
        let marked = match tokio::time::timeout(MARK_TIMEOUT, mark(lost.clone())).await {
            Ok(marked) => marked.map_err(|error| error.to_string()),
            Err(_) => Err(format!(
                "recording the drop did not finish within {}s",
                MARK_TIMEOUT.as_secs()
            )),
        };
        let token = match marked {
            Ok(token) => token,
            Err(reason) => {
                warn!(
                    service_id,
                    member_id = lost.member_id,
                    member = %lost.container_name,
                    error = %reason,
                    "Not dropping a lost cluster member from the monitor: its drop could not be \
                     recorded first; retrying on the next health check"
                );
                sweep.failed.push((
                    lost,
                    format!("not dropped, as it could not be recorded: {reason}"),
                ));
                continue;
            }
        };
        // 2. Check it again after the record, right before the drop: a
        // writer that appeared, or the member's recovery, while the record
        // was written calls the drop off, and the record is taken back.
        let checked = match drop_attempt_within(recheck_by, tokio::time::Instant::now()) {
            Some(within) => match tokio::time::timeout(within, recheck(lost.clone())).await {
                Ok(checked) => checked,
                Err(_) => Err(out_of_time()),
            },
            None => Err(out_of_time()),
        };
        let lost = match checked {
            Ok(Some(fresh)) => fresh,
            Ok(None) => {
                info!(
                    service_id,
                    member_id = lost.member_id,
                    member = %lost.container_name,
                    "A cluster member selected as lost recovered or changed before its drop; \
                     leaving it registered"
                );
                take_back(service_id, &lost, token, &mut unmark).await;
                continue;
            }
            Err(reason) => {
                take_back(service_id, &lost, token, &mut unmark).await;
                sweep.failed.push((lost, reason));
                continue;
            }
        };
        // 3. The drop, on what the record and the re-check left of the
        // sweep's budget (CodeRabbit on #2322), so it never outruns the
        // sweep and loses the results of the drops before it. With no time
        // left it is not started and its record is taken back.
        let Some(attempt) = drop_attempt_within(deadline, tokio::time::Instant::now()) else {
            take_back(service_id, &lost, token, &mut unmark).await;
            sweep.failed.push((lost, out_of_time()));
            continue;
        };
        match bounded_drop(attempt, drop(lost.clone())).await {
            Ok(()) => {
                warn!(
                    service_id,
                    member_id = lost.member_id,
                    node_id = lost.node_id,
                    member = %lost.container_name,
                    "Dropped a cluster member lost with its node from the pg_auto_failover \
                     monitor: no member was a writable primary, and the monitor cannot elect \
                     one while it waits on the lost member. It stays marked lost even if its \
                     node returns; remove it and add a replica to restore the cluster's \
                     redundancy"
                );
                sweep.dropped.push(lost);
            }
            Err(error) => {
                warn!(
                    service_id,
                    member_id = lost.member_id,
                    node_id = lost.node_id,
                    member = %lost.container_name,
                    error = %error,
                    "Could not drop a cluster member lost with its node from the monitor; \
                     retrying on the next health check. Its drop stays recorded until the \
                     monitor vouches for it again"
                );
                sweep.failed.push((lost, error));
            }
        }
    }
}

/// What [`ExternalServiceManager::record_monitor_drop`] wrote, so a drop
/// called off takes back exactly its own record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MonitorDropRecord {
    /// The value written, to the microsecond as stored.
    pub written_at: chrono::DateTime<chrono::Utc>,
    /// The member's record before it: an earlier attempt's, whose drop
    /// may still be running.
    pub previous: Option<chrono::DateTime<chrono::Utc>>,
}

/// Take back the drop record `token` of `lost`, whose drop was called off
/// after the record was written. Bounded by [`MARK_TIMEOUT`] and logged,
/// never failed: a record left behind is cleared once the monitor vouches
/// for the member again.
async fn take_back<K, U, UF>(service_id: i32, lost: &LostClusterMember, token: K, unmark: &mut U)
where
    U: FnMut(LostClusterMember, K) -> UF,
    UF: std::future::Future<Output = Result<(), ExternalServiceError>>,
{
    let outcome = match tokio::time::timeout(MARK_TIMEOUT, unmark(lost.clone(), token)).await {
        Ok(outcome) => outcome.map_err(|error| error.to_string()),
        Err(_) => Err(format!(
            "it did not finish within {}s",
            MARK_TIMEOUT.as_secs()
        )),
    };
    if let Err(reason) = outcome {
        warn!(
            service_id,
            member_id = lost.member_id,
            member = %lost.container_name,
            error = %reason,
            "Could not take back the drop record of a cluster member whose drop was called \
             off; it is cleared once the monitor vouches for the member again"
        );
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

    /// `lost` as it stands now, read again right before its drop: `None`
    /// once it recovered (unmarked, its node back, healthy to the monitor)
    /// or its row changed or went; the reason when it cannot be told.
    async fn recheck_lost_member(
        &self,
        service: &external_services::Model,
        lost: LostClusterMember,
    ) -> Result<Option<LostClusterMember>, String> {
        let Some(current) = service_members::Entity::find_by_id(lost.member_id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| format!("could not re-read the member before its drop: {e}"))?
        else {
            return Ok(None);
        };
        let failed_over = self
            .failed_over_nodes(current.node_id)
            .await
            .map_err(|e| format!("could not re-read the member's node before its drop: {e}"))?;
        let health = self.cluster_health(service).await;
        if let Some(error) = health.monitor_error {
            return Err(format!(
                "the monitor could not be read again before the drop: {error}"
            ));
        }
        Ok(rechecked(lost, &current, &failed_over, &health.members))
    }

    /// Record on member `member_id`'s row that it is being force-dropped
    /// from the monitor (`monitor_dropped_at`), so its node's recovery
    /// leaves it marked lost rather than `running`. Written before the drop
    /// runs (see [`drop_each_rechecked`]): an error calls the drop off.
    ///
    /// Its node may have come back between the last check and this write,
    /// and its recovery already put it back to `running`: the same
    /// statement marks a `running` member lost again, so whichever runs
    /// first, a dropped member ends lost. Any other status (being removed)
    /// is left as it is.
    ///
    /// Returns what it wrote, and the member's record before it (an
    /// earlier drop's that timed out, perhaps still running), for
    /// [`Self::take_back_monitor_drop`].
    pub(crate) async fn record_monitor_drop(
        &self,
        service_id: i32,
        member_id: i32,
        member: &str,
        node_id: i32,
    ) -> Result<MonitorDropRecord, ExternalServiceError> {
        use chrono::SubsecRound;
        use sea_orm::{QuerySelect, TransactionTrait};
        let not_recorded = |source| ExternalServiceError::MonitorDropNotRecorded {
            service_id,
            member_id,
            member: member.to_string(),
            source,
        };
        // Microseconds, as PostgreSQL stores it, so the take-back matches
        // exactly the value written here.
        let written_at = chrono::Utc::now().trunc_subsecs(6);
        let txn = self.db.begin().await.map_err(not_recorded)?;
        // The same registration the sweep selected: same row, cluster, node
        // and name, locked until the record commits. A row removed
        // meanwhile, or replaced under the same name, is not recorded, and
        // its drop is called off (dropping `txn` rolls back).
        let current = service_members::Entity::find()
            .filter(service_members::Column::Id.eq(member_id))
            .filter(service_members::Column::ServiceId.eq(service_id))
            .filter(service_members::Column::NodeId.eq(node_id))
            .filter(service_members::Column::ContainerName.eq(member))
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(not_recorded)?
            .ok_or(ExternalServiceError::ClusterMemberNotFound {
                service_id,
                member_id,
            })?;
        service_members::Entity::update_many()
            .col_expr(
                service_members::Column::MonitorDroppedAt,
                sea_orm::sea_query::Expr::value(written_at),
            )
            .col_expr(
                service_members::Column::Status,
                sea_orm::sea_query::Expr::cust_with_values(
                    "CASE WHEN \"status\" = $1 THEN $2 ELSE \"status\" END",
                    [
                        sea_orm::Value::from("running"),
                        sea_orm::Value::from(MEMBER_STATUS_UNREACHABLE),
                    ],
                ),
            )
            .col_expr(
                service_members::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(written_at),
            )
            .filter(service_members::Column::Id.eq(member_id))
            .exec(&txn)
            .await
            .map_err(not_recorded)?;
        txn.commit().await.map_err(not_recorded)?;
        Ok(MonitorDropRecord {
            written_at,
            previous: current.monitor_dropped_at,
        })
    }

    /// Take back `record`, the drop record of member `member_id` written by
    /// [`Self::record_monitor_drop`] for a drop that was then called off
    /// (see [`drop_each_rechecked`]): the member's earlier record, if it
    /// had one, is put back, and only while `record` is still the one
    /// stored, so an attempt only ever takes back its own record.
    ///
    /// An earlier record may cover a drop that timed out here but is still
    /// running on the monitor: erasing it would let the member's node
    /// recovery put a dropped member back to `running`.
    pub(crate) async fn take_back_monitor_drop(
        &self,
        service_id: i32,
        member_id: i32,
        record: MonitorDropRecord,
    ) -> Result<(), ExternalServiceError> {
        service_members::Entity::update_many()
            .col_expr(
                service_members::Column::MonitorDroppedAt,
                sea_orm::sea_query::Expr::value(record.previous),
            )
            .filter(service_members::Column::Id.eq(member_id))
            .filter(service_members::Column::ServiceId.eq(service_id))
            .filter(service_members::Column::MonitorDroppedAt.eq(record.written_at))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Drop from the monitor, with `--force`, every data member of running
    /// cluster `service` marked lost with a node that is still lost and that
    /// the monitor still lists, so the remaining members can elect a
    /// primary; nothing while the monitor hears a writable primary (see
    /// [`members_to_drop`]). The drop is recorded on the row
    /// (`monitor_dropped_at`), and the row stays, so the console shows the
    /// member as lost until it is removed and replaced, even once its node
    /// returns.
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
        // Each member is checked again right before its own drop: an
        // earlier drop may take up to 30s, and a member that recovered or
        // was removed (its name perhaps reused) meanwhile is left alone.
        let service_id = service.id;
        drop_each_rechecked(
            &mut sweep,
            service_id,
            selected,
            deadline,
            budget,
            move |lost| async move { self.recheck_lost_member(service, lost).await },
            move |lost| async move {
                self.record_monitor_drop(
                    service_id,
                    lost.member_id,
                    &lost.container_name,
                    lost.node_id,
                )
                .await
            },
            move |lost, record| async move {
                self.take_back_monitor_drop(service_id, lost.member_id, record)
                    .await
            },
            move |lost| async move {
                self.drop_node_from_monitor(service_id, &lost.monitor_name, MonitorDrop::Force)
                    .await
            },
        )
        .await;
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
            reported_lsn: None,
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
            data_members: Vec::new(),
            primary_app_access: None,
            primary_refusal: None,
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

    fn lost(ordinal: i32) -> LostClusterMember {
        let member = marked_on_node(ordinal, 11);
        LostClusterMember {
            member_id: member.id,
            container_name: member.container_name.clone(),
            node_id: 11,
            monitor_name: member.container_name,
        }
    }

    /// Greptile on #2306: what is checked right before a drop is the
    /// member as it stands then. Unmarked, its node back, healthy to the
    /// monitor, or no longer listed: not dropped.
    #[test]
    fn a_member_is_dropped_only_if_it_is_still_lost_right_before() {
        let failed_over = HashSet::from([11]);
        let silent = vec![row("postgres-ha-1", 0, 300)];
        assert_eq!(
            rechecked(lost(1), &marked_on_node(1, 11), &failed_over, &silent),
            Some(lost(1))
        );
        assert_eq!(
            rechecked(lost(1), &on_node(1, 11), &failed_over, &silent),
            None,
            "its node's heartbeat cleared the mark"
        );
        assert_eq!(
            rechecked(lost(1), &marked_on_node(1, 11), &HashSet::new(), &silent),
            None,
            "its node is back"
        );
        assert_eq!(
            rechecked(
                lost(1),
                &marked_on_node(1, 11),
                &failed_over,
                &[row("postgres-ha-1", 1, 0)]
            ),
            None,
            "the monitor hears it again"
        );
        assert_eq!(
            rechecked(lost(1), &marked_on_node(1, 11), &failed_over, &[]),
            None,
            "no longer listed"
        );
    }

    /// Greptile on #2306: a member that recovers while an earlier member's
    /// drop runs is not force-dropped on the strength of the first check.
    #[tokio::test]
    async fn a_member_that_recovers_during_an_earlier_drop_is_left_alone() {
        use std::sync::{Arc, Mutex};
        let recovered: Arc<Mutex<HashSet<i32>>> = Arc::default();
        let dropped_names: Arc<Mutex<Vec<String>>> = Arc::default();
        let (first, second) = (lost(1), lost(2));
        let second_id = second.member_id;
        let mut sweep = LostMemberSweep::default();
        drop_each_rechecked(
            &mut sweep,
            31,
            vec![first.clone(), second],
            tokio::time::Instant::now() + std::time::Duration::from_secs(90),
            std::time::Duration::from_secs(90),
            |lost| {
                let recovered = recovered.clone();
                async move {
                    let back = recovered.lock().unwrap().contains(&lost.member_id);
                    Ok((!back).then_some(lost))
                }
            },
            |_| async { Ok(()) },
            |_, ()| async { Ok(()) },
            |lost: LostClusterMember| {
                let (recovered, dropped_names) = (recovered.clone(), dropped_names.clone());
                async move {
                    // The second member's node comes back while this runs.
                    recovered.lock().unwrap().insert(second_id);
                    dropped_names.lock().unwrap().push(lost.monitor_name);
                    Ok(())
                }
            },
        )
        .await;
        assert_eq!(sweep.dropped, vec![first.clone()]);
        assert!(sweep.failed.is_empty(), "{:?}", sweep.failed);
        assert_eq!(*dropped_names.lock().unwrap(), vec![first.monitor_name]);

        // A member that cannot be checked again is reported, not dropped.
        let mut sweep = LostMemberSweep::default();
        drop_each_rechecked(
            &mut sweep,
            31,
            vec![lost(3)],
            tokio::time::Instant::now() + std::time::Duration::from_secs(90),
            std::time::Duration::from_secs(90),
            |_| async { Err("the monitor could not be read again".to_string()) },
            |_| async { Ok(()) },
            |_, ()| async { Ok(()) },
            |_| async { Ok(()) },
        )
        .await;
        assert!(sweep.dropped.is_empty());
        assert_eq!(sweep.failed.len(), 1);
    }

    /// CodeRabbit on #2322: the drop is recorded before it runs, on its own
    /// bound, so a slow record never cancels a drop that went through (the
    /// member is reported dropped, not failed), and a record that does not
    /// finish calls the drop off instead of leaving a dropped member with no
    /// record, which its node's recovery would put back to `running`.
    #[tokio::test(start_paused = true)]
    async fn a_drop_is_recorded_first_and_a_slow_record_never_fails_a_drop_that_went_through() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;
        let steps: Arc<Mutex<Vec<String>>> = Arc::default();
        let run = |mark_takes: Duration, drop_takes: Duration| {
            let steps = steps.clone();
            async move {
                steps.lock().unwrap().clear();
                let mut sweep = LostMemberSweep::default();
                let (mark_steps, drop_steps) = (steps.clone(), steps.clone());
                drop_each_rechecked(
                    &mut sweep,
                    31,
                    vec![lost(1)],
                    tokio::time::Instant::now() + Duration::from_secs(90),
                    Duration::from_secs(90),
                    |lost| async move { Ok(Some(lost)) },
                    move |_| {
                        let steps = mark_steps.clone();
                        async move {
                            tokio::time::sleep(mark_takes).await;
                            steps.lock().unwrap().push("marked".to_string());
                            Ok(())
                        }
                    },
                    |_, ()| async { Ok(()) },
                    move |_| {
                        let steps = drop_steps.clone();
                        async move {
                            tokio::time::sleep(drop_takes).await;
                            steps.lock().unwrap().push("dropped".to_string());
                            Ok(())
                        }
                    },
                )
                .await;
                sweep
            }
        };

        // The record and the drop together outlast the drop's 30s bound,
        // each within its own: dropped, recorded first.
        let sweep = run(Duration::from_secs(4), Duration::from_secs(28)).await;
        assert_eq!(sweep.dropped, vec![lost(1)], "{:?}", sweep.failed);
        assert!(sweep.failed.is_empty(), "{:?}", sweep.failed);
        assert_eq!(*steps.lock().unwrap(), vec!["marked", "dropped"]);

        // The record times out: the drop is called off, never run unrecorded.
        let sweep = run(Duration::from_secs(60), Duration::from_secs(1)).await;
        assert!(sweep.dropped.is_empty());
        assert_eq!(sweep.failed.len(), 1);
        assert!(
            sweep.failed[0].1.contains("could not be recorded"),
            "{:?}",
            sweep.failed
        );
        assert!(
            steps.lock().unwrap().is_empty(),
            "{:?}",
            steps.lock().unwrap()
        );

        // The record fails: same.
        let mut sweep = LostMemberSweep::default();
        let dropped = Arc::new(Mutex::new(false));
        let ran = dropped.clone();
        drop_each_rechecked(
            &mut sweep,
            31,
            vec![lost(1)],
            tokio::time::Instant::now() + Duration::from_secs(30),
            Duration::from_secs(30),
            |lost| async move { Ok(Some(lost)) },
            |lost: LostClusterMember| async move {
                Err::<(), _>(ExternalServiceError::MonitorDropNotRecorded {
                    service_id: 31,
                    member_id: lost.member_id,
                    member: lost.container_name,
                    source: sea_orm::DbErr::Custom("connection reset".to_string()),
                })
            },
            |_, ()| async { Ok(()) },
            move |_| {
                let ran = ran.clone();
                async move {
                    *ran.lock().unwrap() = true;
                    Ok(())
                }
            },
        )
        .await;
        assert!(sweep.dropped.is_empty() && sweep.failed.len() == 1);
        assert!(!*dropped.lock().unwrap(), "no drop without its record");
    }

    /// CodeRabbit on #2322: the drop gets what the record and the re-check
    /// left of the sweep's budget, never an allowance worked out before
    /// them, so the sweep ends by its deadline; a re-check that uses up the
    /// budget calls the drop off and takes back that attempt's own record.
    #[tokio::test(start_paused = true)]
    async fn a_recheck_that_uses_up_the_budget_leaves_the_drop_unrun_and_its_record_taken_back() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;
        let run = |budget: Duration, recheck_takes: Duration| async move {
            let steps: Arc<Mutex<Vec<String>>> = Arc::default();
            let (unmark_steps, drop_steps) = (steps.clone(), steps.clone());
            let mut sweep = LostMemberSweep::default();
            let started = tokio::time::Instant::now();
            drop_each_rechecked(
                &mut sweep,
                31,
                vec![lost(1)],
                started + budget,
                budget,
                move |lost| async move {
                    tokio::time::sleep(recheck_takes).await;
                    Ok(Some(lost))
                },
                |_| async { Ok(7_u32) },
                move |_, token: u32| {
                    let steps = unmark_steps.clone();
                    async move {
                        steps.lock().unwrap().push(format!("taken back {token}"));
                        Ok(())
                    }
                },
                move |_| {
                    let steps = drop_steps.clone();
                    async move {
                        tokio::time::sleep(Duration::from_secs(28)).await;
                        steps.lock().unwrap().push("dropped".to_string());
                        Ok(())
                    }
                },
            )
            .await;
            let elapsed = started.elapsed();
            let steps = steps.lock().unwrap().clone();
            assert!(elapsed <= budget, "{elapsed:?}");
            (sweep, steps)
        };

        // The re-check takes the rest of the budget: no drop, and the
        // attempt's own record is taken back within the sweep's grace.
        let (sweep, steps) = run(Duration::from_secs(20), Duration::from_secs(60)).await;
        assert!(sweep.dropped.is_empty(), "{sweep:?}");
        assert_eq!(sweep.failed.len(), 1, "{sweep:?}");
        assert!(sweep.failed[0].1.contains("budget ran out"), "{sweep:?}");
        assert_eq!(steps, vec!["taken back 7"]);

        // The re-check leaves 15s: the drop is bounded by those 15s, not the
        // 30s worked out before the record, and the sweep ends on time.
        let (sweep, steps) = run(Duration::from_secs(40), Duration::from_secs(25)).await;
        assert!(sweep.dropped.is_empty(), "{sweep:?}");
        assert_eq!(sweep.failed.len(), 1, "{sweep:?}");
        assert!(sweep.failed[0].1.contains("within 15s"), "{sweep:?}");
        assert!(steps.is_empty(), "{steps:?}");
    }

    /// CodeRabbit on #2322: the member is checked again only after its drop
    /// is recorded, so a writer that appears while the record is written
    /// still calls the drop off, and the record is taken back.
    #[tokio::test]
    async fn a_writer_appearing_while_the_drop_is_recorded_calls_the_drop_off() {
        use std::sync::{Arc, Mutex};
        let steps: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let writer = Arc::new(Mutex::new(false));
        let mut sweep = LostMemberSweep::default();
        let (recheck_steps, mark_steps, unmark_steps, drop_steps) =
            (steps.clone(), steps.clone(), steps.clone(), steps.clone());
        let (recheck_writer, mark_writer) = (writer.clone(), writer.clone());
        drop_each_rechecked(
            &mut sweep,
            31,
            vec![lost(1)],
            tokio::time::Instant::now() + std::time::Duration::from_secs(90),
            std::time::Duration::from_secs(90),
            move |lost| {
                let (steps, writer) = (recheck_steps.clone(), recheck_writer.clone());
                async move {
                    steps.lock().unwrap().push("rechecked");
                    // The recheck applies `members_to_drop`'s writer rule.
                    Ok((!*writer.lock().unwrap()).then_some(lost))
                }
            },
            move |_| {
                let (steps, writer) = (mark_steps.clone(), mark_writer.clone());
                async move {
                    steps.lock().unwrap().push("marked");
                    // The survivor becomes a healthy primary meanwhile.
                    *writer.lock().unwrap() = true;
                    Ok(())
                }
            },
            move |_, ()| {
                let steps = unmark_steps.clone();
                async move {
                    steps.lock().unwrap().push("taken back");
                    Ok(())
                }
            },
            move |_| {
                let steps = drop_steps.clone();
                async move {
                    steps.lock().unwrap().push("dropped");
                    Ok(())
                }
            },
        )
        .await;
        assert!(
            sweep.dropped.is_empty() && sweep.failed.is_empty(),
            "{sweep:?}"
        );
        assert_eq!(
            *steps.lock().unwrap(),
            vec!["marked", "rechecked", "taken back"]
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
        // The survivor waits in `report_lsn` on the lost members: no writer.
        let mut survivor = row("postgres-ha-3", 1, 0);
        survivor.reported_state = "report_lsn".to_string();
        survivor.goal_state = "report_lsn".to_string();
        let monitor = vec![
            row("postgres-ha-1", 0, 900),
            row("postgres-ha-2", 0, 120),
            survivor,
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
        let mut reached = row("postgres-ha-2", 1, 0);
        reached.reported_state = "secondary".to_string();
        let monitor = vec![reached, row("node-3", 0, 300)];
        let dropped = members_to_drop(&members, &HashSet::from([11]), &monitor);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].container_name, "postgres-ha-3");
        assert_eq!(dropped[0].monitor_name, "node-3");

        assert!(members_to_drop(&members, &HashSet::new(), &monitor).is_empty());
    }

    /// F-ha-18: the old primary's node failed over and the standby was
    /// promoted. The monitor hears a writable primary, so there is nothing
    /// to elect and the lost member stays registered: when its node returns
    /// pg_auto_failover rejoins it as a standby, which a drop would prevent.
    /// Once no member is a writable primary any more, it is dropped.
    #[test]
    fn a_lost_member_is_not_dropped_while_another_member_is_a_writable_primary() {
        let members = vec![marked_on_node(1, 11), on_node(2, 12)];
        let failed_over = HashSet::from([11]);
        let old_primary = row("postgres-ha-1", 0, 420);
        for writer_state in ["wait_primary", "primary", "single"] {
            let mut promoted = row("postgres-ha-2", 1, 0);
            promoted.reported_state = writer_state.to_string();
            promoted.goal_state = writer_state.to_string();
            let monitor = vec![old_primary.clone(), promoted];
            assert!(monitor_has_live_writer(&monitor), "{writer_state}");
            assert!(
                members_to_drop(&members, &failed_over, &monitor).is_empty(),
                "{writer_state}: a writer serves, nothing to elect"
            );
            // Checked again right before a drop: a writer that appeared
            // meanwhile also calls it off.
            assert_eq!(
                rechecked(lost(1), &marked_on_node(1, 11), &failed_over, &monitor),
                None,
                "{writer_state}"
            );
        }

        // The writer's keeper went silent too (stale row), or its check
        // fails, or the survivor is a standby waiting in `report_lsn`: no
        // writable primary, so the lost member is in the way of an election.
        let mut stale = row("postgres-ha-2", 1, 45);
        stale.reported_state = "wait_primary".to_string();
        let mut failing = row("postgres-ha-2", 0, 0);
        failing.reported_state = "primary".to_string();
        let mut waiting = row("postgres-ha-2", 1, 0);
        waiting.reported_state = "report_lsn".to_string();
        for survivor in [stale, failing, waiting] {
            let monitor = vec![old_primary.clone(), survivor.clone()];
            assert!(!monitor_has_live_writer(&monitor), "{survivor:?}");
            let dropped = members_to_drop(&members, &failed_over, &monitor);
            assert_eq!(
                dropped
                    .iter()
                    .map(|m| m.container_name.as_str())
                    .collect::<Vec<_>>(),
                vec!["postgres-ha-1"],
                "{survivor:?}"
            );
        }
    }

    /// The forced drop is recorded on the member's row, so its node's
    /// recovery leaves it marked lost (F-ha-18); a failed write is an error
    /// that calls the drop off. The record returns what it wrote and the
    /// member's earlier record, so a drop called off takes back only its
    /// own (Greptile on #2322).
    #[tokio::test]
    async fn a_forced_drop_is_recorded_on_the_members_row() {
        use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
        let earlier = chrono::Utc::now() - chrono::Duration::minutes(3);
        let mut row = on_node(7, 11);
        row.id = 7;
        row.monitor_dropped_at = Some(earlier);
        let db = std::sync::Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![row]])
                .append_exec_results([MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())])
                .append_query_results([Vec::<service_members::Model>::new()])
                .into_connection(),
        );
        let Some(manager) = crate::services::test_support::mock_manager(db.clone()) else {
            println!("Docker client configuration unavailable, skipping");
            return;
        };
        let record = manager
            .record_monitor_drop(31, 7, "postgres-ha-7", 11)
            .await;
        match record {
            Ok(MonitorDropRecord {
                written_at,
                previous,
            }) => {
                assert_eq!(previous, Some(earlier), "the earlier record is returned");
                assert_eq!(
                    written_at.timestamp_subsec_nanos() % 1_000,
                    0,
                    "written to the microsecond, as stored, so a take-back matches it"
                );
            }
            other => panic!("the record it wrote: {other:?}"),
        }
        let failed = manager
            .record_monitor_drop(31, 8, "postgres-ha-8", 11)
            .await;
        match &failed {
            Err(ExternalServiceError::MonitorDropNotRecorded {
                service_id: 31,
                member_id: 8,
                member,
                source: sea_orm::DbErr::Custom(cause),
            }) => {
                assert_eq!(member, "postgres-ha-8");
                assert_eq!(cause, "connection reset");
            }
            other => panic!("a typed error naming the member and its cause: {other:?}"),
        }
        // CodeRabbit on #2322: no row (removed meanwhile, its name perhaps
        // reused) is a record that failed, so the drop is called off.
        let gone = manager
            .record_monitor_drop(31, 9, "postgres-ha-9", 11)
            .await;
        assert!(
            matches!(
                gone,
                Err(ExternalServiceError::ClusterMemberNotFound {
                    service_id: 31,
                    member_id: 9
                })
            ),
            "{gone:?}"
        );
        let message = failed.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(
            message.contains("member 8 ('postgres-ha-8') of cluster service 31")
                && message.contains("connection reset"),
            "{message}"
        );
        drop(manager);
        let log = std::sync::Arc::try_unwrap(db)
            .expect("manager released the database")
            .into_transaction_log();
        let statements: Vec<String> = log
            .iter()
            .flat_map(|t| t.statements().iter().map(|s| s.to_string()))
            .filter(|s| !matches!(s.as_str(), "BEGIN" | "COMMIT" | "ROLLBACK"))
            .collect();
        let select = statements.first().cloned().unwrap_or_default();
        assert!(
            select.starts_with("SELECT")
                && select.contains("\"service_members\".\"node_id\" = 11")
                && select.contains("\"service_members\".\"container_name\" = 'postgres-ha-7'")
                && select.ends_with("FOR UPDATE"),
            "the registration is read and locked first: {select}"
        );
        let update = statements.get(1).cloned().unwrap_or_default();
        assert!(
            update.starts_with("UPDATE \"service_members\" SET \"monitor_dropped_at\"")
                && update.contains(
                    "\"status\" = CASE WHEN \"status\" = 'running' THEN 'unreachable' \
                     ELSE \"status\" END"
                )
                && update.contains("WHERE \"service_members\".\"id\" = 7"),
            "a member its node's recovery put back to running is marked lost again \
             (Greptile on #2322): {update}"
        );
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.starts_with("UPDATE"))
                .count(),
            1,
            "nothing written for a record that failed: {statements:?}"
        );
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

    /// #2322 and #2323 never both act on one cluster: a lost primary whose
    /// keeper still reports while it takes no writes is the
    /// unwritable-primary failover's (it can rejoin afterwards), not the
    /// sweep's; once its keeper goes quiet the failover holds, and the
    /// sweep drops it.
    #[test]
    fn the_sweep_and_the_unwritable_primary_failover_never_both_act() {
        use crate::services::{unwritable_primary_verdict, UnwritablePrimaryVerdict};
        let members = vec![marked_on_node(1, 11), on_node(2, 12)];
        let lost_nodes = HashSet::from([11]);
        let monitor = |seconds_since_report: i64| {
            let mut primary = row("postgres-ha-1", 0, seconds_since_report);
            primary.goal_state = "primary".to_string();
            primary.reported_lsn = Some(0x0300_0000);
            vec![
                primary,
                crate::services::test_support::cluster_member_health("postgres-ha-2", "secondary"),
            ]
        };
        for secs in [0, 5, 29, 30, 45, 120] {
            let rows = monitor(secs);
            let report = crate::services::test_support::health_report(rows.clone());
            let failover = matches!(
                unwritable_primary_verdict(&report),
                UnwritablePrimaryVerdict::FailOver { .. }
            );
            let dropped = !members_to_drop(&members, &lost_nodes, &rows).is_empty();
            assert!(
                !(failover && dropped),
                "both act with the keeper last heard {secs}s ago"
            );
            // The keeper still reporting: the failover's; silent: the sweep's.
            assert_eq!(
                (failover, dropped),
                (secs < 30, secs >= 30),
                "keeper last heard {secs}s ago"
            );
        }
    }
}
