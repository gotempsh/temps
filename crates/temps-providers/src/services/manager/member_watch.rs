// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Keeps each cluster member's recorded status in step with its container,
//! and starts a member container again when it stopped on its own while its
//! cluster is meant to be running.
//!
//! Docker restarts a member (`unless-stopped`) only when the container
//! itself exits. When Docker cannot start it at all, for example because
//! the address its port is published on does not exist yet at boot, it
//! gives up for good. The cluster then has no monitor, or one data node
//! fewer, while every row still reads `running`. The health monitor calls
//! [`ExternalServiceManager::watch_cluster_members`] on every tick, so the
//! member is reported `exited` and started again with a bounded backoff.
//!
//! Only members Temps itself keeps running are touched: a cluster that is
//! not `running` (an operator stopped it, or a Stop/Start/Retry holds it)
//! and a member that is not `running` or `exited` (stopped by an operator,
//! still being provisioned, failed) are left alone.

use crate::services::*;
use chrono::Utc;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use temps_entities::{external_services, service_members};
use tracing::{debug, error, info, warn};

/// `service_members.status` of a member whose container should run but does
/// not (it exited, died, was never started, or is missing).
pub const MEMBER_EXITED_STATUS: &str = "exited";

/// `service_members.status` of a member whose removal has begun. Nothing
/// starts it again: the watch only starts members still `exited` once it
/// holds the cluster, and a cluster Start skips it. A cluster Stop stops
/// what is left of it, so a removal that was interrupted never blocks the
/// cluster; removing the member again finishes it.
pub const MEMBER_REMOVING_STATUS: &str = "removing";

/// `external_services.status` of a running cluster while the health monitor
/// holds it to start members that exited on their own. Distinct from a
/// Start's `starting`, so an abandoned claim can be told apart: this one
/// goes back to `running`, an operator's Start is finished instead (see
/// [`ExternalServiceManager::recover_abandoned_cluster_claim`]).
pub const MEMBER_RESTART_CLAIM_STATUS: &str = "restarting";

/// Delay after the first restart attempt of a member; each later attempt
/// doubles it, up to [`MEMBER_RESTART_MAX_DELAY`].
pub const MEMBER_RESTART_BASE_DELAY: Duration = Duration::from_secs(30);
/// The longest wait between two restart attempts of one member. Attempts
/// never stop: a member that cannot start yet (its address is not up) is
/// started as soon as it can be, at most this late.
pub const MEMBER_RESTART_MAX_DELAY: Duration = Duration::from_secs(5 * 60);
/// A member seen running on every check for this long, counted from the
/// first check that found it running, is considered recovered, and its
/// next failure starts the backoff from the beginning. A member that keeps
/// exiting right after each start keeps backing off.
pub const MEMBER_RESTART_STABLE_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long starting one member may take. The member-restart claim is
/// refreshed before each member, so this bounds how old it can get while a
/// start is in flight: far below [`CLUSTER_CLAIM_STALE_AFTER`], so no Stop
/// can take the cluster over while a member it would stop is being started.
pub const MEMBER_RESTART_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// How long after its last refresh a member restart stops acting on its
/// claim. Below [`CLUSTER_CLAIM_STALE_AFTER`], after which another action
/// may take the claim over, with a margin for clock and scheduling delays.
pub const MEMBER_RESTART_CLAIM_SELF_EXPIRY: Duration = Duration::from_secs(10 * 60);
/// How long reading one member's container state may take: an agent that
/// does not answer must not hold the whole health cycle.
const MEMBER_OBSERVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the member list may spend reading local members' containers
/// before it answers with the rows as stored.
const MEMBER_OVERLAY_DEADLINE: Duration = Duration::from_secs(2);
/// A backoff entry nobody touched for this long belongs to a member that no
/// longer exists or no longer needs watching, and is dropped.
const MEMBER_RESTART_ENTRY_TTL: Duration = Duration::from_secs(60 * 60);

/// What a member's container was found doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberContainerState {
    Running,
    /// It exists and is not running: exited, dead, or created and never
    /// started. `detail` says how, with Docker's error when it has one
    /// (e.g. why it could not be started).
    NotRunning {
        detail: String,
    },
    /// No container by that name exists.
    Missing,
    /// Docker is changing it (restarting, pausing, removing, stopping):
    /// Docker is on it, so neither the row nor the container is touched.
    Transitioning {
        state: String,
    },
    /// It could not be read (no local Docker, agent unreachable): nothing
    /// is concluded from it.
    Unknown {
        reason: String,
    },
}

impl MemberContainerState {
    /// Classify a local `docker inspect` state.
    pub fn from_docker_state(state: Option<&bollard::models::ContainerState>) -> Self {
        use bollard::models::ContainerStateStatusEnum as S;
        let Some(state) = state else {
            return Self::Unknown {
                reason: "Docker reported no state for the container".to_string(),
            };
        };
        let describe = |name: &str| {
            let mut detail = name.to_string();
            if let Some(code) = state.exit_code {
                detail.push_str(&format!(" (exit code {code})"));
            }
            if state.oom_killed == Some(true) {
                detail.push_str(", killed for exceeding its memory limit");
            }
            if let Some(error) = state.error.as_deref().map(str::trim) {
                if !error.is_empty() {
                    detail.push_str(&format!(": {error}"));
                }
            }
            detail
        };
        match state.status {
            Some(S::RUNNING) => Self::Running,
            Some(S::EXITED) => Self::NotRunning {
                detail: describe("exited"),
            },
            Some(S::DEAD) => Self::NotRunning {
                detail: describe("dead"),
            },
            Some(S::CREATED) => Self::NotRunning {
                detail: describe("created but never started"),
            },
            Some(other) if other != S::EMPTY => Self::Transitioning {
                state: other.to_string(),
            },
            // No usable status: the running flag decides, and without one
            // nothing is concluded (the Engine API requires neither field).
            _ => match state.running {
                Some(true) => Self::Running,
                Some(false) => Self::NotRunning {
                    detail: describe("not running"),
                },
                None => Self::Unknown {
                    reason: "Docker reported neither a status nor a running flag".to_string(),
                },
            },
        }
    }

    /// Classify what a worker's agent reports for the container. Docker
    /// reports a container it is restarting as running, so the lifecycle
    /// state wins when the agent sends one: a transitional state is
    /// [`Self::Transitioning`], as it is locally. An agent too old to send
    /// it is judged by its running flag.
    pub fn from_agent_status(status: &crate::remote_service_client::RemoteServiceStatus) -> Self {
        if let Some(state) = status.state.as_deref() {
            if matches!(state, "restarting" | "paused" | "removing") {
                return Self::Transitioning {
                    state: state.to_string(),
                };
            }
        }
        match (status.running, status.container_id.is_some()) {
            (true, _) => Self::Running,
            (false, true) => Self::NotRunning {
                detail: match status.state.as_deref() {
                    Some(state) => format!("{state} on its node"),
                    None => "not running on its node".to_string(),
                },
            },
            (false, false) => Self::Missing,
        }
    }

    pub(super) fn describe(&self) -> String {
        match self {
            Self::Running => "running".to_string(),
            Self::NotRunning { detail } => detail.clone(),
            Self::Missing => "its container does not exist".to_string(),
            Self::Transitioning { state } => state.clone(),
            Self::Unknown { reason } => format!("unknown ({reason})"),
        }
    }
}

/// What the watch does about one member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberWatchDecision {
    /// The row already says what the container is doing.
    InStep,
    /// The container runs again (Docker or someone restarted it) while the
    /// row says `exited`: record `running`.
    RecordRunning,
    /// The container should run and does not: record `exited` and start it.
    Restart,
    /// Not Temps's to touch: see [`member_watch_decision`].
    LeaveAlone,
}

/// Decide what to do about a member recorded as `member_status`, in a
/// cluster recorded as `cluster_status`, whose container is `observed`.
///
/// Only a `running` cluster's `running` or `exited` members are acted on.
/// Every other state is someone's decision or work in progress: a cluster
/// an operator stopped (`stopped`), one a Stop/Start/Retry holds
/// (`stopping`, `starting`, `creating`), a `failed` one; a member an
/// operator stopped (`stopped`), one being provisioned (`pending`,
/// `creating`) or whose provisioning `failed`.
pub fn member_watch_decision(
    cluster_status: &str,
    member_status: &str,
    observed: &MemberContainerState,
) -> MemberWatchDecision {
    if cluster_status != "running" {
        return MemberWatchDecision::LeaveAlone;
    }
    let recorded_exited = match member_status {
        "running" => false,
        MEMBER_EXITED_STATUS => true,
        _ => return MemberWatchDecision::LeaveAlone,
    };
    match observed {
        MemberContainerState::Running if recorded_exited => MemberWatchDecision::RecordRunning,
        MemberContainerState::Running => MemberWatchDecision::InStep,
        MemberContainerState::NotRunning { .. } | MemberContainerState::Missing => {
            MemberWatchDecision::Restart
        }
        MemberContainerState::Transitioning { .. } | MemberContainerState::Unknown { .. } => {
            MemberWatchDecision::LeaveAlone
        }
    }
}

/// A member-restart claim this watch holds on cluster `service_id`.
///
/// Two fences keep a watch from acting on, or releasing, a claim another
/// action took over after it went stale (no refresh for
/// [`CLUSTER_CLAIM_STALE_AFTER`]):
///
/// - In the database, atomically: a refresh or release only matches the
///   row while it carries this claim's `token`. Every claim and takeover
///   writes a fresh one, and no other write touches it.
/// - Locally: a member is started only while this watch's last refresh is
///   less than [`MEMBER_RESTART_CLAIM_SELF_EXPIRY`] old. The start itself
///   is bounded by [`MEMBER_RESTART_TIMEOUT`], so it finishes before the
///   claim can go stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberRestartClaim {
    pub service_id: i32,
    /// When the claim was last taken or refreshed, read before the write.
    refreshed_at: Instant,
    /// The `claim_token` this claim wrote.
    token: uuid::Uuid,
}

impl MemberRestartClaim {
    /// Whether this watch may still act on the claim at `now`.
    fn is_current(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.refreshed_at) < MEMBER_RESTART_CLAIM_SELF_EXPIRY
    }
}

/// Why a member restart stopped starting members: its claim on the cluster
/// is gone, or could not be confirmed.
#[derive(Debug, thiserror::Error)]
pub enum MemberRestartClaimLost {
    #[error(
        "the member restart claim on cluster {service_id} was taken over by another action, \
         or is too old to act on"
    )]
    TakenOver { service_id: i32 },
    #[error("the member restart claim on cluster {service_id} could not be refreshed: {source}")]
    Refresh {
        service_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
}

/// A cluster claim whose process died or whose release was never written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbandonedClaim {
    /// The health monitor's member restart (`restarting`): the cluster was
    /// `running` before it, and goes back to `running`.
    MemberRestart,
    /// An operator's Start (`starting`): members it had not reached yet are
    /// still stopped, so the Start is finished.
    Start,
}

/// Which claim a cluster recorded as `status`, its claim last refreshed at
/// `refreshed_at` (see [`cluster_claim_refreshed_at`]), holds and nobody is
/// finishing, if any: see
/// [`ExternalServiceManager::recover_abandoned_cluster_claim`]. Both kinds
/// are refreshed after every member, each bounded well under
/// [`CLUSTER_CLAIM_STALE_AFTER`], so one older than that is abandoned.
/// Standalone services also use `starting` (waiting for readiness), which
/// their own readiness watch resolves, so only clusters qualify. An
/// abandoned `stopping` may have stopped members on an operator's behalf
/// and is left for the operator.
pub fn abandoned_cluster_claim(
    topology: &str,
    status: &str,
    refreshed_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
) -> Option<AbandonedClaim> {
    if topology != "cluster" || now - refreshed_at < CLUSTER_CLAIM_STALE_AFTER {
        return None;
    }
    match status {
        MEMBER_RESTART_CLAIM_STATUS => Some(AbandonedClaim::MemberRestart),
        status if status == ClusterLifecycleAction::Start.claim_status() => {
            Some(AbandonedClaim::Start)
        }
        _ => None,
    }
}

/// The wait after a member's `attempts`-th restart attempt before the next
/// one: [`MEMBER_RESTART_BASE_DELAY`], doubled per attempt, capped at
/// [`MEMBER_RESTART_MAX_DELAY`].
pub fn member_restart_delay(attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(16);
    MEMBER_RESTART_BASE_DELAY
        .saturating_mul(1u32 << doublings)
        .min(MEMBER_RESTART_MAX_DELAY)
}

#[derive(Debug, Clone, Copy)]
struct RestartAttempts {
    attempts: u32,
    last_attempt: Instant,
    /// When a check first found it running with no check since finding it
    /// down. Uptime is measured from here, never from the last attempt: a
    /// member that could not be read for a while after a failed start may
    /// have come up only just before it was seen.
    running_since: Option<Instant>,
}

/// Per-member restart backoff, kept in memory by the health monitor. Bounded
/// by the number of members that needed a restart recently: an entry is
/// dropped once its member has been seen running for
/// [`MEMBER_RESTART_STABLE_AFTER`], or
/// when nothing touched it for an hour (the member is gone).
///
/// The lock is only held for map lookups, never across an `await`.
#[derive(Debug, Default)]
pub struct MemberRestartBackoff {
    members: Mutex<HashMap<i32, RestartAttempts>>,
}

/// Whether a restart may be attempted now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartGate {
    /// Attempt it; this would be attempt number `attempt`.
    Attempt { attempt: u32 },
    /// Backing off: the next attempt is due in `remaining`.
    Wait { remaining: Duration },
}

impl MemberRestartBackoff {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<i32, RestartAttempts>> {
        // A panic while holding this lock cannot leave the map inconsistent
        // (every update is a single insert or remove), so keep using it.
        self.members
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether member `member_id` may be restarted at `now`.
    pub fn gate(&self, member_id: i32, now: Instant) -> RestartGate {
        match self.lock().get(&member_id) {
            None => RestartGate::Attempt { attempt: 1 },
            Some(entry) => {
                let due = entry.last_attempt + member_restart_delay(entry.attempts);
                if now >= due {
                    RestartGate::Attempt {
                        attempt: entry.attempts.saturating_add(1),
                    }
                } else {
                    RestartGate::Wait {
                        remaining: due - now,
                    }
                }
            }
        }
    }

    /// Record a restart attempt of `member_id` at `now`, whatever its
    /// outcome: a start that succeeds but exits again right away must back
    /// off too. Returns the wait before the next attempt.
    pub fn record_attempt(&self, member_id: i32, now: Instant) -> Duration {
        let mut members = self.lock();
        let attempts = members
            .get(&member_id)
            .map_or(1, |entry| entry.attempts.saturating_add(1));
        members.insert(
            member_id,
            RestartAttempts {
                attempts,
                last_attempt: now,
                running_since: None,
            },
        );
        member_restart_delay(attempts)
    }

    /// `member_id` was seen running at `now`: forget its attempts once
    /// every check for [`MEMBER_RESTART_STABLE_AFTER`] found it running.
    pub fn observed_running(&self, member_id: i32, now: Instant) {
        let mut members = self.lock();
        let Some(entry) = members.get_mut(&member_id) else {
            return;
        };
        let since = *entry.running_since.get_or_insert(now);
        if now.duration_since(since) >= MEMBER_RESTART_STABLE_AFTER {
            members.remove(&member_id);
        }
    }

    /// A check of `member_id` did not confirm it running (it was down,
    /// Docker was restarting it, or it could not be read): whatever uptime
    /// it had is no longer proven, so the stable window starts again at the
    /// next check that finds it running.
    pub fn observed_down(&self, member_id: i32) {
        if let Some(entry) = self.lock().get_mut(&member_id) {
            entry.running_since = None;
        }
    }

    /// Drop entries nobody touched for an hour.
    pub fn prune(&self, now: Instant) {
        self.lock()
            .retain(|_, entry| now.duration_since(entry.last_attempt) < MEMBER_RESTART_ENTRY_TTL);
    }

    /// How many members are tracked.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no member is tracked.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What happened to a member found not running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberRestartOutcome {
    /// Its container was started again.
    Started { attempt: u32 },
    /// Starting it failed; the next attempt is due in `retry_in`.
    Failed {
        attempt: u32,
        reason: String,
        retry_in: Duration,
    },
    /// Backing off from an earlier attempt.
    Waiting { retry_in: Duration },
    /// Not attempted this tick, and why: the cluster could not be held for
    /// it (an operator's Stop or Start took it, which then decides), or the
    /// member's row changed since it was read (an operator stopped it).
    Skipped { reason: String },
}

/// One member the watch found not running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownMember {
    pub member_id: i32,
    pub container_name: String,
    pub role: String,
    pub node_id: Option<i32>,
    /// What its container was doing.
    pub state: String,
    pub outcome: MemberRestartOutcome,
}

impl DownMember {
    /// One line for the health history, e.g. `cluster member
    /// 'postgres-db-monitor' (monitor) was not running: exited (exit code
    /// 255): ...; Temps started it again (attempt 1)`.
    pub fn summary(&self) -> String {
        let place = match self.node_id {
            Some(node_id) => format!(" on node {node_id}"),
            None => String::new(),
        };
        let outcome = match &self.outcome {
            MemberRestartOutcome::Started { attempt } => {
                format!("Temps started it again (attempt {attempt})")
            }
            MemberRestartOutcome::Failed {
                attempt,
                reason,
                retry_in,
            } => format!(
                "Temps could not start it (attempt {attempt}): {reason}; next attempt in {}s",
                retry_in.as_secs()
            ),
            MemberRestartOutcome::Waiting { retry_in } => {
                format!("next start attempt in {}s", retry_in.as_secs())
            }
            MemberRestartOutcome::Skipped { reason } => {
                format!("not started this time: {reason}")
            }
        };
        format!(
            "cluster member '{}' ({}){place} was not running: {}; {outcome}",
            self.container_name, self.role, self.state
        )
    }
}

/// What [`ExternalServiceManager::watch_cluster_members`] found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterMemberWatchReport {
    /// Members found not running, and what was done about each.
    pub down: Vec<DownMember>,
    /// Members recorded `running` again because their container runs.
    pub recovered: Vec<String>,
}

impl ClusterMemberWatchReport {
    /// One message for the health history, or `None` when every watched
    /// member was running.
    pub fn summary(&self) -> Option<String> {
        if self.down.is_empty() {
            return None;
        }
        Some(
            self.down
                .iter()
                .map(DownMember::summary)
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

/// Mark each local `running` member of `members` whose container `inspect`
/// finds not running or missing as `exited`. Every read runs at once and
/// all of them must finish within `deadline`, or nothing is changed; a
/// read that fails (`None`) changes nothing for that member.
pub(super) async fn overlay_member_states<F, Fut>(
    members: &mut [ServiceMemberInfo],
    deadline: Duration,
    inspect: F,
) where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Option<MemberContainerState>>,
{
    let reads: Vec<_> = members
        .iter()
        .enumerate()
        .filter(|(_, m)| m.node_id.is_none() && m.status == "running")
        .map(|(index, m)| {
            let read = inspect(m.container_name.clone());
            async move { (index, read.await) }
        })
        .collect();
    if reads.is_empty() {
        return;
    }
    let Ok(states) = tokio::time::timeout(deadline, futures::future::join_all(reads)).await else {
        debug!(
            deadline_ms = deadline.as_millis() as u64,
            "Reading the cluster's local member containers took too long; listing the stored states"
        );
        return;
    };
    for (index, state) in states {
        if matches!(
            state,
            Some(MemberContainerState::NotRunning { .. } | MemberContainerState::Missing)
        ) {
            if let Some(member) = members.get_mut(index) {
                member.status = MEMBER_EXITED_STATUS.to_string();
            }
        }
    }
}

impl ExternalServiceManager {
    /// Read a member's container state: from this host's Docker, or from
    /// the agent of the node it runs on. Bounded by
    /// [`MEMBER_OBSERVE_TIMEOUT`]; anything that cannot be read is
    /// [`MemberContainerState::Unknown`].
    pub(super) async fn observe_member_container(
        &self,
        member: &service_members::Model,
    ) -> MemberContainerState {
        self.observe_container(member.node_id, &member.container_name)
            .await
    }

    /// [`Self::observe_member_container`] of the container `name` on worker
    /// `node_id`, or on this host.
    pub(super) async fn observe_container(
        &self,
        node_id: Option<i32>,
        name: &str,
    ) -> MemberContainerState {
        let observe = async {
            match node_id {
                Some(node_id) => {
                    let client = match self.get_remote_client(node_id).await {
                        Ok(client) => client,
                        Err(error) => {
                            return MemberContainerState::Unknown {
                                reason: format!("cannot reach node {node_id}: {error}"),
                            }
                        }
                    };
                    match client.service_status(name).await {
                        Ok(status) => MemberContainerState::from_agent_status(&status),
                        Err(error) => MemberContainerState::Unknown {
                            reason: format!("node {node_id} did not report it: {error}"),
                        },
                    }
                }
                None => {
                    let Some(docker) = self.docker.get() else {
                        return MemberContainerState::Unknown {
                            reason: "this server has no local Docker daemon".to_string(),
                        };
                    };
                    match docker
                        .inspect_container(
                            name,
                            None::<bollard::query_parameters::InspectContainerOptions>,
                        )
                        .await
                    {
                        Ok(info) => MemberContainerState::from_docker_state(info.state.as_ref()),
                        Err(bollard::errors::Error::DockerResponseServerError {
                            status_code: 404,
                            ..
                        }) => MemberContainerState::Missing,
                        Err(error) => MemberContainerState::Unknown {
                            reason: format!("docker inspect failed: {error}"),
                        },
                    }
                }
            }
        };
        tokio::time::timeout(MEMBER_OBSERVE_TIMEOUT, observe)
            .await
            .unwrap_or_else(|_| MemberContainerState::Unknown {
                reason: format!(
                    "reading its state took longer than {}s",
                    MEMBER_OBSERVE_TIMEOUT.as_secs()
                ),
            })
    }

    /// Replace a local member's recorded `running` with `exited` when its
    /// container is not running, for a response built from the rows. Only
    /// local members are read (one `docker inspect` each, concurrently); a
    /// worker's member is reported as the health monitor last recorded it.
    /// Bounded by [`MEMBER_OVERLAY_DEADLINE`]: past it, the rows are
    /// returned as stored, so a slow Docker daemon cannot hold the response.
    pub(super) async fn overlay_local_member_states(&self, members: &mut [ServiceMemberInfo]) {
        let Some(docker) = self.docker.get() else {
            return;
        };
        overlay_member_states(members, MEMBER_OVERLAY_DEADLINE, |name| {
            let docker = docker.clone();
            async move {
                match docker
                    .inspect_container(
                        &name,
                        None::<bollard::query_parameters::InspectContainerOptions>,
                    )
                    .await
                {
                    Ok(info) => Some(MemberContainerState::from_docker_state(info.state.as_ref())),
                    Err(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    }) => Some(MemberContainerState::Missing),
                    Err(_) => None,
                }
            }
        })
        .await;
    }

    /// Bring cluster `service`'s member rows in step with their containers,
    /// and start each member container that is not running while it should
    /// be, subject to `backoff`. See the module documentation for what is
    /// left alone.
    ///
    /// Never fails: a member that cannot be read is skipped, a failed write
    /// or start is logged and reported, and the next tick tries again.
    pub async fn watch_cluster_members(
        &self,
        service: &external_services::Model,
        backoff: &MemberRestartBackoff,
    ) -> ClusterMemberWatchReport {
        let mut report = ClusterMemberWatchReport::default();
        if service.topology != "cluster" || service.status != "running" {
            return report;
        }
        let members = match service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service.id))
            .filter(service_members::Column::Status.is_in(["running", MEMBER_EXITED_STATUS]))
            .order_by_asc(service_members::Column::Ordinal)
            .all(self.db.as_ref())
            .await
        {
            Ok(members) => members,
            Err(error) => {
                warn!(
                    service_id = service.id,
                    cluster = %service.name,
                    %error,
                    "Could not read the cluster's members to check their containers"
                );
                return report;
            }
        };

        // Members to start, in start order: the monitor first so the data
        // nodes can reach it, as a cluster Start does.
        let mut to_restart: Vec<(&service_members::Model, String)> = Vec::new();
        // Members found down whose `exited` could not be recorded.
        let mut unrecorded: Vec<DownMember> = Vec::new();
        for member in &members {
            let observed = self.observe_member_container(member).await;
            match member_watch_decision(&service.status, &member.status, &observed) {
                MemberWatchDecision::InStep => backoff.observed_running(member.id, Instant::now()),
                MemberWatchDecision::RecordRunning => {
                    if matches!(
                        self.record_member_status(member, MEMBER_EXITED_STATUS, "running")
                            .await,
                        Ok(true)
                    ) {
                        info!(
                            service_id = service.id,
                            cluster = %service.name,
                            member = %member.container_name,
                            role = %member.role,
                            "Cluster member's container is running again"
                        );
                        report.recovered.push(member.container_name.clone());
                    }
                    backoff.observed_running(member.id, Instant::now());
                }
                MemberWatchDecision::Restart => {
                    backoff.observed_down(member.id);
                    let state = observed.describe();
                    if member.status == "running" {
                        match self
                            .record_member_status(member, "running", MEMBER_EXITED_STATUS)
                            .await
                        {
                            Ok(true) => {}
                            // A row that no longer says `running` was changed
                            // since it was read (a Stop recorded it stopped):
                            // that decision stands, so it is not restarted.
                            Ok(false) => continue,
                            // The outage is confirmed, so it is reported; a
                            // member whose row does not say `exited` is not
                            // started (the restart only starts those).
                            Err(error) => {
                                unrecorded.push(DownMember {
                                    member_id: member.id,
                                    container_name: member.container_name.clone(),
                                    role: member.role.clone(),
                                    node_id: member.node_id,
                                    state,
                                    outcome: MemberRestartOutcome::Skipped {
                                        reason: format!(
                                            "its status could not be recorded ({error})"
                                        ),
                                    },
                                });
                                continue;
                            }
                        }
                        warn!(
                            service_id = service.id,
                            cluster = %service.name,
                            member = %member.container_name,
                            role = %member.role,
                            node_id = ?member.node_id,
                            state = %state,
                            "Cluster member's container is not running although its cluster is; \
                             recorded it as exited"
                        );
                    }
                    to_restart.push((member, state));
                }
                MemberWatchDecision::LeaveAlone => {
                    // Only the members of a running cluster recorded
                    // `running` or `exited` are read, so this is a state
                    // Docker is changing or one that could not be read:
                    // the row is left alone, but uptime is not proven.
                    backoff.observed_down(member.id);
                    debug!(
                        service_id = service.id,
                        member = %member.container_name,
                        state = %observed.describe(),
                        "Leaving cluster member as it is"
                    );
                }
            }
        }
        report.down = unrecorded;
        report.down.extend(
            self.restart_down_members(service, to_restart, backoff)
                .await,
        );
        report
    }

    /// Start the members `to_restart` (each with what its container was
    /// doing) that are due under `backoff`, holding the cluster while doing
    /// so, and say what happened to each.
    ///
    /// The cluster is held with a member-restart claim (see
    /// [`MemberRestartClaim`]). Before each member its backoff is checked
    /// again, its row is read again, then the claim is refreshed, and its
    /// start is bounded by [`MEMBER_RESTART_TIMEOUT`]. So a start only
    /// ever begins while this watch still holds a claim younger than
    /// [`CLUSTER_CLAIM_STALE_AFTER`], which no Stop, Start or member
    /// removal can take over, and only for a member whose row says
    /// `exited` at that moment.
    pub(super) async fn restart_down_members(
        &self,
        service: &external_services::Model,
        mut to_restart: Vec<(&service_members::Model, String)>,
        backoff: &MemberRestartBackoff,
    ) -> Vec<DownMember> {
        let mut down = Vec::new();
        if to_restart.is_empty() {
            return down;
        }
        to_restart.sort_by_key(|(member, _)| (!is_role_monitor(&member.role), member.ordinal));

        // Which members are due a start, and how long the others wait. Only
        // decides whether to seek a claim: each due member's gate is checked
        // again once the cluster is held.
        let now = Instant::now();
        let gates: Vec<RestartGate> = to_restart
            .iter()
            .map(|(member, _)| backoff.gate(member.id, now))
            .collect();
        let any_due = gates
            .iter()
            .any(|gate| matches!(gate, RestartGate::Attempt { .. }));

        // Hold the cluster like a Start does while starting members, so an
        // operator's Stop cannot run between the check that the cluster is
        // running and the start, and have a member it stopped started again.
        // `held` is released at the end whatever happened; `no_start` says
        // why no (further) member may be started.
        let mut held: Option<MemberRestartClaim> = None;
        let mut no_start: Option<String> = None;
        if any_due {
            match self
                .claim_running_cluster_for_member_restart(service.id)
                .await
            {
                Ok(Some(claim)) => held = Some(claim),
                Ok(None) => no_start = Some("the cluster is no longer running".to_string()),
                Err(error) => {
                    warn!(
                        service_id = service.id,
                        cluster = %service.name,
                        %error,
                        "Could not hold the cluster to start its stopped members; trying next tick"
                    );
                    no_start = Some(format!("the cluster is unavailable ({error})"));
                }
            }
        }

        for ((member, state), gate) in to_restart.into_iter().zip(gates) {
            let outcome = match (gate, held.as_mut()) {
                (RestartGate::Wait { remaining }, _) => {
                    debug!(
                        service_id = service.id,
                        member = %member.container_name,
                        retry_in_secs = remaining.as_secs(),
                        "Cluster member still not running; backing off before the next start"
                    );
                    MemberRestartOutcome::Waiting {
                        retry_in: remaining,
                    }
                }
                (RestartGate::Attempt { .. }, _) if no_start.is_some() => {
                    MemberRestartOutcome::Skipped {
                        reason: no_start.clone().unwrap_or_default(),
                    }
                }
                (RestartGate::Attempt { .. }, None) => MemberRestartOutcome::Skipped {
                    reason: "the cluster was not held".to_string(),
                },
                (RestartGate::Attempt { .. }, Some(claim)) => {
                    match self
                        .restart_member_under_claim(service, member, &state, claim, backoff)
                        .await
                    {
                        Ok(outcome) => outcome,
                        // Lost, or not confirmed: no later member may be
                        // started either. The claim is still released below
                        // (a no-op if another action took it over).
                        Err(lost) => {
                            let reason = lost.to_string();
                            no_start = Some(reason.clone());
                            MemberRestartOutcome::Skipped { reason }
                        }
                    }
                }
            };
            down.push(DownMember {
                member_id: member.id,
                container_name: member.container_name.clone(),
                role: member.role.clone(),
                node_id: member.node_id,
                state,
                outcome,
            });
        }

        if let Some(claim) = &held {
            match self.release_member_restart_claim(claim).await {
                Ok(true) => {}
                Ok(false) => warn!(
                    service_id = service.id,
                    cluster = %service.name,
                    "The cluster's member restart claim was taken over before it was released; \
                     left the cluster as its new holder recorded it"
                ),
                Err(error) => error!(
                    service_id = service.id,
                    cluster = %service.name,
                    %error,
                    "Started the cluster's stopped members but could not return it to 'running'"
                ),
            }
        }
        down
    }

    /// Start `member` if it is still due and still `exited`, while `claim`
    /// holds its cluster. `Err` (with the reason) when the claim was lost,
    /// in which case nothing was started.
    pub(super) async fn restart_member_under_claim(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
        state: &str,
        claim: &mut MemberRestartClaim,
        backoff: &MemberRestartBackoff,
    ) -> Result<MemberRestartOutcome, MemberRestartClaimLost> {
        // Another watch of this cluster may have tried it since the gate was
        // first read, and then released the claim this one now holds.
        let attempt = match backoff.gate(member.id, Instant::now()) {
            RestartGate::Attempt { attempt } => attempt,
            RestartGate::Wait { remaining } => {
                return Ok(MemberRestartOutcome::Waiting {
                    retry_in: remaining,
                })
            }
        };
        // What the row says now: a Stop that stopped some members and then
        // failed hands the cluster back as `running` with those members
        // `stopped`, and a member being removed reads `removing`. Either
        // decision stands. Read before the claim is refreshed, so nothing
        // that may stall runs between the refresh and the start.
        let current = service_members::Entity::find_by_id(member.id)
            .one(self.db.as_ref())
            .await;
        match current {
            Ok(Some(row)) if row.status == MEMBER_EXITED_STATUS => {}
            Ok(Some(row)) => {
                info!(
                    service_id = service.id,
                    cluster = %service.name,
                    member = %member.container_name,
                    status = %row.status,
                    "Not starting cluster member: its status changed since it was read"
                );
                return Ok(MemberRestartOutcome::Skipped {
                    reason: format!("the member is now '{}'", row.status),
                });
            }
            Ok(None) => {
                return Ok(MemberRestartOutcome::Skipped {
                    reason: "the member was removed".to_string(),
                })
            }
            Err(error) => {
                warn!(
                    service_id = service.id,
                    cluster = %service.name,
                    member = %member.container_name,
                    %error,
                    "Could not read the cluster member again before starting it; trying next tick"
                );
                return Ok(MemberRestartOutcome::Skipped {
                    reason: format!("its current status could not be read ({error})"),
                });
            }
        }
        // Then refresh the claim (a Stop or removal that ran since the read
        // above took the cluster from `restarting`, and the refresh finds
        // nothing to refresh), and start only if the refresh itself did not
        // take so long that the claim is no longer current.
        match self.refresh_member_restart_claim(claim).await {
            Ok(true) if claim.is_current(Instant::now()) => {}
            Ok(_) => {
                info!(
                    service_id = service.id,
                    cluster = %service.name,
                    member = %member.container_name,
                    "Not starting cluster member: the cluster was taken over by another action"
                );
                return Err(MemberRestartClaimLost::TakenOver {
                    service_id: service.id,
                });
            }
            Err(error) => {
                warn!(
                    service_id = service.id,
                    cluster = %service.name,
                    %error,
                    "Could not refresh the cluster's member restart claim; not starting members"
                );
                return Err(MemberRestartClaimLost::Refresh {
                    service_id: service.id,
                    source: error,
                });
            }
        }
        Ok(self
            .restart_member(service, member, state, attempt, backoff)
            .await)
    }

    /// Start one member while the cluster is held, and record the attempt.
    /// Bounded by [`MEMBER_RESTART_TIMEOUT`], which keeps the claim well
    /// short of [`CLUSTER_CLAIM_STALE_AFTER`].
    async fn restart_member(
        &self,
        service: &external_services::Model,
        member: &service_members::Model,
        state: &str,
        attempt: u32,
        backoff: &MemberRestartBackoff,
    ) -> MemberRestartOutcome {
        warn!(
            service_id = service.id,
            cluster = %service.name,
            member = %member.container_name,
            role = %member.role,
            node_id = ?member.node_id,
            state = %state,
            attempt,
            "Starting cluster member that is not running while its cluster should be"
        );
        let result = tokio::time::timeout(
            MEMBER_RESTART_TIMEOUT,
            self.set_cluster_member_running(member, ClusterLifecycleAction::Start),
        )
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "starting it took longer than {}s",
                MEMBER_RESTART_TIMEOUT.as_secs()
            ))
        });
        let retry_in = backoff.record_attempt(member.id, Instant::now());
        match result {
            Ok(()) => {
                // A failed write is logged; the next watch records it
                // running from its container.
                let _ = self
                    .record_member_status(member, MEMBER_EXITED_STATUS, "running")
                    .await;
                info!(
                    service_id = service.id,
                    cluster = %service.name,
                    member = %member.container_name,
                    attempt,
                    "Cluster member started again"
                );
                MemberRestartOutcome::Started { attempt }
            }
            Err(reason) => {
                warn!(
                    service_id = service.id,
                    cluster = %service.name,
                    member = %member.container_name,
                    role = %member.role,
                    attempt,
                    retry_in_secs = retry_in.as_secs(),
                    reason = %reason,
                    "Could not start cluster member; will try again"
                );
                MemberRestartOutcome::Failed {
                    attempt,
                    reason,
                    retry_in,
                }
            }
        }
    }

    /// Move `member`'s row from `from` to `to`, only if it still says
    /// `from`: a Stop or Start that changed it since it was read wins.
    /// Returns whether the row changed; a failed write is logged and
    /// returned.
    async fn record_member_status(
        &self,
        member: &service_members::Model,
        from: &str,
        to: &str,
    ) -> Result<bool, sea_orm::DbErr> {
        match service_members::Entity::update_many()
            .col_expr(
                service_members::Column::Status,
                sea_orm::sea_query::Expr::value(to),
            )
            .col_expr(
                service_members::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(service_members::Column::Id.eq(member.id))
            .filter(service_members::Column::Status.eq(from))
            .exec(self.db.as_ref())
            .await
        {
            Ok(result) => Ok(result.rows_affected > 0),
            Err(error) => {
                warn!(
                    service_id = member.service_id,
                    member = %member.container_name,
                    %error,
                    "Could not record cluster member status '{to}' (was '{from}')"
                );
                Err(error)
            }
        }
    }

    /// Recover cluster `service`'s abandoned claim (see
    /// [`abandoned_cluster_claim`]), so it is health-checked and healed
    /// again: both checks only act on `running` clusters, and the claim
    /// would otherwise last until an operator happened to take it over.
    ///
    /// - A member restart's claim goes back to `running`; the members' real
    ///   state is checked on the next tick.
    /// - An operator's Start is finished: it takes the stale claim over and
    ///   starts every member, as the operator asked. Setting the cluster
    ///   `running` instead would report it running while the members the
    ///   Start never reached stay stopped. If it fails, the cluster records
    ///   the error like any failed Start.
    ///
    /// Returns which claim was recovered, if any. Can take as long as a
    /// Start, so the health monitor runs it on its own task.
    pub async fn recover_abandoned_cluster_claim(
        &self,
        service: &external_services::Model,
    ) -> Option<AbandonedClaim> {
        let claim = abandoned_cluster_claim(
            &service.topology,
            &service.status,
            cluster_claim_refreshed_at(service),
            Utc::now(),
        )?;
        match claim {
            AbandonedClaim::MemberRestart => {
                let now = Utc::now();
                let recovered = external_services::Entity::update_many()
                    .col_expr(
                        external_services::Column::Status,
                        sea_orm::sea_query::Expr::value("running"),
                    )
                    .col_expr(
                        external_services::Column::ClaimToken,
                        sea_orm::sea_query::Expr::value(Option::<uuid::Uuid>::None),
                    )
                    .col_expr(
                        external_services::Column::ClaimHeartbeatAt,
                        sea_orm::sea_query::Expr::value(Option::<chrono::DateTime<Utc>>::None),
                    )
                    .col_expr(
                        external_services::Column::UpdatedAt,
                        sea_orm::sea_query::Expr::value(now),
                    )
                    .filter(external_services::Column::Id.eq(service.id))
                    .filter(external_services::Column::Status.eq(MEMBER_RESTART_CLAIM_STATUS))
                    // The abandoned claim that was read, still stale: a
                    // member restart that claimed it since is left alone.
                    .filter(cluster_claim_token_is(service.claim_token))
                    .filter(cluster_claim_refreshed_before(
                        now - CLUSTER_CLAIM_STALE_AFTER,
                    ))
                    .exec(self.db.as_ref())
                    .await;
                match recovered {
                    Ok(result) if result.rows_affected > 0 => {
                        warn!(
                            service_id = service.id,
                            cluster = %service.name,
                            claimed_at = %cluster_claim_refreshed_at(service),
                            "Cluster was left 'restarting' by a member restart that did not \
                             finish; returned it to 'running' so its members are checked again"
                        );
                        // Boot only starts the role reconciler of running
                        // clusters. Idempotent when one is already running.
                        self.spawn_role_reconciler(service.id, service.name.clone())
                            .await;
                        Some(claim)
                    }
                    Ok(_) => None,
                    Err(error) => {
                        warn!(
                            service_id = service.id,
                            cluster = %service.name,
                            %error,
                            "Could not return a cluster with an abandoned member restart to \
                             'running'"
                        );
                        None
                    }
                }
            }
            AbandonedClaim::Start => {
                warn!(
                    service_id = service.id,
                    cluster = %service.name,
                    claimed_at = %cluster_claim_refreshed_at(service),
                    "Cluster was left 'starting' by a Start that did not finish; finishing it"
                );
                match self.resume_abandoned_cluster_start(service.id).await {
                    Ok(()) => {
                        info!(
                            service_id = service.id,
                            cluster = %service.name,
                            "Finished the interrupted Start of the cluster"
                        );
                        Some(claim)
                    }
                    // Refused (another action took it first) or members
                    // failed; a failure is recorded on the cluster.
                    Err(error) => {
                        warn!(
                            service_id = service.id,
                            cluster = %service.name,
                            %error,
                            "Could not finish the interrupted Start of the cluster"
                        );
                        None
                    }
                }
            }
        }
    }

    /// End `claim` on its cluster, only while the cluster still holds this
    /// claim (see [`MemberRestartClaim`]): one taken over after it went
    /// stale, even by another member restart, is left alone. Returns
    /// whether the cluster was released.
    pub(super) async fn release_member_restart_claim(
        &self,
        claim: &MemberRestartClaim,
    ) -> Result<bool, sea_orm::DbErr> {
        external_services::Entity::update_many()
            .col_expr(
                external_services::Column::Status,
                sea_orm::sea_query::Expr::value("running"),
            )
            .col_expr(
                external_services::Column::ClaimToken,
                sea_orm::sea_query::Expr::value(Option::<uuid::Uuid>::None),
            )
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Option::<chrono::DateTime<Utc>>::None),
            )
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(external_services::Column::Id.eq(claim.service_id))
            .filter(external_services::Column::Status.eq(MEMBER_RESTART_CLAIM_STATUS))
            .filter(cluster_claim_token_is(Some(claim.token)))
            .exec(self.db.as_ref())
            .await
            .map(|result| result.rows_affected > 0)
    }

    /// Refresh `claim` so it stays younger than
    /// [`CLUSTER_CLAIM_STALE_AFTER`], only while it is current and the
    /// cluster still holds it (see [`MemberRestartClaim`]). Returns whether
    /// this watch still holds it.
    pub(super) async fn refresh_member_restart_claim(
        &self,
        claim: &mut MemberRestartClaim,
    ) -> Result<bool, sea_orm::DbErr> {
        let now = Instant::now();
        if !claim.is_current(now) {
            return Ok(false);
        }
        let written_at = Utc::now();
        let refreshed = external_services::Entity::update_many()
            .col_expr(
                external_services::Column::ClaimHeartbeatAt,
                sea_orm::sea_query::Expr::value(Some(written_at)),
            )
            // Also `updated_at`, which a binary older than the heartbeat
            // column (after a rollback) ages a claim by.
            .col_expr(
                external_services::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(written_at),
            )
            .filter(external_services::Column::Id.eq(claim.service_id))
            .filter(external_services::Column::Status.eq(MEMBER_RESTART_CLAIM_STATUS))
            .filter(cluster_claim_token_is(Some(claim.token)))
            .exec(self.db.as_ref())
            .await?
            .rows_affected
            > 0;
        if refreshed {
            claim.refreshed_at = now;
        }
        Ok(refreshed)
    }

    /// Claim cluster `service_id` for restarting members, only while it is
    /// `running`: under the row lock, move it to
    /// [`MEMBER_RESTART_CLAIM_STATUS`], which an operator's Stop or Start
    /// and a member removal treat as busy until it is released or stale.
    /// `Ok(None)` when it is not running (an operator stopped it, or
    /// another action holds it). Released with
    /// `release_member_restart_claim`.
    pub(super) async fn claim_running_cluster_for_member_restart(
        &self,
        service_id: i32,
    ) -> Result<Option<MemberRestartClaim>, ExternalServiceError> {
        // Read before the claim is written, so its age is never understated.
        let claimed_at = Instant::now();
        let txn = self.db.begin().await?;
        let claimed: Result<Option<MemberRestartClaim>, ExternalServiceError> = async {
            let Some(service) = external_services::Entity::find_by_id(service_id)
                .lock_exclusive()
                .one(&txn)
                .await?
            else {
                return Ok(None);
            };
            if service.status != "running" {
                return Ok(None);
            }
            let token = uuid::Uuid::new_v4();
            let now = Utc::now();
            external_services::Entity::update_many()
                .col_expr(
                    external_services::Column::Status,
                    sea_orm::sea_query::Expr::value(MEMBER_RESTART_CLAIM_STATUS),
                )
                .col_expr(
                    external_services::Column::ClaimToken,
                    sea_orm::sea_query::Expr::value(Some(token)),
                )
                .col_expr(
                    external_services::Column::ClaimHeartbeatAt,
                    sea_orm::sea_query::Expr::value(Some(now)),
                )
                .col_expr(
                    external_services::Column::UpdatedAt,
                    sea_orm::sea_query::Expr::value(now),
                )
                .filter(external_services::Column::Id.eq(service_id))
                .exec(&txn)
                .await?;
            Ok(Some(MemberRestartClaim {
                service_id,
                refreshed_at: claimed_at,
                token,
            }))
        }
        .await;
        match claimed {
            Ok(claim) => {
                txn.commit().await?;
                Ok(claim)
            }
            Err(error) => Err(rollback_before_error(txn, error).await),
        }
    }
}

#[cfg(test)]
#[path = "member_watch/tests.rs"]
mod tests;
