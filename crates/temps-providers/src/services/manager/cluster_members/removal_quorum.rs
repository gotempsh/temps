// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether removing a cluster member keeps the cluster's quorum: the one
//! predicate for a peer that protects the cluster, and the confirmation
//! from a monitor read taken right before the removal's lock.

use super::*;

/// What the removal of one member needs to know about the others, from one
/// monitor read: the request's own, then the one taken under the cluster's
/// lock that decides (see [`confirm_quorum`]).
pub(crate) struct RemovalQuorum {
    /// The monitor's confirmed primary, when the member is on a lost node
    /// and another member is the writer (see `confirmed_replacement`).
    pub lost_replacement: Option<String>,
    /// The monitor answered, and the member protects nothing: lost (its node,
    /// or a minute of silence) or no longer listed. Dropping it cannot lower
    /// the protection, and is what unblocks a failover waiting on it.
    pub member_out_of_quorum: bool,
    /// Members that protect nothing, by id; they do not count for the
    /// others' quorum.
    pub not_protecting: std::collections::HashSet<i32>,
    /// With the monitor answered, the members it showed protecting the
    /// cluster, by id: only those count, so a member added after that read
    /// (not registered yet) never does. `None` with the monitor unreadable,
    /// when every member not in `not_protecting` counts.
    pub protecting: Option<std::collections::HashSet<i32>>,
    /// Members the monitor read showed fresh and healthy (health 1,
    /// reported within 30s), by id: they serve whatever their worker's
    /// heartbeat says, so a node failover mark does not count them out.
    pub vouched: std::collections::HashSet<i32>,
}

/// What admitting the removal of `member` needs from one monitor read
/// (`health`) and the standings it gave every data member: a single
/// predicate for whether a peer protects the cluster (see
/// [`RemovalQuorum`]).
pub(crate) fn removal_quorum(
    member: &service_members::Model,
    standing: MemberStanding,
    standings: &HashMap<i32, MemberStanding>,
    all_members: &[service_members::Model],
    health: &ClusterHealthReport,
) -> RemovalQuorum {
    let readable = health.monitor_error.is_none();
    let vouched: HashSet<i32> = if readable {
        all_members
            .iter()
            .filter(|m| {
                super::super::lost_members::monitor_row(m, &health.members)
                    .is_some_and(crate::services::cluster_state::monitor_row_is_fresh)
            })
            .map(|m| m.id)
            .collect()
    } else {
        HashSet::new()
    };
    RemovalQuorum {
        // Only a member that is lost (its node failed over, the monitor not
        // hearing it write) may lean on a replacement: missed heartbeats
        // alone are not a failover.
        lost_replacement: standing
            .lost
            .then(|| ExternalServiceManager::confirmed_replacement(health, &monitor_names(member)))
            .flatten()
            .map(str::to_string),
        member_out_of_quorum: !standing.in_quorum && readable,
        not_protecting: standings
            .iter()
            .filter(|(_, standing)| !standing.in_quorum)
            .map(|(id, _)| *id)
            .collect(),
        // One predicate: with the monitor answered, a peer protects the
        // cluster when the monitor vouches for it (fresh and healthy),
        // whatever its worker's heartbeat says, and it is not lost. A peer
        // the monitor sees failing does not, even before it is lost.
        protecting: readable.then(|| {
            standings
                .iter()
                .filter(|(id, standing)| standing.in_quorum && vouched.contains(id))
                .map(|(id, _)| *id)
                .collect()
        }),
        vouched,
    }
}

/// What [`ExternalServiceManager::hold_member_for_removal`] found under
/// the cluster's lock.
#[derive(Debug, Clone)]
pub(crate) struct HeldRemoval {
    /// The member's standing from the monitor read taken under the lock;
    /// `None` when the quorum was given.
    pub standing: Option<MemberStanding>,
    /// Whether the monitor answered that read; `None` when the quorum was
    /// given.
    pub monitor_readable: Option<bool>,
    /// The member's row, read under the lock, was already `removing`: this
    /// retries a removal admitted before, by this request's caller or a
    /// concurrent one.
    pub already_admitted: bool,
    /// The member's status under the lock, before this removal marked it.
    pub status_before: String,
    /// The `updated_at` this removal marked the member with. A later request
    /// for the same member marks it anew, so the row holding it is still this
    /// removal's alone.
    pub marked_at: chrono::DateTime<chrono::Utc>,
}

/// Where [`ExternalServiceManager::hold_member_for_removal`] takes the
/// quorum from.
pub(crate) enum QuorumSource<'a> {
    /// As given, already judged.
    #[cfg_attr(not(test), allow(dead_code, reason = "tests hold with a given quorum"))]
    Given(&'a RemovalQuorum),
    /// Read again from the monitor under the lock, the request's earlier
    /// read only telling which peers changed (see [`confirm_quorum`]).
    Confirm(&'a RemovalQuorum),
}

impl<'a> From<&'a RemovalQuorum> for QuorumSource<'a> {
    fn from(quorum: &'a RemovalQuorum) -> Self {
        Self::Given(quorum)
    }
}

/// One monitor read made for a removal: the quorum it gives, the removed
/// member's own standing, and whether the monitor answered.
pub(crate) struct QuorumRead {
    pub quorum: RemovalQuorum,
    pub standing: MemberStanding,
    pub readable: bool,
}

impl ExternalServiceManager {
    /// Read the monitor and the nodes of `members` now and judge removing
    /// `member` from that read alone. With the monitor unreadable, a member
    /// whose node is not lost is refused: it may be the primary, whatever
    /// its stored role says. This runs before the member is marked and
    /// before anything is asked of the monitor's worker, whose command could
    /// still work.
    pub(crate) async fn read_removal_quorum(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
        members: &[service_members::Model],
    ) -> Result<QuorumRead, ExternalServiceError> {
        let health = self.cluster_health(service).await;
        let standings = self.cluster_standings(members, &health).await?;
        let (lost_node, node_failed_over) = self.member_node_state(member).await?;
        if let (Some(reason), None) = (&health.monitor_error, &lost_node) {
            return Err(ExternalServiceError::ClusterMemberRemovalNeedsMonitor {
                service_id: service.id,
                member_id: member.id,
                container_name: member.container_name.clone(),
                reason: reason.clone(),
            });
        }
        let standing = super::super::lost_members::standing_of(member, node_failed_over, &health);
        Ok(QuorumRead {
            quorum: removal_quorum(member, standing, &standings, members, &health),
            standing,
            readable: health.monitor_error.is_none(),
        })
    }
}

/// Whether `quorum` counts peer `id` as protecting the cluster.
fn counts_peer(quorum: &RemovalQuorum, id: i32) -> bool {
    match &quorum.protecting {
        Some(protecting) => protecting.contains(&id),
        None => !quorum.not_protecting.contains(&id),
    }
}

/// The data members among `members`, other than `member_id`, whose standing
/// differs between the `earlier` read and the `fresh` one: counted by one
/// and not the other. A monitor that answered before and not now changes
/// every peer the earlier read counted: none of them is confirmed.
pub(crate) fn changed_peers<'m>(
    earlier: &RemovalQuorum,
    fresh: &QuorumRead,
    members: &'m [service_members::Model],
    member_id: i32,
) -> Vec<&'m service_members::Model> {
    let lost_the_monitor = earlier.protecting.is_some() && !fresh.readable;
    members
        .iter()
        .filter(|m| m.id != member_id && !is_role_monitor(&m.role))
        .filter(|m| {
            let before = counts_peer(earlier, m.id);
            before != counts_peer(&fresh.quorum, m.id) || (lost_the_monitor && before)
        })
        .collect()
}

/// The quorum for removing `member_id` from `read`, a monitor read taken
/// under the removal's lock. If a peer's standing changed since `earlier`
/// (the request's own read), the monitor is read once more and that read
/// decides, so a peer caught mid-change is judged as it settled. If the
/// monitor answered earlier but not that last time, nothing confirms the
/// peers it counted: refused as retryable, naming them.
pub(crate) async fn confirm_quorum<F, Fut>(
    service_id: i32,
    member_id: i32,
    earlier: &RemovalQuorum,
    members: &[service_members::Model],
    mut read: F,
) -> Result<QuorumRead, ExternalServiceError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<QuorumRead, ExternalServiceError>>,
{
    let fresh = read().await?;
    let changed: Vec<String> = changed_peers(earlier, &fresh, members, member_id)
        .into_iter()
        .map(|m| format!("member '{}' (id {})", m.container_name, m.id))
        .collect();
    if changed.is_empty() {
        return Ok(fresh);
    }
    let again = read().await?;
    if earlier.protecting.is_some() && !again.readable {
        return Err(ExternalServiceError::ClusterMemberRemovalUnconfirmed {
            service_id,
            member_id,
            peers: changed.join(", "),
            reason: "the failover monitor did not answer when read again under the \
                     removal's lock"
                .to_string(),
        });
    }
    Ok(again)
}

#[cfg(all(test, feature = "docker-tests"))]
impl RemovalQuorum {
    /// Every other member protects the cluster; `replacement` is the
    /// confirmed primary that replaced the member, when it is lost.
    pub(crate) fn replaced_by(replacement: Option<&str>) -> Self {
        Self {
            lost_replacement: replacement.map(str::to_string),
            member_out_of_quorum: false,
            not_protecting: std::collections::HashSet::new(),
            protecting: None,
            vouched: std::collections::HashSet::new(),
        }
    }
}

/// The data members counted for the quorum when removing `member_id`: not
/// already being removed (that one aside) and, other than it, protecting
/// the cluster (see [`RemovalQuorum::not_protecting`]).
pub(crate) fn protecting_data_members(
    members: &[service_members::Model],
    member_id: i32,
    quorum: &RemovalQuorum,
) -> usize {
    members
        .iter()
        .filter(|m| {
            !is_role_monitor(&m.role)
                && (m.id == member_id
                    || (m.status != MEMBER_REMOVING_STATUS
                        && !lost_since_the_read(m, quorum)
                        && match &quorum.protecting {
                            Some(protecting) => protecting.contains(&m.id),
                            None => !quorum.not_protecting.contains(&m.id),
                        }))
        })
        .count()
}

/// Whether peer `m`, as read under the removal's lock, protects nothing
/// because its node failed over: the node failover marked it, and the sweep
/// may already have dropped it from the monitor. A peer the monitor read
/// vouched for as fresh and healthy is exempt, whatever its worker's
/// heartbeat says: it serves (the sweep never drops a healthy row), and the
/// mark only lags a returning node. The confirmed replacement is too.
fn lost_since_the_read(m: &service_members::Model, quorum: &RemovalQuorum) -> bool {
    crate::services::cluster_state::lost_with_its_node(
        m.status == MEMBER_STATUS_UNREACHABLE,
        quorum.vouched.contains(&m.id),
    ) && !quorum
        .lost_replacement
        .as_deref()
        .is_some_and(|primary| monitor_names(m).iter().any(|name| name == primary))
}
