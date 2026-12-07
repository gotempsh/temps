// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! F-ha-20: fail over from a primary that takes no writes while its keeper
//! keeps reporting.
//!
//! pg_auto_failover fails over when the primary's keeper stops reporting,
//! or reports PostgreSQL not running. A full disk can leave neither: the
//! PostgreSQL that crashed sticks in recovery and refuses connections, the
//! monitor's health check of it fails, yet its postmaster runs and its
//! keeper keeps reporting `primary`. Writes then stay down until someone
//! frees space by hand.
//!
//! The health monitor checks such a cluster on every tick. Once its
//! primary has taken no writes for [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`]
//! and an in-sync standby can take over, Temps asks the monitor for the
//! failover the console's Promote asks for: it calls the monitor's
//! `pgautofailover.perform_promotion`, the function `pg_autoctl perform
//! promotion` calls, and returns once the monitor accepted it. (The
//! command itself waits for the standby to reach `primary`, which it does
//! only once the old primary rejoins as its standby: with that primary
//! stuck, it never returns, whatever `--wait` says.) Nothing is promoted by
//! hand: the monitor runs the failover, demoting the old primary before the
//! standby takes writes, so two primaries never take writes at once. It asks once per
//! [`UNWRITABLE_PRIMARY_RETRY_AFTER`] at most, and never while the
//! monitor reports a transition, an ambiguous primary, or no standby that
//! is in sync.

use crate::services::cluster_state::{
    is_role_data_member, is_role_monitor, keeper_reports, live_state_is_writable_primary,
    unwritable_primary,
};
use crate::services::*;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use temps_entities::{external_services, service_members};
use tracing::{info, warn};

/// How long a cluster's primary takes no writes, from the first check that
/// found it, before Temps asks the monitor to fail over. Long enough for a
/// PostgreSQL that restarts on its own to come back; far shorter than an
/// outage waiting for someone to free disk space.
pub const UNWRITABLE_PRIMARY_FAILOVER_AFTER: Duration = Duration::from_secs(60);

/// The shortest time between two failover requests for one episode: a
/// request that failed or did not move the primary is made again after it.
pub const UNWRITABLE_PRIMARY_RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

/// How long one failover request may take: connecting to the monitor and
/// its acceptance. The monitor then stands the old primary down and the
/// standby takes writes on its own.
pub const UNWRITABLE_PRIMARY_FAILOVER_TIMEOUT: Duration = Duration::from_secs(30);

/// The pg_auto_failover formation Temps registers every cluster in.
const FORMATION: &str = "default";

/// Ask the monitor `client` is connected to to fail over to `nodename`:
/// what `pg_autoctl perform promotion` asks, without waiting for the
/// promotion to finish. The monitor refuses a member that is not a stable
/// standby, or a group in the middle of a transition. `Ok(false)` when it
/// had nothing to do (the member is already the primary).
pub(crate) async fn request_promotion(
    client: &tokio_postgres::Client,
    nodename: &str,
) -> Result<bool, tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT pgautofailover.perform_promotion($1::text, $2::text)",
            &[&FORMATION, &nodename],
        )
        .await?;
    row.try_get(0)
}

/// What one monitor report says about a cluster's primary taking writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnwritablePrimaryVerdict {
    /// A member serves writes, or the monitor could not be read: there is
    /// nothing to decide.
    Writable,
    /// `primary` takes no writes, but asking for a failover now is not
    /// safe, or not Temps' to do; `reason` says why.
    Hold { primary: String, reason: String },
    /// `primary` takes no writes while its keeper keeps reporting, and
    /// `standby` is in sync and can take over.
    FailOver { primary: String, standby: String },
}

impl UnwritablePrimaryVerdict {
    /// The primary that takes no writes, if any.
    pub fn primary(&self) -> Option<&str> {
        match self {
            Self::Writable => None,
            Self::Hold { primary, .. } | Self::FailOver { primary, .. } => Some(primary),
        }
    }
}

/// Decide from one monitor report whether to ask for a failover away from
/// a primary that takes no writes. Fails closed: anything the report does
/// not show plainly is a [`UnwritablePrimaryVerdict::Hold`].
pub fn unwritable_primary_verdict(report: &ClusterHealthReport) -> UnwritablePrimaryVerdict {
    let Some(primary) = unwritable_primary(report) else {
        return UnwritablePrimaryVerdict::Writable;
    };
    let hold = |reason: String| UnwritablePrimaryVerdict::Hold {
        primary: primary.nodename.clone(),
        reason,
    };
    // A silent keeper is pg_auto_failover's own case: the monitor fails
    // over once it gives up on the node.
    if !keeper_reports(primary) {
        return hold(format!(
            "its keeper has not reported for {}s, so the monitor fails over on its own",
            primary.seconds_since_report
        ));
    }
    let writers: Vec<&str> = report
        .members
        .iter()
        .filter(|m| live_state_is_writable_primary(Some(&m.reported_state)))
        .map(|m| m.nodename.as_str())
        .collect();
    if writers.len() > 1 {
        return hold(format!(
            "more than one member reports a writable state ({})",
            writers.join(", ")
        ));
    }
    if let Some(moving) = report
        .members
        .iter()
        .find(|m| m.goal_state != m.reported_state)
    {
        return hold(format!(
            "the monitor is already moving {} from {} to {}",
            moving.nodename, moving.reported_state, moving.goal_state
        ));
    }
    let standby = report
        .members
        .iter()
        .filter(|m| {
            m.nodename != primary.nodename
                && m.reported_state == "secondary"
                && m.goal_state == "secondary"
                && m.health == 1
                && keeper_reports(m)
                && m.candidate_priority > 0
                && m.replication_quorum
        })
        .max_by(|a, b| {
            a.candidate_priority
                .cmp(&b.candidate_priority)
                .then_with(|| b.nodename.cmp(&a.nodename))
        });
    match standby {
        Some(standby) => UnwritablePrimaryVerdict::FailOver {
            primary: primary.nodename.clone(),
            standby: standby.nodename.clone(),
        },
        None => hold(
            "no standby is a healthy, promotable secondary in the replication quorum, so a \
             failover could lose committed writes"
                .to_string(),
        ),
    }
}

/// One stretch of a cluster's primary taking no writes.
#[derive(Debug, Clone)]
struct Episode {
    primary: String,
    since: Instant,
    asked_at: Option<Instant>,
}

/// The clusters whose primary takes no writes, since when, and when Temps
/// last asked the monitor to fail over, keyed by service id. Shared by the
/// services checked concurrently in a health cycle. Bounded by the number
/// of clusters: entries of clusters that write again or are no longer
/// checked are dropped. The lock is never held across an `await`.
#[derive(Debug, Default)]
pub struct UnwritablePrimaryEpisodes {
    episodes: Mutex<HashMap<i32, Episode>>,
}

impl UnwritablePrimaryEpisodes {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<i32, Episode>> {
        self.episodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record a check of `service_id`'s cluster at `now` and say whether to
    /// ask for a failover now: only for a
    /// [`UnwritablePrimaryVerdict::FailOver`] whose primary has taken no
    /// writes for [`UNWRITABLE_PRIMARY_FAILOVER_AFTER`], and at most once
    /// per [`UNWRITABLE_PRIMARY_RETRY_AFTER`]. A `true` counts as asked.
    pub fn should_ask(
        &self,
        service_id: i32,
        verdict: &UnwritablePrimaryVerdict,
        now: Instant,
    ) -> bool {
        let mut episodes = self.lock();
        let Some(primary) = verdict.primary() else {
            episodes.remove(&service_id);
            return false;
        };
        let episode = episodes.entry(service_id).or_insert_with(|| Episode {
            primary: primary.to_string(),
            since: now,
            asked_at: None,
        });
        if episode.primary != primary {
            *episode = Episode {
                primary: primary.to_string(),
                since: now,
                asked_at: None,
            };
        }
        if !matches!(verdict, UnwritablePrimaryVerdict::FailOver { .. })
            || now.saturating_duration_since(episode.since) < UNWRITABLE_PRIMARY_FAILOVER_AFTER
            || episode.asked_at.is_some_and(|at| {
                now.saturating_duration_since(at) < UNWRITABLE_PRIMARY_RETRY_AFTER
            })
        {
            return false;
        }
        episode.asked_at = Some(now);
        true
    }

    /// How long `service_id`'s primary has taken no writes, as of `now`.
    pub fn unwritable_for(&self, service_id: i32, now: Instant) -> Option<Duration> {
        self.lock()
            .get(&service_id)
            .map(|episode| now.saturating_duration_since(episode.since))
    }

    /// Forget `service_id`: its check found it writing, or not a running
    /// cluster.
    pub fn clear(&self, service_id: i32) {
        self.lock().remove(&service_id);
    }

    /// Keep only the clusters in `checked`.
    pub fn retain(&self, checked: &HashSet<i32>) {
        self.lock().retain(|id, _| checked.contains(id));
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

/// A failover Temps asked the monitor for, and how the request went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnwritablePrimaryFailover {
    pub primary: String,
    pub standby: String,
    pub member_id: i32,
    /// How long the primary had taken no writes when Temps asked.
    pub unwritable_for: Duration,
    /// `Err` with why the request failed; the next one is made after
    /// [`UNWRITABLE_PRIMARY_RETRY_AFTER`].
    pub outcome: Result<(), String>,
}

/// Audit record of a failover Temps asked for on its own. The actor is the
/// server's cluster health monitor, not a user.
#[derive(Debug, Clone, Serialize)]
pub struct UnwritablePrimaryFailoverAudit {
    pub service_id: i32,
    pub service_name: String,
    pub primary: String,
    pub standby: String,
    pub member_id: i32,
    pub unwritable_for_secs: u64,
    /// `requested` once the monitor accepted it, `failed` otherwise.
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl UnwritablePrimaryFailoverAudit {
    pub fn new(service: &external_services::Model, failover: &UnwritablePrimaryFailover) -> Self {
        Self {
            service_id: service.id,
            service_name: service.name.clone(),
            primary: failover.primary.clone(),
            standby: failover.standby.clone(),
            member_id: failover.member_id,
            unwritable_for_secs: failover.unwritable_for.as_secs(),
            outcome: if failover.outcome.is_ok() {
                "requested"
            } else {
                "failed"
            },
            error: failover.outcome.clone().err(),
        }
    }
}

impl temps_core::AuditOperation for UnwritablePrimaryFailoverAudit {
    fn operation_type(&self) -> String {
        "EXTERNAL_SERVICE_CLUSTER_UNWRITABLE_PRIMARY_FAILOVER".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        "temps-server (cluster health monitor)"
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// The data member the monitor lists as `nodename`: under its container
/// name, or `node-<ordinal>` for clusters created before members were named
/// after their container.
fn data_member_listed_as<'a>(
    members: &'a [service_members::Model],
    nodename: &str,
) -> Option<&'a service_members::Model> {
    let data = || members.iter().filter(|m| is_role_data_member(&m.role));
    data()
        .find(|m| m.container_name == nodename)
        .or_else(|| data().find(|m| format!("node-{}", m.ordinal) == nodename))
}

impl ExternalServiceManager {
    /// Check running Postgres cluster `service` for a primary that takes no
    /// writes (F-ha-20) and, once `episodes` says it is time, ask the
    /// monitor to fail over to the in-sync standby. Returns the request
    /// made, if one was; the caller audits it.
    pub async fn fail_over_unwritable_primary(
        &self,
        service: &external_services::Model,
        episodes: &UnwritablePrimaryEpisodes,
    ) -> Option<UnwritablePrimaryFailover> {
        if service.topology != "cluster"
            || service.service_type != "postgres"
            || service.status != "running"
        {
            episodes.clear(service.id);
            return None;
        }
        let report = self.cluster_health(service).await;
        let verdict = unwritable_primary_verdict(&report);
        let now = Instant::now();
        if !episodes.should_ask(service.id, &verdict, now) {
            if let UnwritablePrimaryVerdict::Hold { primary, reason } = &verdict {
                warn!(
                    service_id = service.id,
                    primary = %primary,
                    reason = %reason,
                    "Cluster primary takes no writes; Temps is not asking for a failover"
                );
            }
            return None;
        }
        let UnwritablePrimaryVerdict::FailOver { primary, standby } = verdict else {
            return None;
        };
        let unwritable_for = episodes
            .unwritable_for(service.id, now)
            .unwrap_or(UNWRITABLE_PRIMARY_FAILOVER_AFTER);
        let members = match service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service.id))
            .all(self.db.as_ref())
            .await
        {
            Ok(members) => members,
            Err(error) => {
                warn!(
                    service_id = service.id,
                    error = %error,
                    "Could not load the cluster's members to fail over from its unwritable \
                     primary; asking again later"
                );
                return None;
            }
        };
        let Some(member) = data_member_listed_as(&members, &standby) else {
            warn!(
                service_id = service.id,
                standby = %standby,
                "The standby the monitor lists is not a data member Temps knows; not asking \
                 for a failover"
            );
            return None;
        };
        warn!(
            service_id = service.id,
            primary = %primary,
            standby = %standby,
            member_id = member.id,
            unwritable_secs = unwritable_for.as_secs(),
            "Cluster primary has taken no writes while its keeper keeps reporting; asking the \
             monitor to fail over to the in-sync standby"
        );
        let outcome = match tokio::time::timeout(
            UNWRITABLE_PRIMARY_FAILOVER_TIMEOUT,
            self.request_promotion_from_monitor(service, &members, &standby),
        )
        .await
        {
            Ok(Ok(())) => {
                info!(
                    service_id = service.id,
                    primary = %primary,
                    standby = %standby,
                    "The monitor accepted the failover away from the unwritable primary"
                );
                Ok(())
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(format!(
                "the monitor did not answer the failover request within {}s",
                UNWRITABLE_PRIMARY_FAILOVER_TIMEOUT.as_secs()
            )),
        };
        if let Err(error) = &outcome {
            warn!(
                service_id = service.id,
                primary = %primary,
                standby = %standby,
                error = %error,
                retry_secs = UNWRITABLE_PRIMARY_RETRY_AFTER.as_secs(),
                "Failover away from the unwritable primary failed; asking again later"
            );
        }
        Some(UnwritablePrimaryFailover {
            primary,
            standby,
            member_id: member.id,
            unwritable_for,
            outcome,
        })
    }

    /// Connect to the monitor of cluster `service` (one of `members`), as
    /// [`Self::cluster_health`] reads it, and [`request_promotion`] of
    /// `standby`. `Err` says what failed.
    async fn request_promotion_from_monitor(
        &self,
        service: &external_services::Model,
        members: &[service_members::Model],
        standby: &str,
    ) -> Result<(), String> {
        let monitor = members
            .iter()
            .find(|m| is_role_monitor(&m.role))
            .ok_or_else(|| format!("cluster service {} has no monitor member", service.id))?;
        let host = control_plane_member_dial_host(
            self.db.as_ref(),
            monitor.node_id,
            &monitor.container_name,
        )
        .await
        .map_err(|reason| format!("cannot reach the monitor: {reason}"))?;
        let port = monitor.port.unwrap_or(5432);
        let conn_str = self.monitor_conn_string(service.id, &host, port).await;
        let client = temps_providers_postgres::query::connect_with_self_signed_tls(&conn_str)
            .await
            .map_err(|e| {
                format!(
                    "monitor connect to {host}:{port} failed: {}",
                    super::health::format_pg_error(&e)
                )
            })?;
        match request_promotion(&client, standby).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "the monitor had nothing to do: {standby} is already the primary"
            )),
            Err(e) => Err(format!(
                "the monitor refused to promote {standby}: {}",
                super::health::format_pg_error(&e)
            )),
        }
    }
}

#[cfg(test)]
mod tests;
