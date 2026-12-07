// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Planned switchovers of PostgreSQL clusters (the console's Promote), and
//! the fence the role reconciler applies to a member the monitor is demoting
//! but which still takes writes (F-ha-21).
//!
//! The steps and why each exists are in
//! [`crate::externalsvc::postgres_switchover`]. This module gives them the
//! platform: the monitor read over the control plane's connection, scripts run
//! in a member's container wherever it runs (local Docker or the node's
//! agent), the bounded promotion call, and a status the cluster health report
//! carries to the console and the API, so nothing about it is silent.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use temps_entities::service_members;
use tracing::{error, info, warn};
use utoipa::ToSchema;

use super::cluster_members::{monitor_names, retry_node_busy, MEMBER_EXEC_BUSY_BACKOFF};
use crate::externalsvc::postgres_role_reconciler::{query_monitor, MonitorNode};
use crate::externalsvc::postgres_switchover::driver::{
    start_switchover, supervise_promotion, PromotionEnd, ScriptOutput, SwitchoverError,
    SwitchoverHost, SwitchoverStage, SwitchoverTimings,
};
use crate::externalsvc::postgres_switchover::fence::{
    parse_fence, parse_restore, FenceReport, RestoreOutcome, FENCE_SCRIPT, RESTORE_IF_FENCED_SCRIPT,
};
use crate::externalsvc::postgres_switchover::{format_lsn, perform_promotion_on_monitor};
use crate::services::*;

/// Where a switchover stands, as the console and the API show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SwitchoverPhase {
    /// Checking the monitor shows a safe state.
    Preflight,
    /// Making the primary read-only and ending its sessions.
    Fence,
    /// Waiting for the target to flush the primary's last write.
    CatchUp,
    /// Asking the monitor to promote the target.
    Promote,
    /// The monitor took the promotion; the old primary is read-only.
    WaitingForPromotion,
    /// The target takes writes.
    Completed,
    /// Refused before anything changed.
    Refused,
    /// Stopped part way; `detail` says what state the primary is in.
    Failed,
    /// The monitor undid the promotion; the old primary is writable again.
    Abandoned,
    /// Not finished in time; the old primary stays read-only.
    Stalled,
}

impl SwitchoverPhase {
    /// Whether the switchover is still running.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Preflight
                | Self::Fence
                | Self::CatchUp
                | Self::Promote
                | Self::WaitingForPromotion
        )
    }
}

impl From<SwitchoverStage> for SwitchoverPhase {
    fn from(stage: SwitchoverStage) -> Self {
        match stage {
            SwitchoverStage::Preflight => Self::Preflight,
            SwitchoverStage::Fence => Self::Fence,
            SwitchoverStage::CatchUp => Self::CatchUp,
            SwitchoverStage::Promote => Self::Promote,
        }
    }
}

/// The last switchover of a cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SwitchoverStatus {
    /// The member being promoted.
    pub target: String,
    /// The primary it replaces, once the preflight found it.
    pub previous_primary: Option<String>,
    pub phase: SwitchoverPhase,
    /// What happened, in a sentence the operator can act on.
    pub detail: String,
    /// The WAL position (`pg_lsn`) every write the old primary acknowledged
    /// ends at or below; the target had flushed it before the promotion.
    pub fence_lsn: Option<String>,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A member Temps made read-only because the monitor is demoting it while
/// it still reports a writable state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FencedMemberStatus {
    pub member: String,
    pub reason: String,
    pub since: DateTime<Utc>,
}

#[derive(Debug, Default)]
struct ClusterSwitchoverState {
    switchover: Option<SwitchoverStatus>,
    fenced: BTreeMap<String, FencedMemberStatus>,
}

/// Each cluster's last switchover and fenced members, in memory: a
/// switchover lasts seconds to a couple of minutes, and the fence itself
/// lives in the member's configuration, not here. Shared by every clone of
/// the manager. Never held across an `.await`.
#[derive(Debug, Default)]
pub struct SwitchoverRegistry {
    clusters: std::sync::Mutex<HashMap<i32, ClusterSwitchoverState>>,
}

impl SwitchoverRegistry {
    fn with<T>(&self, service_id: i32, f: impl FnOnce(&mut ClusterSwitchoverState) -> T) -> T {
        let mut clusters = self
            .clusters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(clusters.entry(service_id).or_default())
    }

    /// Record a new switchover to `target`, unless one is running: then the
    /// running one.
    pub fn begin(&self, service_id: i32, target: &str) -> Result<(), Box<SwitchoverStatus>> {
        self.with(service_id, |state| {
            if let Some(running) = state.switchover.as_ref().filter(|s| s.phase.is_active()) {
                return Err(Box::new(running.clone()));
            }
            let now = Utc::now();
            state.switchover = Some(SwitchoverStatus {
                target: target.to_string(),
                previous_primary: None,
                phase: SwitchoverPhase::Preflight,
                detail: "Checking that the failover monitor shows a safe state".to_string(),
                fence_lsn: None,
                started_at: now,
                updated_at: now,
            });
            Ok(())
        })
    }

    /// Change the running switchover's status.
    pub fn update(&self, service_id: i32, change: impl FnOnce(&mut SwitchoverStatus)) {
        self.with(service_id, |state| {
            if let Some(status) = state.switchover.as_mut() {
                change(status);
                status.updated_at = Utc::now();
            }
        })
    }

    /// Whether a switchover of `service_id` is running.
    pub fn active(&self, service_id: i32) -> bool {
        self.with(service_id, |state| {
            state
                .switchover
                .as_ref()
                .is_some_and(|s| s.phase.is_active())
        })
    }

    /// The last switchover of `service_id`.
    pub fn switchover(&self, service_id: i32) -> Option<SwitchoverStatus> {
        self.with(service_id, |state| state.switchover.clone())
    }

    /// Record that `member` is fenced; keeps the first time it was.
    pub fn fenced(&self, service_id: i32, member: &str, reason: String) {
        self.with(service_id, |state| {
            state
                .fenced
                .entry(member.to_string())
                .or_insert_with(|| FencedMemberStatus {
                    member: member.to_string(),
                    reason,
                    since: Utc::now(),
                });
        })
    }

    /// Keep only the fenced members `still` names.
    pub fn retain_fenced(&self, service_id: i32, still: &[&str]) {
        self.with(service_id, |state| {
            state
                .fenced
                .retain(|member, _| still.contains(&member.as_str()))
        })
    }

    /// The members fenced now.
    pub fn fenced_members(&self, service_id: i32) -> Vec<FencedMemberStatus> {
        self.with(service_id, |state| state.fenced.values().cloned().collect())
    }
}

/// The phase and sentence a failed switchover ends with.
fn failure_status(error: &SwitchoverError, target: &str) -> (SwitchoverPhase, String) {
    match error {
        SwitchoverError::Refused(refusal) => (
            SwitchoverPhase::Refused,
            format!("Switchover to '{target}' refused, nothing changed: {refusal}"),
        ),
        SwitchoverError::Failed {
            stage,
            primary,
            reason,
            primary_after,
        } => (
            SwitchoverPhase::Failed,
            format!(
                "Switchover to '{target}' stopped at {stage}: {reason}. {}",
                primary_after.describe(if primary.is_empty() {
                    "the primary"
                } else {
                    primary
                })
            ),
        ),
    }
}

/// The platform side of a switchover of one cluster.
struct ManagerHost<'a> {
    manager: &'a ExternalServiceManager,
    service_id: i32,
    members: Vec<service_members::Model>,
    monitor_host: String,
    monitor_port: i32,
    auth: Option<crate::externalsvc::postgres_cluster::ClusterAuthSecrets>,
}

impl ManagerHost<'_> {
    fn member(&self, nodename: &str) -> Result<&service_members::Model, String> {
        self.members
            .iter()
            .find(|m| monitor_names(m).iter().any(|name| name == nodename))
            .ok_or_else(|| {
                format!(
                    "cluster service {} has no member the failover monitor calls '{nodename}'",
                    self.service_id
                )
            })
    }
}

#[async_trait::async_trait]
impl SwitchoverHost for ManagerHost<'_> {
    async fn monitor_nodes(&self) -> Result<Vec<MonitorNode>, String> {
        query_monitor(
            self.service_id,
            &self.monitor_host,
            self.monitor_port,
            self.auth.as_ref(),
        )
        .await
        .map_err(|e| e.to_string())
    }

    async fn run_in_member(&self, nodename: &str, script: &str) -> Result<ScriptOutput, String> {
        let member = self.member(nodename)?;
        self.manager
            .run_script_in_member(member, script)
            .await
            .map_err(|e| e.to_string())
    }

    async fn perform_promotion(&self, formation: &str, nodename: &str) -> Result<bool, String> {
        let conn = crate::externalsvc::postgres_cluster::monitor_connection_string(
            &self.monitor_host,
            self.monitor_port,
            self.auth.as_ref(),
        );
        perform_promotion_on_monitor(&conn, formation, nodename).await
    }
}

impl ExternalServiceManager {
    /// Run `script` with `sh -c` as `postgres` in `member`'s container,
    /// through the node's agent for a member on a worker.
    pub(super) async fn run_script_in_member(
        &self,
        member: &service_members::Model,
        script: &str,
    ) -> Result<ScriptOutput, ExternalServiceError> {
        self.run_script_in_member_as(member, "postgres", script)
            .await
    }

    /// [`Self::run_script_in_member`] as `user`.
    pub(super) async fn run_script_in_member_as(
        &self,
        member: &service_members::Model,
        user: &str,
        script: &str,
    ) -> Result<ScriptOutput, ExternalServiceError> {
        let cmd = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
        let (exit_code, stdout, stderr) = if let Some(node_id) = member.node_id {
            let client = self.get_remote_client(node_id).await?;
            let params = crate::remote_service_client::RemoteExecParams {
                container_name: member.container_name.clone(),
                command: cmd,
                environment: HashMap::new(),
                user: Some(user.to_string()),
                detach: false,
            };
            let result = retry_node_busy(&MEMBER_EXEC_BUSY_BACKOFF, || {
                client.exec_in_service(params.clone())
            })
            .await?;
            (result.exit_code, result.stdout, result.stderr)
        } else {
            self.exec_in_local_container(&member.container_name, &cmd, Some(user))
                .await?
        };
        Ok(ScriptOutput {
            exit_code,
            stdout,
            stderr,
        })
    }

    /// The switchover host of a cluster: its members and how to reach its
    /// monitor from this process.
    async fn switchover_host(&self, service_id: i32) -> Result<ManagerHost<'_>, String> {
        let members = service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .all(self.db.as_ref())
            .await
            .map_err(|e| format!("could not load the cluster's members: {e}"))?;
        let monitor = members
            .iter()
            .find(|m| is_role_monitor(&m.role))
            .ok_or_else(|| "the cluster has no monitor member".to_string())?;
        let monitor_host = control_plane_member_dial_host(
            self.db.as_ref(),
            monitor.node_id,
            &monitor.container_name,
        )
        .await
        .map_err(|reason| format!("the failover monitor cannot be reached: {reason}"))?;
        let monitor_port = monitor.port.unwrap_or(5432);
        let auth = crate::externalsvc::postgres_cluster::load_cluster_auth_secrets(
            self.db.as_ref(),
            self.encryption_service.as_ref(),
            service_id,
        )
        .await
        .map_err(|e| format!("could not load the monitor's credentials: {e}"))?;
        Ok(ManagerHost {
            manager: self,
            service_id,
            members,
            monitor_host,
            monitor_port,
            auth,
        })
    }

    /// Promote a replica to primary: a planned switchover that keeps every
    /// acknowledged write (F-ha-21).
    ///
    /// Refuses unless the failover monitor shows the primary settled and
    /// replicating synchronously and the member a healthy, caught-up
    /// secondary. Then makes the primary read-only, ends its sessions, waits
    /// until the member has flushed the primary's last write, and asks the
    /// monitor to promote it. Returns within well under a minute; the rest of
    /// the promotion is followed in the background and shown in the cluster
    /// health report ([`Self::switchover_status`]).
    pub async fn promote_cluster_member(
        &self,
        service_id: i32,
        member_id: i32,
    ) -> Result<SwitchoverStatus, ExternalServiceError> {
        info!(service_id, member_id, "Switchover requested");
        let service = self.get_service(service_id).await?;
        let invalid =
            |reason: String| ExternalServiceError::ParameterValidationFailed { service_id, reason };
        if service.topology != "cluster" {
            return Err(invalid(
                "promote_cluster_member is only valid for cluster topology services".to_string(),
            ));
        }
        if service.service_type != "postgres" {
            return Err(invalid(format!(
                "promote_cluster_member is only supported for Postgres clusters (got '{}')",
                service.service_type
            )));
        }
        let member = service_members::Entity::find_by_id(member_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(ExternalServiceError::ClusterMemberNotFound {
                service_id,
                member_id,
            })?;
        if member.service_id != service_id {
            return Err(invalid(format!(
                "Member {} does not belong to service {} (it belongs to {})",
                member_id, service_id, member.service_id
            )));
        }
        if is_role_monitor(&member.role) {
            return Err(invalid(
                "Cannot promote the monitor — it is not a data node".to_string(),
            ));
        }
        if self.member_is_live_primary(&service, &member).await? {
            return Err(invalid(format!(
                "Member {} is already the primary; nothing to do",
                member.container_name
            )));
        }
        super::unwritable_primary::standby_member_allows_promotion(&member)
            .map_err(|reason| invalid(format!("{reason}; start it before promoting")))?;

        let target = member.container_name.clone();
        if let Err(running) = self.switchovers.begin(service_id, &target) {
            return Err(ExternalServiceError::SwitchoverRefused {
                service_id,
                member: target,
                reason: format!(
                    "a switchover to '{}' is already running ({})",
                    running.target, running.detail
                ),
            });
        }
        let registry = self.switchovers.clone();
        let refuse = |reason: String| {
            registry.update(service_id, |status| {
                status.phase = SwitchoverPhase::Refused;
                status.detail =
                    format!("Switchover to '{target}' refused, nothing changed: {reason}");
            });
            ExternalServiceError::SwitchoverRefused {
                service_id,
                member: target.clone(),
                reason,
            }
        };

        let host = match self.switchover_host(service_id).await {
            Ok(host) => host,
            Err(reason) => return Err(refuse(reason)),
        };
        let names = monitor_names(&member);
        let timings = SwitchoverTimings::default();
        let on_stage = |stage: SwitchoverStage| {
            registry.update(service_id, |status| {
                status.phase = stage.into();
                status.detail = match stage {
                    SwitchoverStage::Preflight => {
                        "Checking that the failover monitor shows a safe state".to_string()
                    }
                    SwitchoverStage::Fence => {
                        "Making the primary read-only and ending its sessions".to_string()
                    }
                    SwitchoverStage::CatchUp => {
                        format!("Waiting for '{target}' to flush the primary's last write")
                    }
                    SwitchoverStage::Promote => {
                        format!("Asking the failover monitor to promote '{target}'")
                    }
                };
            })
        };
        let started = start_switchover(
            &host,
            &target,
            |name| names.iter().any(|n| n == name),
            &timings,
            &on_stage,
        )
        .await;
        let started = match started {
            Ok(started) => started,
            Err(error) => {
                let (phase, detail) = failure_status(&error, &target);
                registry.update(service_id, |status| {
                    status.phase = phase;
                    status.detail = detail.clone();
                });
                warn!(service_id, member_id, target = %target, %detail, "Switchover did not start");
                return Err(match error {
                    SwitchoverError::Refused(refusal) => ExternalServiceError::SwitchoverRefused {
                        service_id,
                        member: target,
                        reason: refusal.to_string(),
                    },
                    SwitchoverError::Failed {
                        stage,
                        primary,
                        reason,
                        primary_after,
                    } => ExternalServiceError::SwitchoverFailed {
                        service_id,
                        member: target,
                        stage: stage.as_str(),
                        reason,
                        outcome: primary_after.describe(&primary),
                    },
                });
            }
        };

        let fence_lsn = format_lsn(started.fence_lsn);
        info!(
            service_id,
            member_id,
            primary = %started.primary,
            target = %started.target,
            fence_lsn = %fence_lsn,
            sessions_ended = started.sessions_ended,
            "Switchover: the monitor took the promotion; the old primary stays read-only until it is demoted"
        );
        registry.update(service_id, |status| {
            status.phase = SwitchoverPhase::WaitingForPromotion;
            status.previous_primary = Some(started.primary.clone());
            status.fence_lsn = Some(fence_lsn.clone());
            status.detail = format!(
                "'{}' is read-only ({} sessions ended) and '{}' has every write it acknowledged \
                 (up to {fence_lsn}); the failover monitor is promoting '{}'. Writes fail until \
                 it takes them, usually within seconds and at most about 30 s",
                started.primary, started.sessions_ended, started.target, started.target
            );
        });
        let Some(status) = registry.switchover(service_id) else {
            return Err(ExternalServiceError::InternalError {
                reason: format!("the switchover status of cluster service {service_id} vanished"),
            });
        };

        // Follow the rest in the background: the request returns now.
        let manager = self.clone();
        tokio::spawn(async move {
            let host = match manager.switchover_host(service_id).await {
                Ok(host) => host,
                Err(reason) => {
                    error!(service_id, %reason, "Cannot follow the switchover; the old primary stays read-only until the monitor demotes it");
                    manager.switchovers.update(service_id, |status| {
                        status.phase = SwitchoverPhase::Stalled;
                        status.detail = format!(
                            "Temps cannot follow the promotion ({reason}); '{}' stays read-only",
                            started.primary
                        );
                    });
                    return;
                }
            };
            let end = supervise_promotion(&host, &started, &timings).await;
            let (phase, detail) = match &end {
                PromotionEnd::Completed => (
                    SwitchoverPhase::Completed,
                    format!(
                        "'{}' is the primary; '{}' rejoins as its standby",
                        started.target, started.primary
                    ),
                ),
                PromotionEnd::Abandoned { primary_after } => (
                    SwitchoverPhase::Abandoned,
                    format!(
                        "The failover monitor kept '{}' as primary instead of promoting '{}'. {}",
                        started.primary,
                        started.target,
                        primary_after.describe(&started.primary)
                    ),
                ),
                PromotionEnd::Stalled { last_seen } => (
                    SwitchoverPhase::Stalled,
                    format!(
                        "The promotion of '{}' did not finish within {}s ({last_seen}). '{}' stays \
                         read-only so it cannot take writes the new primary would lose",
                        started.target,
                        timings.promotion.as_secs(),
                        started.primary
                    ),
                ),
            };
            match phase {
                SwitchoverPhase::Completed => info!(service_id, %detail, "Switchover completed"),
                _ => warn!(service_id, %detail, "Switchover did not complete"),
            }
            manager.switchovers.update(service_id, |status| {
                status.phase = phase;
                status.detail = detail;
            });
        });

        Ok(status)
    }

    /// The last switchover of `service_id` and the members fenced now.
    pub fn switchover_status(
        &self,
        service_id: i32,
    ) -> (Option<SwitchoverStatus>, Vec<FencedMemberStatus>) {
        (
            self.switchovers.switchover(service_id),
            self.switchovers.fenced_members(service_id),
        )
    }

    /// The member of `service_id` the monitor calls `nodename`.
    async fn member_by_monitor_name(
        &self,
        service_id: i32,
        nodename: &str,
    ) -> Result<service_members::Model, String> {
        service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .all(self.db.as_ref())
            .await
            .map_err(|e| format!("could not load the cluster's members: {e}"))?
            .into_iter()
            .find(|m| monitor_names(m).iter().any(|name| name == nodename))
            .ok_or_else(|| format!("no member the failover monitor calls '{nodename}'"))
    }
}

#[async_trait::async_trait]
impl crate::externalsvc::postgres_role_reconciler::MemberFence for ExternalServiceManager {
    async fn fence(&self, service_id: i32, node: &MonitorNode) -> Result<FenceReport, String> {
        let member = self
            .member_by_monitor_name(service_id, &node.nodename)
            .await?;
        let output = self
            .run_script_in_member(&member, FENCE_SCRIPT)
            .await
            .map_err(|e| e.to_string())?;
        if output.exit_code != 0 {
            return Err(format!(
                "the fence exited with {}: {}",
                output.exit_code,
                output.stderr.trim()
            ));
        }
        let report = parse_fence(&output.stdout)?;
        self.switchovers.fenced(
            service_id,
            &node.nodename,
            format!(
                "The failover monitor is demoting it (goal '{}') but it still reported '{}', so \
                 it could take writes the new primary would never see",
                node.goal_state, node.reported_state
            ),
        );
        Ok(report)
    }

    async fn restore_if_fenced(
        &self,
        service_id: i32,
        node: &MonitorNode,
    ) -> Result<RestoreOutcome, String> {
        let member = self
            .member_by_monitor_name(service_id, &node.nodename)
            .await?;
        let output = self
            .run_script_in_member(&member, RESTORE_IF_FENCED_SCRIPT)
            .await
            .map_err(|e| e.to_string())?;
        if output.exit_code != 0 {
            return Err(format!(
                "the read-write check exited with {}: {}",
                output.exit_code,
                output.stderr.trim()
            ));
        }
        parse_restore(&output.stdout)
    }

    async fn repair_rejoin(&self, service_id: i32, node: &MonitorNode) -> Result<u64, String> {
        use crate::externalsvc::postgres_cluster_walg_backup::CLUSTER_PGDATA;
        use crate::externalsvc::postgres_walg_backup::{
            ownership_repair_command, parse_ownership_repair,
        };
        let member = self
            .member_by_monitor_name(service_id, &node.nodename)
            .await?;
        // As root: only root can give back what root owns.
        let output = self
            .run_script_in_member_as(&member, "root", &ownership_repair_command(CLUSTER_PGDATA))
            .await
            .map_err(|e| e.to_string())?;
        match (output.exit_code, parse_ownership_repair(&output.stdout)) {
            (0, Some(repaired)) => Ok(repaired),
            _ => Err(format!(
                "the data directory's ownership repair exited with {}: {}",
                output.exit_code,
                output.stderr.trim()
            )),
        }
    }

    fn switchover_active(&self, service_id: i32) -> bool {
        self.switchovers.active(service_id)
    }

    fn still_fenced(&self, service_id: i32, nodenames: &[&str]) {
        self.switchovers.retain_fenced(service_id, nodenames);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_switchover_runs_per_cluster() {
        let registry = SwitchoverRegistry::default();
        registry.begin(7, "pg-2").expect("first");
        let running = registry.begin(7, "pg-3").expect_err("second refused");
        assert_eq!(running.target, "pg-2");
        assert!(registry.active(7));
        // Another cluster is independent.
        registry.begin(8, "other").expect("other cluster");

        registry.update(7, |s| s.phase = SwitchoverPhase::Completed);
        assert!(!registry.active(7));
        registry.begin(7, "pg-3").expect("after the first ended");
        assert_eq!(
            registry.switchover(7).map(|s| s.target),
            Some("pg-3".into())
        );
    }

    #[test]
    fn every_end_phase_lets_a_new_switchover_start() {
        for phase in [
            SwitchoverPhase::Completed,
            SwitchoverPhase::Refused,
            SwitchoverPhase::Failed,
            SwitchoverPhase::Abandoned,
            SwitchoverPhase::Stalled,
        ] {
            assert!(!phase.is_active(), "{phase:?}");
        }
        for phase in [
            SwitchoverPhase::Preflight,
            SwitchoverPhase::Fence,
            SwitchoverPhase::CatchUp,
            SwitchoverPhase::Promote,
            SwitchoverPhase::WaitingForPromotion,
        ] {
            assert!(phase.is_active(), "{phase:?}");
        }
    }

    #[test]
    fn fenced_members_keep_their_first_time_and_drop_once_no_longer_stuck() {
        let registry = SwitchoverRegistry::default();
        registry.fenced(7, "pg-1", "first".into());
        let since = registry.fenced_members(7)[0].since;
        registry.fenced(7, "pg-1", "again".into());
        let fenced = registry.fenced_members(7);
        assert_eq!(fenced.len(), 1);
        assert_eq!(
            (fenced[0].reason.as_str(), fenced[0].since),
            ("first", since)
        );

        registry.fenced(7, "pg-2", "other".into());
        registry.retain_fenced(7, &["pg-2"]);
        let names: Vec<String> = registry
            .fenced_members(7)
            .into_iter()
            .map(|f| f.member)
            .collect();
        assert_eq!(names, ["pg-2"]);
    }

    #[test]
    fn a_failure_says_what_state_the_primary_is_in() {
        use crate::externalsvc::postgres_switchover::driver::PrimaryAfterFailure;
        let (phase, detail) = failure_status(
            &SwitchoverError::Failed {
                stage: SwitchoverStage::CatchUp,
                primary: "pg-1".into(),
                reason: "'pg-2' did not flush".into(),
                primary_after: PrimaryAfterFailure::WritableAgain,
            },
            "pg-2",
        );
        assert_eq!(phase, SwitchoverPhase::Failed);
        assert!(detail.contains("stopped at catch-up"), "{detail}");
        assert!(detail.contains("writable again"), "{detail}");

        let (phase, detail) = failure_status(
            &SwitchoverError::Refused(
                crate::externalsvc::postgres_switchover::SwitchoverRefusal::TargetNotCandidate {
                    target: "pg-2".into(),
                },
            ),
            "pg-2",
        );
        assert_eq!(phase, SwitchoverPhase::Refused);
        assert!(detail.contains("nothing changed"), "{detail}");
    }
}
