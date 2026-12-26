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
use std::future::Future;
use std::sync::Arc;
use temps_service_protocol::ServiceOperation;

use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use temps_entities::service_members;
use tracing::{error, info, warn};
use utoipa::ToSchema;

use super::cluster_members::{monitor_names, retry_node_busy, MEMBER_EXEC_BUSY_BACKOFF};
use super::unwritable_primary::UnwritablePrimaryFailoverError;
use crate::externalsvc::postgres_role_reconciler::{query_monitor, MonitorNode, SwitchoverEpoch};
use crate::externalsvc::postgres_switchover::command::{
    CommandError, MemberScriptError, OperationRefusal, PROMOTION_OUTCOME_SETTLES,
};
use crate::externalsvc::postgres_switchover::driver::{
    lift_fence_once_standby, start_switchover, supervise_promotion, OldPrimaryFence,
    PrimaryAfterFailure, PromotionEnd, ScriptOutput, SwitchoverError, SwitchoverHost,
    SwitchoverStage, SwitchoverStarted, SwitchoverTimings,
};
use crate::externalsvc::postgres_switchover::fence::{
    parse_fence, parse_restore, FenceReport, FenceToken, RestoreOutcome,
};
use crate::externalsvc::postgres_switchover::{
    format_lsn, perform_promotion_on_monitor, primary_may_resume_writes, stuck_demotions,
    SwitchoverRefusal,
};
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
    /// The monitor undid the promotion, but Temps could not lift the old
    /// primary's fence (or the monitor did not confirm it may take writes):
    /// it stays read-only until the write guard lifts it. `detail` says why.
    AbandonedReadOnly,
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
    /// Switchovers begun since the process started.
    begun: u64,
    /// Held by a switchover's start and by the write guard's restore of a
    /// fenced primary, so neither runs inside the other.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// Until when a promotion call sent to the monitor may still commit
    /// ([`PromotionCall`]): a restore before then could read the monitor
    /// from before it did.
    promotion_may_commit_until: Option<tokio::time::Instant>,
    /// The primary the health check last found refusing the app's writes,
    /// and when it first did (F-ha-23).
    refusing: Option<(String, DateTime<Utc>)>,
    /// The members a switchover's fence is still on, by member: set when
    /// it fences them, removed once that fence is known lifted. The cause a
    /// refusal is reported with, never inferred from the last switchover's
    /// status, which outlives its fence.
    switchover_fences: BTreeMap<String, SwitchoverFence>,
    /// How many switchover fence records were written: each record keeps
    /// its number, so a health check's reading can tell a record written
    /// after its app login began ([`AccessProbe`]).
    fence_records: u64,
}

/// When a health check's app login to the primary began, in switchover
/// fence records written ([`SwitchoverRegistry::access_probe_begins`]): a
/// writable reading clears only a record written before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessProbe(u64);

/// A fence a switchover put on a member and has not lifted.
#[derive(Debug, Clone)]
struct SwitchoverFence {
    switchover: u64,
    /// Its number among the cluster's fence records.
    recorded: u64,
    target: String,
    since: DateTime<Utc>,
    state: SwitchoverFenceState,
}

/// Why a switchover's fence is still on its member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchoverFenceState {
    /// The monitor is promoting the target.
    Promoting,
    /// The target was promoted; the member had not come back as a standby
    /// whose fence could be lifted.
    Completed,
    /// The monitor kept the member as primary, and the fence could not be
    /// lifted (or may have been applied again after the lift).
    Abandoned,
    /// The promotion did not finish in time; the member stays read-only.
    Stalled,
    /// The switchover stopped at `stage`, before the monitor took the
    /// promotion, and its fence was not lifted (`kept`).
    NotStarted {
        stage: SwitchoverStage,
        kept: FenceKeptAfterFailure,
    },
}

/// Why a switchover that stopped before the promotion left its fence on
/// the old primary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceKeptAfterFailure {
    /// The failover monitor did not confirm the member may take writes
    /// again ([`PrimaryAfterFailure::KeptReadOnly`]).
    Unconfirmed,
    /// Lifting it failed ([`PrimaryAfterFailure::StillReadOnly`]).
    LiftFailed,
    /// It was lifted, but an earlier re-application may still land
    /// ([`PrimaryAfterFailure::MayBeFencedAgain`]).
    MayApplyAgain,
}

impl SwitchoverFence {
    fn cause(&self) -> String {
        let at = self.since.format("%Y-%m-%dT%H:%M:%SZ");
        let target = &self.target;
        match self.state {
            SwitchoverFenceState::Promoting => format!(
                "Temps fenced it at {at} for the switchover to '{target}', which is promoting \
                 '{target}'"
            ),
            SwitchoverFenceState::Completed => format!(
                "Temps fenced it at {at} as the old primary of the switchover to '{target}', \
                 and it was promoted again before the fence was lifted"
            ),
            SwitchoverFenceState::Abandoned => format!(
                "Temps fenced it at {at} for the switchover to '{target}', which the failover \
                 monitor abandoned, and the fence is still on it"
            ),
            SwitchoverFenceState::Stalled => format!(
                "Temps fenced it at {at} for the switchover to '{target}', whose promotion did \
                 not finish, so it cannot take writes the new primary would lose"
            ),
            SwitchoverFenceState::NotStarted { stage, kept } => {
                let why = match kept {
                    FenceKeptAfterFailure::Unconfirmed => {
                        "the failover monitor did not confirm it may take writes again, so the \
                         fence is still on it"
                    }
                    FenceKeptAfterFailure::LiftFailed => {
                        "lifting the fence failed, so it is still on it"
                    }
                    FenceKeptAfterFailure::MayApplyAgain => {
                        "the fence was lifted, but an earlier re-application of it may have \
                         landed after the lift"
                    }
                };
                format!(
                    "Temps fenced it at {at} for the switchover to '{target}', which stopped at \
                     the {stage} step before any promotion; {why}"
                )
            }
        }
    }
}

/// Each cluster's last switchover and fenced members, in memory: a
/// switchover lasts seconds to a couple of minutes, and the fence itself
/// lives in the member's configuration, not here. Shared by every clone of
/// the manager. Its lock is never held across an `.await`; each cluster's
/// `gate` is.
#[derive(Debug)]
pub struct SwitchoverRegistry {
    clusters: std::sync::Mutex<HashMap<i32, ClusterSwitchoverState>>,
    /// This process's id in every [`FenceToken`] it writes.
    process: u64,
    /// The last number given to a fence or lift this process issued
    /// ([`Self::issue_token`]).
    issued: std::sync::atomic::AtomicU64,
}

impl Default for SwitchoverRegistry {
    fn default() -> Self {
        Self {
            clusters: Default::default(),
            process: rand::random(),
            issued: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl SwitchoverRegistry {
    fn with<T>(&self, service_id: i32, f: impl FnOnce(&mut ClusterSwitchoverState) -> T) -> T {
        let mut clusters = self
            .clusters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(clusters.entry(service_id).or_default())
    }

    /// Record a new switchover to `target` and return its number, unless one
    /// is running: then the running one. Waits for a write-guard restore in flight on the cluster
    /// ([`Self::unless_switchover_began`]), so that restore cannot lift the
    /// fence this switchover sets.
    pub async fn begin(&self, service_id: i32, target: &str) -> Result<u64, Box<SwitchoverStatus>> {
        let gate = self.with(service_id, |state| state.gate.clone());
        let _held = gate.lock().await;
        self.with(service_id, |state| {
            if let Some(running) = state.switchover.as_ref().filter(|s| s.phase.is_active()) {
                return Err(Box::new(running.clone()));
            }
            state.begun += 1;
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
            Ok(state.begun)
        })
    }

    /// Change the status of switchover number `switchover` (what
    /// [`Self::begin`] returned), unless a later one has begun since: a task
    /// that outlived its switchover never changes the next one's status.
    pub fn update(
        &self,
        service_id: i32,
        switchover: u64,
        change: impl FnOnce(&mut SwitchoverStatus),
    ) {
        self.with(service_id, |state| {
            if state.begun != switchover {
                return;
            }
            if let Some(status) = state.switchover.as_mut() {
                change(status);
                status.updated_at = Utc::now();
            }
        })
    }

    /// Whether a switchover of `service_id` is running.
    pub fn active(&self, service_id: i32) -> bool {
        self.epoch(service_id).active
    }

    /// Whether a switchover of `service_id` is running, and how many began.
    pub fn epoch(&self, service_id: i32) -> SwitchoverEpoch {
        self.with(service_id, |state| SwitchoverEpoch {
            active: state
                .switchover
                .as_ref()
                .is_some_and(|s| s.phase.is_active()),
            begun: state.begun,
            process: self.process,
        })
    }

    /// The token of a fence or lift issued now: this process and the next
    /// number, so whatever it issues later is newer. A lift that runs late
    /// (its caller stopped waiting) then leaves alone a fence issued after
    /// it, whether a switchover's or a write-guard pass's, even when no
    /// switchover began in between.
    pub fn issue_token(&self) -> FenceToken {
        FenceToken {
            process: self.process,
            issued: self
                .issued
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
        }
    }

    /// Record that a promotion call of `service_id` is being sent, or has
    /// just ended or been abandoned: it may commit for
    /// [`PROMOTION_OUTCOME_SETTLES`] from now.
    fn promotion_call(&self, service_id: i32) {
        let until = tokio::time::Instant::now() + PROMOTION_OUTCOME_SETTLES;
        self.with(service_id, |state| {
            state.promotion_may_commit_until = Some(
                state
                    .promotion_may_commit_until
                    .map_or(until, |earlier| earlier.max(until)),
            )
        })
    }

    /// Run `restore` unless a switchover of `service_id` is running or began
    /// after `seen` was read, or a promotion call it sent may still commit:
    /// then `None`, and `restore` never runs (the write guard tries again on
    /// its next pass). So a restore's monitor read always begins after any
    /// promotion's outcome is final, however the switchover that sent it
    /// ended. A switchover's [`Self::begin`] waits until `restore` has
    /// finished.
    pub async fn unless_switchover_began<T>(
        &self,
        service_id: i32,
        seen: SwitchoverEpoch,
        restore: impl Future<Output = T>,
    ) -> Option<T> {
        let gate = self.with(service_id, |state| state.gate.clone());
        let _held = gate.lock().await;
        let now = self.epoch(service_id);
        let promotion_may_commit = self.with(service_id, |state| {
            state
                .promotion_may_commit_until
                .is_some_and(|until| tokio::time::Instant::now() < until)
        });
        if now.active || now.begun != seen.begun || promotion_may_commit {
            return None;
        }
        Some(restore.await)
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

    /// Record that switchover number `switchover` (to `target`, begun at
    /// `since`) left its fence on `member`, and why. Replaces what an
    /// earlier switchover recorded for it.
    pub fn switchover_fence_kept(
        &self,
        service_id: i32,
        switchover: u64,
        member: &str,
        target: &str,
        since: DateTime<Utc>,
        state: SwitchoverFenceState,
    ) {
        self.with(service_id, |state_of| {
            state_of.fence_records += 1;
            let recorded = state_of.fence_records;
            state_of.switchover_fences.insert(
                member.to_string(),
                SwitchoverFence {
                    switchover,
                    recorded,
                    target: target.to_string(),
                    since,
                    state,
                },
            );
        })
    }

    /// Record what switchover number `switchover` (to `target`, begun at
    /// `since`), which stopped before the promotion with `error`, left on
    /// the old primary: a fence it did not lift is the cause of that
    /// primary's refusals, dated from `since`, until a writable reading or a
    /// later switchover replaces it. A lift that succeeded leaves no fence
    /// but a later switchover's (the lift leaves those alone), so it clears
    /// the record of this switchover or any earlier one. The same goes for
    /// the target, whose own earlier fence was lifted once the preflight
    /// checks passed.
    pub fn switchover_failed_to_start(
        &self,
        service_id: i32,
        switchover: u64,
        target: &str,
        since: DateTime<Utc>,
        error: &SwitchoverError,
    ) {
        let (stage, primary, primary_after) = match error {
            SwitchoverError::Failed {
                stage,
                primary,
                primary_after,
                ..
            } => (stage, primary, primary_after),
            SwitchoverError::Refused(refusal) => {
                if let SwitchoverRefusal::OperationRefused {
                    lifted_from: Some(member),
                    ..
                } = refusal
                {
                    self.switchover_fence_lifted_by(service_id, switchover, member);
                }
                return;
            }
        };
        if *stage != SwitchoverStage::Preflight {
            self.switchover_fence_lifted_by(service_id, switchover, target);
        }
        let kept = match primary_after {
            PrimaryAfterFailure::Untouched => return,
            PrimaryAfterFailure::WritableAgain => {
                return self.switchover_fence_lifted_by(service_id, switchover, primary);
            }
            PrimaryAfterFailure::KeptReadOnly { .. } => FenceKeptAfterFailure::Unconfirmed,
            PrimaryAfterFailure::StillReadOnly { .. } => FenceKeptAfterFailure::LiftFailed,
            PrimaryAfterFailure::MayBeFencedAgain { .. } => FenceKeptAfterFailure::MayApplyAgain,
        };
        self.switchover_fence_kept(
            service_id,
            switchover,
            primary,
            target,
            since,
            SwitchoverFenceState::NotStarted {
                stage: *stage,
                kept,
            },
        );
    }

    /// Record that switchover number `switchover` left `member` without the
    /// fence it or any earlier one put there. A later one's record is kept.
    fn switchover_fence_lifted_by(&self, service_id: i32, switchover: u64, member: &str) {
        self.with(service_id, |state| {
            if state
                .switchover_fences
                .get(member)
                .is_some_and(|fence| fence.switchover <= switchover)
            {
                state.switchover_fences.remove(member);
            }
        })
    }

    /// Record that the fence switchover number `switchover` put on `member`
    /// is gone. A later switchover's record is left alone.
    pub fn switchover_fence_lifted(&self, service_id: i32, switchover: u64, member: &str) {
        self.with(service_id, |state| {
            if state
                .switchover_fences
                .get(member)
                .is_some_and(|fence| fence.switchover == switchover)
            {
                state.switchover_fences.remove(member);
            }
        })
    }

    /// Record that whatever switchover fence `member` carried is gone (a
    /// switchover's preflight lifted it before promoting the member).
    pub fn forget_switchover_fence(&self, service_id: i32, member: &str) {
        self.with(service_id, |state| {
            state.switchover_fences.remove(member);
        })
    }

    /// Taken just before the health check's app login to the primary, and
    /// passed to [`Self::note_primary_access`] with what it found.
    pub fn access_probe_begins(&self, service_id: i32) -> AccessProbe {
        self.with(service_id, |state| AccessProbe(state.fence_records))
    }

    /// Record what the health check's app login to `primary` found
    /// (`access`, `None` when it said nothing either way), and, while it
    /// refuses the app's writes, since when and why (F-ha-23): when Temps
    /// fenced it, if this process did and that fence is still on it (the
    /// write guard fenced it while it was being demoted, or a switchover
    /// did and has not lifted it), otherwise when the health check first
    /// saw it refusing. A writable primary carries no fence, so it clears
    /// both what was seen and any switchover fence recorded for it before
    /// the login began (`probe`): a switchover may fence it while the check
    /// is still running, and that reading is then out of date.
    pub fn note_primary_access(
        &self,
        service_id: i32,
        primary: Option<&str>,
        access: Option<PrimaryAppAccess>,
        probe: AccessProbe,
    ) -> Option<PrimaryRefusal> {
        self.with(service_id, |state| {
            let primary = match (primary, access) {
                (Some(primary), Some(PrimaryAppAccess::Rejected | PrimaryAppAccess::ReadOnly)) => {
                    primary
                }
                // Nothing learned: keep what was seen.
                (Some(_), None) => return None,
                (Some(primary), Some(PrimaryAppAccess::Writable)) => {
                    if state
                        .switchover_fences
                        .get(primary)
                        .is_some_and(|fence| fence.recorded <= probe.0)
                    {
                        state.switchover_fences.remove(primary);
                    }
                    state.refusing = None;
                    return None;
                }
                (None, _) => {
                    state.refusing = None;
                    return None;
                }
            };
            let seen = match &state.refusing {
                Some((member, since)) if member == primary => *since,
                _ => {
                    let now = Utc::now();
                    state.refusing = Some((primary.to_string(), now));
                    now
                }
            };
            let guard_fence = state.fenced.get(primary).map(|fenced| {
                (
                    fenced.since,
                    format!(
                        "Temps' write guard fenced it at {}: {}",
                        fenced.since.format("%Y-%m-%dT%H:%M:%SZ"),
                        fenced.reason
                    ),
                )
            });
            let switchover_fence = state
                .switchover_fences
                .get(primary)
                .map(|fence| (fence.since, fence.cause()));
            Some(match guard_fence.or(switchover_fence) {
                Some((fenced_at, cause)) => PrimaryRefusal {
                    since: fenced_at.min(seen),
                    cause: Some(cause),
                },
                None => PrimaryRefusal {
                    since: seen,
                    cause: None,
                },
            })
        })
    }
}

/// The phase and sentence a followed promotion ends with.
fn promotion_end_status(
    end: &PromotionEnd,
    started: &SwitchoverStarted,
    timings: &SwitchoverTimings,
) -> (SwitchoverPhase, String) {
    match end {
        PromotionEnd::Completed => (
            SwitchoverPhase::Completed,
            format!(
                "'{}' is the primary; '{}' rejoins as its standby, and its read-only fence is \
                 lifted once it has",
                started.target, started.primary
            ),
        ),
        PromotionEnd::Abandoned { primary_after } => (
            if *primary_after == PrimaryAfterFailure::WritableAgain {
                SwitchoverPhase::Abandoned
            } else {
                SwitchoverPhase::AbandonedReadOnly
            },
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
    }
}

/// The phase and sentence a failed switchover ends with.
fn failure_status(error: &SwitchoverError, target: &str) -> (SwitchoverPhase, String) {
    match error {
        SwitchoverError::Refused(refusal) => {
            let changed = match refusal {
                SwitchoverRefusal::OperationRefused {
                    lifted_from: Some(member),
                    ..
                } => format!(
                    "the primary was not changed, and a read-only fence '{member}' kept from an \
                     earlier switchover was lifted"
                ),
                _ => "nothing changed".to_string(),
            };
            (
                SwitchoverPhase::Refused,
                format!("Switchover to '{target}' refused, {changed}: {refusal}"),
            )
        }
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

/// The error a promotion that did not start answers with. A member's node that
/// does not run a step keeps its own answer, the one every endpoint gives.
fn start_failure(service_id: i32, member: String, error: SwitchoverError) -> ExternalServiceError {
    match error {
        SwitchoverError::Refused(SwitchoverRefusal::OperationRefused {
            refusal,
            lifted_from: None,
            ..
        }) => refusal.into(),
        SwitchoverError::Refused(SwitchoverRefusal::OperationRefused {
            refusal,
            lifted_from: Some(target),
            ..
        }) => {
            let reason = match &refusal {
                OperationRefusal::HostPolicy(denied) => {
                    denied.to_string().trim_end_matches('.').to_string()
                }
                OperationRefusal::AgentOutdated { .. } => {
                    format!("{refusal}; update the node's agent to this version and try again")
                }
            };
            ExternalServiceError::SwitchoverRefusedAfterLift {
                target,
                refusal: reason,
                source: Box::new(refusal.into()),
            }
        }
        SwitchoverError::Refused(refusal) => ExternalServiceError::SwitchoverRefused {
            service_id,
            member,
            reason: refusal.to_string(),
        },
        SwitchoverError::Failed {
            stage,
            primary,
            reason,
            primary_after,
        } => ExternalServiceError::SwitchoverFailed {
            service_id,
            member,
            stage: stage.as_str(),
            reason,
            outcome: primary_after.describe(&primary),
        },
    }
}

/// Why Temps cannot reach a cluster's monitor or one of its members for a
/// switchover or the write guard.
#[derive(Debug, thiserror::Error)]
pub enum SwitchoverHostError {
    #[error("could not load the members of cluster service {service_id}: {source}")]
    Members {
        service_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("cluster service {service_id} has no monitor member")]
    NoMonitor { service_id: i32 },
    #[error(
        "the failover monitor of cluster service {service_id} ('{container}') cannot be \
         reached: {reason}"
    )]
    MonitorUnreachable {
        service_id: i32,
        container: String,
        reason: String,
    },
    #[error("could not load the monitor credentials of cluster service {service_id}: {source}")]
    Credentials {
        service_id: i32,
        #[source]
        source: crate::externalsvc::postgres_cluster::ClusterAuthError,
    },
    #[error("cluster service {service_id} has no member the failover monitor calls '{nodename}'")]
    UnknownMember { service_id: i32, nodename: String },
}

/// The member of cluster service `service_id` the monitor calls `nodename`.
fn member_called(
    members: &[service_members::Model],
    service_id: i32,
    nodename: &str,
) -> Result<service_members::Model, SwitchoverHostError> {
    members
        .iter()
        .find(|m| monitor_names(m).iter().any(|name| name == nodename))
        .cloned()
        .ok_or_else(|| SwitchoverHostError::UnknownMember {
            service_id,
            nodename: nodename.to_string(),
        })
}

/// The platform side of a switchover of one cluster.
struct ManagerHost<'a> {
    manager: &'a ExternalServiceManager,
    service_id: i32,
    /// The member a switchover promotes: its row and the cluster's are held
    /// through the promotion call, so a removal or a lifecycle action cannot
    /// start meanwhile, and a member no longer `running` is not promoted.
    target_member_id: Option<i32>,
    members: Vec<service_members::Model>,
    monitor_host: String,
    monitor_port: i32,
    auth: Option<crate::externalsvc::postgres_cluster::ClusterAuthSecrets>,
}

impl ManagerHost<'_> {
    fn member(&self, nodename: &str) -> Result<service_members::Model, SwitchoverHostError> {
        member_called(&self.members, self.service_id, nodename)
    }
}

/// The exit status the local exec reports when Docker gave none (the exec
/// had not finished when its result was read). A worker's agent answers
/// with an error instead, already an unknown outcome. A script killed by a
/// signal exits 128 + the signal, never below zero.
const NO_EXIT_STATUS: i64 = -1;

/// A finished exec as the script's output, or, when Docker gave no exit
/// status, an outcome unknown: the script may still be running, and a fence
/// that seemed to stop part way must not be undone as if it had stopped.
fn script_output(
    exit_code: i64,
    stdout: String,
    stderr: String,
) -> Result<ScriptOutput, CommandError> {
    if exit_code == NO_EXIT_STATUS {
        return Err(CommandError::OutcomeUnknown {
            command: "the member command".to_string(),
            reason: format!(
                "the exec reported no exit status, so the script may still be running \
                 (stderr: '{}')",
                stderr.trim()
            ),
        });
    }
    Ok(ScriptOutput {
        exit_code,
        stdout,
        stderr,
    })
}

/// A member command that failed, by what it may have done: a node agent
/// busy with other work ran nothing; any other failure may have come after
/// the command started.
fn member_command_error(error: ExternalServiceError) -> CommandError {
    match error {
        // The node never runs it: its host policy denies it, or its agent is
        // too old to have it.
        ExternalServiceError::HostPolicyDenied { source } => CommandError::TurnedDown {
            command: "the member command".to_string(),
            refusal: source.into(),
        },
        ExternalServiceError::ServiceOperationUnsupported { node, operation } => {
            CommandError::TurnedDown {
                command: "the member command".to_string(),
                refusal: OperationRefusal::AgentOutdated { node, operation },
            }
        }
        // Turned away before it ran: another operation holds the container,
        // or a parameter was refused.
        ExternalServiceError::NodeBusy { .. }
        | ExternalServiceError::InvalidServiceOperation { .. } => CommandError::NotStarted {
            command: "the member command".to_string(),
            reason: error.to_string(),
        },
        other => CommandError::OutcomeUnknown {
            command: "the member command".to_string(),
            reason: other.to_string(),
        },
    }
}

#[async_trait::async_trait]
impl SwitchoverHost for ManagerHost<'_> {
    async fn monitor_nodes(&self) -> Result<Vec<MonitorNode>, CommandError> {
        query_monitor(
            self.service_id,
            &self.monitor_host,
            self.monitor_port,
            self.auth.as_ref(),
        )
        .await
        .map_err(|error| CommandError::NotStarted {
            command: "reading the failover monitor".to_string(),
            reason: error.to_string(),
        })
    }

    async fn run_in_member(
        &self,
        nodename: &str,
        operation: &ServiceOperation,
    ) -> Result<ScriptOutput, CommandError> {
        let member = self
            .member(nodename)
            .map_err(|error| CommandError::NotStarted {
                command: "the member command".to_string(),
                reason: error.to_string(),
            })?;
        self.manager.run_switchover_step(&member, operation).await
    }

    async fn perform_promotion(
        &self,
        formation: &str,
        nodename: &str,
    ) -> Result<bool, CommandError> {
        let conn = crate::externalsvc::postgres_cluster::monitor_connection_string(
            &self.monitor_host,
            self.monitor_port,
            self.auth.as_ref(),
        );
        // Recorded when the call is sent and again when it ends, however it
        // ends (an answer, an error, or the driver abandoning it).
        let _call = PromotionCall::new(&self.manager.switchovers, self.service_id);
        let Some(member_id) = self.target_member_id else {
            return perform_promotion_on_monitor(&conn, formation, nodename).await;
        };
        let held = self
            .manager
            .with_running_cluster_held(
                self.service_id,
                Some(member_id),
                |reason| UnwritablePrimaryFailoverError::NotEligible {
                    service_id: self.service_id,
                    primary: "the fenced primary".to_string(),
                    standby: nodename.to_string(),
                    reason,
                },
                |_| async { Ok(perform_promotion_on_monitor(&conn, formation, nodename).await) },
            )
            .await;
        held_promotion_outcome(held, nodename)
    }

    fn fence_token(&self) -> FenceToken {
        self.manager.switchovers.issue_token()
    }
}

/// A promotion call in flight: recorded in the registry when it is sent and
/// again when it is dropped, so the write guard's restore waits until the
/// call can no longer commit ([`SwitchoverRegistry::unless_switchover_began`]).
struct PromotionCall<'a> {
    registry: &'a SwitchoverRegistry,
    service_id: i32,
}

impl<'a> PromotionCall<'a> {
    fn new(registry: &'a SwitchoverRegistry, service_id: i32) -> Self {
        registry.promotion_call(service_id);
        Self {
            registry,
            service_id,
        }
    }
}

impl Drop for PromotionCall<'_> {
    fn drop(&mut self) {
        self.registry.promotion_call(self.service_id);
    }
}

/// The promotion call's outcome, run under the cluster's and the target's
/// row locks: the call's own result once it ran; [`CommandError::NotStarted`]
/// when the locks could not be taken or the cluster or target no longer
/// qualified (nothing was asked); [`CommandError::OutcomeUnknown`] when the
/// call outlived the lock's bound and was abandoned while it may have been
/// running on the monitor.
fn held_promotion_outcome(
    held: Result<Result<bool, CommandError>, UnwritablePrimaryFailoverError>,
    nodename: &str,
) -> Result<bool, CommandError> {
    let command = || format!("promoting '{nodename}'");
    match held {
        Ok(called) => called,
        Err(error @ UnwritablePrimaryFailoverError::LockHeldTooLong { .. }) => {
            Err(CommandError::OutcomeUnknown {
                command: command(),
                reason: error.to_string(),
            })
        }
        Err(error) => Err(CommandError::NotStarted {
            command: command(),
            reason: error.to_string(),
        }),
    }
}

/// Run a switchover in its own task, so the request that asked for it can
/// be dropped (its client disconnected) without stopping it part way: it
/// always reaches a recorded outcome, keeping or lifting the fence by the
/// same rules. `run` sends the request's answer once the switchover has
/// started or stopped, then follows the promotion. If the task ends while
/// the switchover is still recorded as running (a panic, the runtime
/// shutting down), it is recorded failed, so the cluster is not left
/// claimed and the write guard may lift the fence once the monitor
/// confirms it. Resolves to `None` if the task ended without an answer.
fn spawn_switchover<T, F>(
    registry: Arc<SwitchoverRegistry>,
    service_id: i32,
    switchover: u64,
    run: impl FnOnce(tokio::sync::oneshot::Sender<T>) -> F,
) -> impl Future<Output = Option<T>>
where
    T: Send + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    struct EndRecorded {
        registry: Arc<SwitchoverRegistry>,
        service_id: i32,
        switchover: u64,
    }
    impl Drop for EndRecorded {
        fn drop(&mut self) {
            // Only this task's own switchover: once it recorded its end a
            // new one may have begun, which this must never fail.
            let now = self.registry.epoch(self.service_id);
            if now.active && now.begun == self.switchover {
                error!(
                    service_id = self.service_id,
                    "A switchover's task ended before it recorded an outcome"
                );
                self.registry
                    .update(self.service_id, self.switchover, |status| {
                        status.phase = SwitchoverPhase::Failed;
                        status.detail = format!(
                        "{} Temps stopped following it unexpectedly, so the old primary may still \
                         be read-only; the write guard lifts its fence once the failover monitor \
                         confirms it may take writes",
                        status.detail
                    );
                    });
            }
        }
    }
    let (answer, answered) = tokio::sync::oneshot::channel();
    let work = run(answer);
    let ended = EndRecorded {
        registry,
        service_id,
        switchover,
    };
    let task = tokio::spawn(async move {
        let _ended = ended;
        work.await;
    });
    async move {
        let answer = answered.await.ok();
        if answer.is_none() {
            // The task ended without answering: once it has, its end is
            // recorded. Dropping this future still leaves the task running.
            let _ = task.await;
        }
        answer
    }
}

impl ExternalServiceManager {
    /// Run `operation` in `member`'s container, through the node's agent for
    /// a member on a worker, saying what a failure may have done.
    pub(super) async fn run_switchover_step(
        &self,
        member: &service_members::Model,
        operation: &ServiceOperation,
    ) -> Result<ScriptOutput, CommandError> {
        let run = || self.run_service_operation(member.node_id, &member.container_name, operation);
        // Only a worker's agent answers `NodeBusy`.
        let (exit_code, stdout, stderr) = retry_node_busy(&MEMBER_EXEC_BUSY_BACKOFF, run)
            .await
            .map_err(member_command_error)?;
        script_output(exit_code, stdout, stderr)
    }

    /// The switchover host of a cluster: its members and how to reach its
    /// monitor from this process.
    async fn switchover_host(
        &self,
        service_id: i32,
    ) -> Result<ManagerHost<'_>, SwitchoverHostError> {
        let members = self.cluster_members(service_id).await?;
        let monitor = members
            .iter()
            .find(|m| is_role_monitor(&m.role))
            .ok_or(SwitchoverHostError::NoMonitor { service_id })?;
        let monitor_host = control_plane_member_dial_host(
            self.db.as_ref(),
            monitor.node_id,
            &monitor.container_name,
        )
        .await
        .map_err(|reason| SwitchoverHostError::MonitorUnreachable {
            service_id,
            container: monitor.container_name.clone(),
            reason,
        })?;
        let monitor_port = monitor.port.unwrap_or(5432);
        let auth = crate::externalsvc::postgres_cluster::load_cluster_auth_secrets(
            self.db.as_ref(),
            self.encryption_service.as_ref(),
            service_id,
        )
        .await
        .map_err(|source| SwitchoverHostError::Credentials { service_id, source })?;
        Ok(ManagerHost {
            manager: self,
            service_id,
            target_member_id: None,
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
        let switchover = match self.switchovers.begin(service_id, &target).await {
            Ok(switchover) => switchover,
            Err(running) => {
                return Err(ExternalServiceError::SwitchoverRefused {
                    service_id,
                    member: target,
                    reason: format!(
                        "a switchover to '{}' is already running ({})",
                        running.target, running.detail
                    ),
                })
            }
        };
        // From here the switchover runs in its own task: see
        // `spawn_switchover`. The request waits for it to start or stop.
        let manager = self.clone();
        let answered = spawn_switchover(
            self.switchovers.clone(),
            service_id,
            switchover,
            move |answer| async move {
                manager
                    .run_switchover(service_id, switchover, member, target, answer)
                    .await
            },
        );
        answered.await.unwrap_or_else(|| {
            Err(ExternalServiceError::InternalError {
                reason: format!(
                    "the switchover of cluster service {service_id} ended before it said \
                         whether it started; its outcome is in the cluster health report"
                ),
            })
        })
    }

    /// The switchover [`Self::promote_cluster_member`] began: start it, send
    /// the request its answer, then follow the promotion to its end.
    async fn run_switchover(
        &self,
        service_id: i32,
        switchover: u64,
        member: service_members::Model,
        target: String,
        answer: tokio::sync::oneshot::Sender<Result<SwitchoverStatus, ExternalServiceError>>,
    ) {
        let member_id = member.id;
        let registry = self.switchovers.clone();
        // Read while this switchover is still the cluster's active one: once
        // it ends, another may begin and replace the status.
        let started_at = registry
            .switchover(service_id)
            .map_or_else(Utc::now, |status| status.started_at);
        let refuse = |reason: String| {
            registry.update(service_id, switchover, |status| {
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
        // The request may be gone: its answer is then dropped, and the
        // outcome is in the registry either way.
        let reply = |answer: tokio::sync::oneshot::Sender<_>, result| {
            let _ = answer.send(result);
        };

        let mut host = match self.switchover_host(service_id).await {
            Ok(host) => host,
            Err(reason) => return reply(answer, Err(refuse(reason.to_string()))),
        };
        host.target_member_id = Some(member_id);
        let names = monitor_names(&member);
        let timings = SwitchoverTimings::default();
        let on_stage = |stage: SwitchoverStage| {
            registry.update(service_id, switchover, |status| {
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
                registry.update(service_id, switchover, |status| {
                    status.phase = phase;
                    status.detail = detail.clone();
                });
                registry.switchover_failed_to_start(
                    service_id, switchover, &target, started_at, &error,
                );
                warn!(service_id, member_id, target = %target, %detail, "Switchover did not start");
                return reply(answer, Err(start_failure(service_id, target, error)));
            }
        };

        // The preflight lifted any fence the target carried (or refused);
        // the primary now carries this switchover's.
        let fenced_since = started_at;
        registry.forget_switchover_fence(service_id, &started.target);
        registry.switchover_fence_kept(
            service_id,
            switchover,
            &started.primary,
            &started.target,
            fenced_since,
            SwitchoverFenceState::Promoting,
        );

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
        registry.update(service_id, switchover, |status| {
            status.phase = SwitchoverPhase::WaitingForPromotion;
            status.previous_primary = Some(started.primary.clone());
            status.fence_lsn = Some(fence_lsn.clone());
            status.detail = match &started.unconfirmed {
                None => format!(
                    "'{}' is read-only ({} sessions ended) and '{}' has every write it \
                     acknowledged (up to {fence_lsn}); the failover monitor is promoting '{}'. \
                     Writes fail until it takes them, usually within seconds and at most about \
                     30 s",
                    started.primary, started.sessions_ended, started.target, started.target
                ),
                Some(why) => format!(
                    "'{}' is read-only ({} sessions ended) and '{}' has every write it \
                     acknowledged (up to {fence_lsn}), but whether the failover monitor took the \
                     promotion is unknown: {why}. '{}' stays read-only until the monitor shows \
                     the promotion done or abandoned",
                    started.primary, started.sessions_ended, started.target, started.primary
                ),
            };
        });
        match registry.switchover(service_id) {
            Some(status) => reply(answer, Ok(status)),
            None => reply(
                answer,
                Err(ExternalServiceError::InternalError {
                    reason: format!(
                        "the switchover status of cluster service {service_id} vanished"
                    ),
                }),
            ),
        }

        let end = supervise_promotion(&host, &started, &timings).await;
        let (phase, detail) = promotion_end_status(&end, &started, &timings);
        match phase {
            SwitchoverPhase::Completed => info!(service_id, %detail, "Switchover completed"),
            _ => warn!(service_id, %detail, "Switchover did not complete"),
        }
        registry.update(service_id, switchover, |status| {
            status.phase = phase;
            status.detail = detail.clone();
        });
        let fence_state = match &end {
            PromotionEnd::Completed => Some(SwitchoverFenceState::Completed),
            PromotionEnd::Abandoned {
                primary_after: PrimaryAfterFailure::WritableAgain | PrimaryAfterFailure::Untouched,
            } => None,
            PromotionEnd::Abandoned { .. } => Some(SwitchoverFenceState::Abandoned),
            PromotionEnd::Stalled { .. } => Some(SwitchoverFenceState::Stalled),
        };
        match fence_state {
            Some(state) => registry.switchover_fence_kept(
                service_id,
                switchover,
                &started.primary,
                &started.target,
                fenced_since,
                state,
            ),
            None => registry.switchover_fence_lifted(service_id, switchover, &started.primary),
        }
        if end != PromotionEnd::Completed {
            return;
        }

        // F-ha-22: the old primary keeps the fence until it is a standby
        // and the fence is lifted. The switchover is already reported
        // complete (the new primary takes writes), so another may start
        // meanwhile; the lift never touches a member not in recovery.
        let old_primary = lift_fence_once_standby(&host, &started.primary, &timings).await;
        let sentence = old_primary.describe(&started.primary);
        match &old_primary {
            OldPrimaryFence::Lifted | OldPrimaryFence::NoFence | OldPrimaryFence::Newer => {
                registry.switchover_fence_lifted(service_id, switchover, &started.primary);
                info!(service_id, old_primary = %started.primary, %sentence, "Switchover: the old primary is a standby");
            }
            OldPrimaryFence::NotStandby | OldPrimaryFence::Kept { .. } => {
                warn!(service_id, old_primary = %started.primary, %sentence, "Switchover: the old primary's fence was not lifted");
            }
        }
        registry.update(service_id, switchover, |status| {
            status.detail = format!("'{}' is the primary. {sentence}", started.target);
        });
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
    ) -> Result<service_members::Model, SwitchoverHostError> {
        let members = self.cluster_members(service_id).await?;
        member_called(&members, service_id, nodename)
    }

    /// Every member row of cluster service `service_id`.
    async fn cluster_members(
        &self,
        service_id: i32,
    ) -> Result<Vec<service_members::Model>, SwitchoverHostError> {
        service_members::Entity::find()
            .filter(service_members::Column::ServiceId.eq(service_id))
            .all(self.db.as_ref())
            .await
            .map_err(|source| SwitchoverHostError::Members { service_id, source })
    }
}

/// Run `step` in `member` and read its result.
async fn guard_script<T>(
    manager: &ExternalServiceManager,
    member: &service_members::Model,
    nodename: &str,
    what: &str,
    step: WriteGuardStep,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, MemberScriptError> {
    let run = || manager.run_write_guard_step(member.node_id, &member.container_name, step);
    let output = retry_node_busy(&MEMBER_EXEC_BUSY_BACKOFF, run)
        .await
        .map_err(member_command_error)
        .and_then(|(exit_code, stdout, stderr)| script_output(exit_code, stdout, stderr))
        .map_err(|source| MemberScriptError::Command {
            what: what.to_string(),
            member: nodename.to_string(),
            source,
        })?;
    if output.exit_code != 0 {
        return Err(MemberScriptError::Exited {
            what: what.to_string(),
            member: nodename.to_string(),
            exit_code: output.exit_code,
            detail: output.stderr.trim().to_string(),
        });
    }
    parse(&output.stdout).map_err(|reason| MemberScriptError::Unparsed {
        what: what.to_string(),
        member: nodename.to_string(),
        reason,
    })
}

/// `error` (looking up the member or the monitor) as a guard command that
/// never ran.
fn not_run(what: &str, nodename: &str, error: SwitchoverHostError) -> MemberScriptError {
    MemberScriptError::Command {
        what: what.to_string(),
        member: nodename.to_string(),
        source: CommandError::NotStarted {
            command: "the member command".to_string(),
            reason: error.to_string(),
        },
    }
}

#[async_trait::async_trait]
impl crate::externalsvc::postgres_role_reconciler::MemberFence for ExternalServiceManager {
    async fn fence(
        &self,
        service_id: i32,
        node: &MonitorNode,
    ) -> Result<FenceReport, MemberScriptError> {
        const WHAT: &str = "the write guard's fence";
        let member = self
            .member_by_monitor_name(service_id, &node.nodename)
            .await
            .map_err(|error| not_run(WHAT, &node.nodename, error))?;
        let report = guard_script(
            self,
            &member,
            &node.nodename,
            WHAT,
            WriteGuardStep::Fence(self.switchovers.issue_token().into()),
            parse_fence,
        )
        .await?;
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

    async fn still_demoting(
        &self,
        service_id: i32,
        nodename: &str,
    ) -> Result<bool, MemberScriptError> {
        const WHAT: &str = "the demotion check";
        let host = self
            .switchover_host(service_id)
            .await
            .map_err(|error| not_run(WHAT, nodename, error))?;
        let nodes = host
            .monitor_nodes()
            .await
            .map_err(|source| MemberScriptError::Command {
                what: WHAT.to_string(),
                member: nodename.to_string(),
                source,
            })?;
        Ok(stuck_demotions(&nodes)
            .iter()
            .any(|n| n.nodename == nodename))
    }

    async fn restore_if_fenced(
        &self,
        service_id: i32,
        node: &MonitorNode,
        seen: SwitchoverEpoch,
    ) -> Result<Option<RestoreOutcome>, MemberScriptError> {
        const WHAT: &str = "the read-write check";
        let host = self
            .switchover_host(service_id)
            .await
            .map_err(|error| not_run(WHAT, &node.nodename, error))?;
        let member = host
            .member(&node.nodename)
            .map_err(|error| not_run(WHAT, &node.nodename, error))?;
        let restore = async {
            // The monitor, read again now that no switchover can begin,
            // must still show this member as the one that may take writes.
            match host.monitor_nodes().await {
                Ok(nodes) if primary_may_resume_writes(&nodes, &node.nodename) => {}
                Ok(_) | Err(_) => return Ok(RestoreOutcome::NotConfirmed),
            }
            guard_script(
                self,
                &member,
                &node.nodename,
                WHAT,
                WriteGuardStep::Restore(self.switchovers.issue_token().into()),
                parse_restore,
            )
            .await
        };
        self.switchovers
            .unless_switchover_began(service_id, seen, restore)
            .await
            .transpose()
    }

    async fn repair_rejoin(
        &self,
        service_id: i32,
        node: &MonitorNode,
    ) -> Result<u64, MemberScriptError> {
        use crate::externalsvc::postgres_walg_backup::parse_ownership_repair;
        const WHAT: &str = "the data directory's ownership repair";
        let member = self
            .member_by_monitor_name(service_id, &node.nodename)
            .await
            .map_err(|error| not_run(WHAT, &node.nodename, error))?;
        let output = self
            .run_switchover_step(&member, &ServiceOperation::RepairDataOwnership {})
            .await
            .map_err(|source| MemberScriptError::Command {
                what: WHAT.to_string(),
                member: node.nodename.clone(),
                source,
            })?;
        if output.exit_code != 0 {
            return Err(MemberScriptError::Exited {
                what: WHAT.to_string(),
                member: node.nodename.clone(),
                exit_code: output.exit_code,
                detail: output.stderr.trim().to_string(),
            });
        }
        parse_ownership_repair(&output.stdout).ok_or_else(|| MemberScriptError::Unparsed {
            what: WHAT.to_string(),
            member: node.nodename.clone(),
            reason: format!("no repaired count in {:?}", output.stdout.trim()),
        })
    }

    fn switchover_epoch(&self, service_id: i32) -> SwitchoverEpoch {
        self.switchovers.epoch(service_id)
    }

    fn still_fenced(&self, service_id: i32, nodenames: &[&str]) {
        self.switchovers.retain_fenced(service_id, nodenames);
    }
}

#[cfg(test)]
mod guard_worker_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// An exec Docker gave no exit status for may still be running: the
    /// switchover must treat it as maybe applied (keep the fence), never as
    /// a script that stopped part way (undo it). A real non-zero exit stays
    /// an ordinary result.
    #[test]
    fn an_exec_without_an_exit_status_is_an_unknown_outcome() {
        let unknown = script_output(
            NO_EXIT_STATUS,
            String::new(),
            "inspect failed\n".to_string(),
        )
        .expect_err("no exit status is no result");
        assert!(
            matches!(&unknown, CommandError::OutcomeUnknown { reason, .. }
                if reason.contains("inspect failed")),
            "{unknown:?}"
        );
        assert!(!unknown.changed_nothing());
        let exited = script_output(3, String::new(), "reload refused".to_string())
            .expect("a script that exited");
        assert_eq!(exited.exit_code, 3);
    }

    #[test]
    fn an_unknown_member_error_names_the_cluster_and_the_monitor_name() {
        let error = member_called(&[], 7, "pg-9").expect_err("no members");
        assert!(matches!(
            &error,
            SwitchoverHostError::UnknownMember { service_id: 7, nodename } if nodename == "pg-9"
        ));
        assert_eq!(
            error.to_string(),
            "cluster service 7 has no member the failover monitor calls 'pg-9'"
        );
    }

    #[tokio::test]
    async fn only_one_switchover_runs_per_cluster() {
        let registry = SwitchoverRegistry::default();
        let first = registry.begin(7, "pg-2").await.expect("first");
        let running = registry.begin(7, "pg-3").await.expect_err("second refused");
        assert_eq!(running.target, "pg-2");
        assert!(registry.active(7));
        // Another cluster is independent.
        registry.begin(8, "other").await.expect("other cluster");

        registry.update(7, first, |s| s.phase = SwitchoverPhase::Completed);
        assert!(!registry.active(7));
        registry
            .begin(7, "pg-3")
            .await
            .expect("after the first ended");
        assert_eq!(
            registry.switchover(7).map(|s| s.target),
            Some("pg-3".into())
        );
        let epoch = registry.epoch(7);
        assert!(epoch.active);
        assert_eq!(epoch.begun, 2, "a refused begin is not counted");
    }

    /// The write guard's restore of a fenced primary and a switchover's
    /// start never interleave: a switchover that begins while a restore is
    /// running waits for it (and only then fences), and a restore whose
    /// epoch predates a switchover never runs, even once that switchover
    /// has ended.
    #[tokio::test]
    async fn a_restore_never_runs_inside_a_switchover_start() {
        let registry = Arc::new(SwitchoverRegistry::default());
        let seen = registry.epoch(7);
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let (entered, restoring) = tokio::sync::oneshot::channel::<()>();
        let restore = tokio::spawn({
            let registry = registry.clone();
            async move {
                registry
                    .unless_switchover_began(7, seen, async {
                        let _ = entered.send(());
                        let _ = held.await;
                        "restored"
                    })
                    .await
            }
        });
        restoring.await.expect("the restore started");
        let begin = tokio::spawn({
            let registry = registry.clone();
            async move { registry.begin(7, "pg-2").await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!begin.is_finished(), "the switchover waits for the restore");
        assert!(!registry.active(7));

        release.send(()).expect("release");
        assert_eq!(restore.await.expect("joined"), Some("restored"));
        let begun = begin.await.expect("joined").expect("begins after it");

        // The switchover owns the fence while it runs...
        let ran = std::sync::atomic::AtomicBool::new(false);
        let during = registry
            .unless_switchover_began(7, registry.epoch(7), async {
                ran.store(true, std::sync::atomic::Ordering::SeqCst)
            })
            .await;
        assert!(during.is_none());
        // ...and a restore decided before it began stays skipped after it
        // ended: the guard reads the epoch again first.
        registry.update(7, begun, |s| s.phase = SwitchoverPhase::Failed);
        let stale = registry
            .unless_switchover_began(7, seen, async {
                ran.store(true, std::sync::atomic::Ordering::SeqCst)
            })
            .await;
        assert!(stale.is_none());
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            registry
                .unless_switchover_began(7, registry.epoch(7), async { "restored" })
                .await,
            Some("restored")
        );
    }

    /// A switchover that ended while its promotion call may still commit
    /// (its task died, or it gave up first) must not let the guard read the
    /// monitor and lift the fence on rows from before the commit: the restore
    /// waits until the call, counted from when it was abandoned, has surely
    /// ended.
    #[tokio::test(start_paused = true)]
    async fn a_restore_waits_until_an_abandoned_promotion_call_can_no_longer_commit() {
        let registry = SwitchoverRegistry::default();
        let begun = registry.begin(7, "pg-2").await.expect("begins");
        let call = PromotionCall::new(&registry, 7);
        tokio::time::advance(std::time::Duration::from_secs(8)).await;
        drop(call);
        registry.update(7, begun, |s| s.phase = SwitchoverPhase::Failed);
        let seen = registry.epoch(7);

        tokio::time::advance(PROMOTION_OUTCOME_SETTLES - std::time::Duration::from_secs(1)).await;
        assert_eq!(
            registry
                .unless_switchover_began(7, seen, async { "restored" })
                .await,
            None,
            "counted from when the call was abandoned, it may still commit"
        );
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert_eq!(
            registry
                .unless_switchover_began(7, seen, async { "restored" })
                .await,
            Some("restored")
        );
    }

    fn started() -> SwitchoverStarted {
        SwitchoverStarted {
            formation: "default".to_string(),
            primary: "pg-1".to_string(),
            target: "pg-2".to_string(),
            fence_lsn: 1,
            target_flushed: 1,
            sessions_ended: 0,
            unconfirmed: None,
        }
    }

    /// An abandoned promotion reports the old primary writable only once
    /// its fence was lifted; otherwise its own phase says it is still
    /// read-only.
    #[test]
    fn an_abandoned_promotion_whose_fence_stayed_has_its_own_phase() {
        let timings = SwitchoverTimings::default();
        let (phase, _) = promotion_end_status(
            &PromotionEnd::Abandoned {
                primary_after: PrimaryAfterFailure::WritableAgain,
            },
            &started(),
            &timings,
        );
        assert_eq!(phase, SwitchoverPhase::Abandoned);
        for primary_after in [
            PrimaryAfterFailure::StillReadOnly {
                reason: "agent unreachable".to_string(),
            },
            PrimaryAfterFailure::KeptReadOnly {
                reason: "monitor unreadable".to_string(),
            },
        ] {
            let (phase, detail) = promotion_end_status(
                &PromotionEnd::Abandoned { primary_after },
                &started(),
                &timings,
            );
            assert_eq!(phase, SwitchoverPhase::AbandonedReadOnly);
            assert!(detail.contains("pg-1"), "{detail}");
        }
    }

    /// The promotion runs under the cluster's and the target's row locks:
    /// when they could not be taken, or the target is no longer running (a
    /// removal began), nothing was asked; when the call outlived the lock's
    /// bound, it may have committed.
    #[test]
    fn a_promotion_under_the_row_locks_says_what_it_may_have_done() {
        assert_eq!(held_promotion_outcome(Ok(Ok(true)), "pg-2"), Ok(true));
        let not_eligible = held_promotion_outcome(
            Err(UnwritablePrimaryFailoverError::NotEligible {
                service_id: 7,
                primary: "pg-1".to_string(),
                standby: "pg-2".to_string(),
                reason: "standby member 12 is 'removing', not running".to_string(),
            }),
            "pg-2",
        );
        assert!(
            matches!(&not_eligible, Err(CommandError::NotStarted { reason, .. }) if reason.contains("removing")),
            "{not_eligible:?}"
        );
        let too_long = held_promotion_outcome(
            Err(UnwritablePrimaryFailoverError::LockHeldTooLong {
                service_id: 7,
                limit_secs: 10,
            }),
            "pg-2",
        );
        assert!(
            matches!(too_long, Err(CommandError::OutcomeUnknown { .. })),
            "{too_long:?}"
        );
    }

    /// A request dropped while its switchover runs (the client disconnected
    /// during the catch-up wait) does not stop it: the switchover still
    /// reaches and records its outcome.
    #[tokio::test]
    async fn a_dropped_request_does_not_stop_its_switchover() {
        let registry = Arc::new(SwitchoverRegistry::default());
        let begun = registry.begin(7, "pg-2").await.expect("begun");
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        let request = spawn_switchover(registry.clone(), 7, begun, {
            let registry = registry.clone();
            move |answer: tokio::sync::oneshot::Sender<()>| async move {
                let _ = released.await;
                let _ = answer.send(());
                registry.update(7, begun, |s| s.phase = SwitchoverPhase::Completed);
                let _ = done.send(());
            }
        });
        drop(request);
        release.send(()).expect("the switchover still runs");
        finished.await.expect("it finished");
        assert_eq!(
            registry.switchover(7).map(|s| s.phase),
            Some(SwitchoverPhase::Completed)
        );
    }

    /// A switchover task that ends without recording an outcome (here it
    /// panics) is recorded failed, so the cluster is not left claimed and a
    /// new switchover can start.
    #[tokio::test]
    async fn a_switchover_task_that_dies_is_recorded_failed() {
        let registry = Arc::new(SwitchoverRegistry::default());
        let begun = registry.begin(7, "pg-2").await.expect("begun");
        let answer = spawn_switchover(
            registry.clone(),
            7,
            begun,
            |_answer: tokio::sync::oneshot::Sender<()>| async move {
                panic!("the switchover task died");
            },
        )
        .await;
        assert_eq!(answer, None);
        let status = registry.switchover(7).expect("recorded");
        assert_eq!(status.phase, SwitchoverPhase::Failed);
        assert!(
            status.detail.contains("stopped following it"),
            "{}",
            status.detail
        );
        registry
            .begin(7, "pg-3")
            .await
            .expect("a new switchover may start");
    }

    /// A switchover task that outlives its switchover (it recorded its end,
    /// and a new switchover began before the task finished) never changes or
    /// fails the new one: its status updates and its end guard are keyed on
    /// its own switchover's number.
    #[tokio::test]
    async fn a_task_that_outlives_its_switchover_never_ends_the_next_one() {
        let registry = Arc::new(SwitchoverRegistry::default());
        let first = registry.begin(7, "pg-2").await.expect("begun");
        let (recorded, ended) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let old_task = spawn_switchover(registry.clone(), 7, first, {
            let registry = registry.clone();
            move |answer: tokio::sync::oneshot::Sender<()>| async move {
                let _ = answer.send(());
                registry.update(7, first, |s| s.phase = SwitchoverPhase::Completed);
                let _ = recorded.send(());
                // Still running when the next switchover begins, then a
                // late update, then it dies.
                let _ = released.await;
                registry.update(7, first, |s| s.detail = "stale".to_string());
                panic!("the old switchover's task died late");
            }
        });
        assert_eq!(old_task.await, Some(()));
        ended.await.expect("the first switchover recorded its end");

        let second = registry.begin(7, "pg-3").await.expect("the next begins");
        assert_ne!(first, second);
        release.send(()).expect("the old task still runs");
        // Wait until the old task has finished, its end guard included.
        for _ in 0..100 {
            if Arc::strong_count(&registry) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(Arc::strong_count(&registry), 1, "the old task finished");
        let status = registry.switchover(7).expect("recorded");
        assert_eq!(status.target, "pg-3");
        assert_eq!(status.phase, SwitchoverPhase::Preflight, "{status:?}");
        assert_ne!(status.detail, "stale");
        assert!(registry.active(7), "the next switchover still runs");
    }

    /// A restore the write guard issued, then a fence a later guard pass
    /// issued with no switchover in between: the fence's token is newer, so
    /// the restore, should it run late in the member (after the fence),
    /// leaves that fence alone. Keyed on the switchover count alone, both
    /// tokens were equal and the late restore lifted it.
    #[test]
    fn a_fence_issued_after_a_lift_is_newer_even_without_a_switchover_between() {
        let registry = SwitchoverRegistry::default();
        let restore = registry.issue_token();
        let before = registry.epoch(7);
        let fence = registry.issue_token();
        assert_eq!(registry.epoch(7), before, "no switchover began");
        assert_eq!(fence.process, restore.process);
        assert!(fence.issued > restore.issued, "{fence:?} {restore:?}");
    }

    #[test]
    fn every_end_phase_lets_a_new_switchover_start() {
        for phase in [
            SwitchoverPhase::Completed,
            SwitchoverPhase::Refused,
            SwitchoverPhase::Failed,
            SwitchoverPhase::Abandoned,
            SwitchoverPhase::AbandonedReadOnly,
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

    /// F-ha-23: while the primary refuses the app's writes the health
    /// verdict says since when and why: the time Temps fenced it, when this
    /// process did, otherwise the first time the health check saw it. A
    /// writable primary clears it; a check that learned nothing keeps it.
    #[tokio::test]
    async fn a_refusing_primary_is_reported_with_since_when_and_why() {
        let registry = SwitchoverRegistry::default();
        let first = registry
            .note_primary_access(
                7,
                Some("pg-1"),
                Some(PrimaryAppAccess::Rejected),
                registry.access_probe_begins(7),
            )
            .expect("refusing");
        assert_eq!(first.cause, None);
        let again = registry
            .note_primary_access(
                7,
                Some("pg-1"),
                Some(PrimaryAppAccess::ReadOnly),
                registry.access_probe_begins(7),
            )
            .expect("still refusing");
        assert_eq!(again.since, first.since, "the first time is kept");
        assert_eq!(
            registry.note_primary_access(7, Some("pg-1"), None, registry.access_probe_begins(7)),
            None
        );
        assert_eq!(
            registry
                .note_primary_access(
                    7,
                    Some("pg-1"),
                    Some(PrimaryAppAccess::Rejected),
                    registry.access_probe_begins(7)
                )
                .map(|r| r.since),
            Some(first.since),
            "a check that learned nothing forgets nothing"
        );
        assert_eq!(
            registry.note_primary_access(
                7,
                Some("pg-1"),
                Some(PrimaryAppAccess::Writable),
                registry.access_probe_begins(7)
            ),
            None
        );
        let later = registry
            .note_primary_access(
                7,
                Some("pg-1"),
                Some(PrimaryAppAccess::Rejected),
                registry.access_probe_begins(7),
            )
            .expect("refusing again");
        assert!(later.since >= first.since);

        // The old primary of the last switchover, promoted again before its
        // fence was lifted.
        let switchover = registry.begin(8, "pg-2").await.expect("begun");
        let started_at = registry.switchover(8).expect("status").started_at;
        registry.switchover_fence_kept(
            8,
            switchover,
            "pg-1",
            "pg-2",
            started_at,
            SwitchoverFenceState::Completed,
        );
        let refusal = registry
            .note_primary_access(
                8,
                Some("pg-1"),
                Some(PrimaryAppAccess::Rejected),
                registry.access_probe_begins(8),
            )
            .expect("refusing");
        assert_eq!(refusal.since, started_at);
        let cause = refusal.cause.expect("a cause");
        assert!(
            cause.contains("switchover to 'pg-2'") && cause.contains("promoted again"),
            "{cause}"
        );

        // A member the write guard fenced.
        registry.fenced(9, "pg-3", "being demoted".to_string());
        let cause = registry
            .note_primary_access(
                9,
                Some("pg-3"),
                Some(PrimaryAppAccess::Rejected),
                registry.access_probe_begins(9),
            )
            .and_then(|r| r.cause)
            .expect("a cause");
        assert!(cause.contains("write guard fenced it") && cause.contains("being demoted"));
    }

    /// A switchover's fence is a refusal's cause only while it is on the
    /// member: not once the switchover was abandoned and lifted it, its
    /// lift succeeded, or a health check found the member writable; and a
    /// later switchover's record outlives an earlier one's late lift.
    #[tokio::test]
    async fn an_ended_switchover_is_not_blamed_for_a_later_refusal() {
        let registry = SwitchoverRegistry::default();
        let refusal_cause = |member: &str| {
            registry
                .note_primary_access(
                    8,
                    Some(member),
                    Some(PrimaryAppAccess::ReadOnly),
                    registry.access_probe_begins(8),
                )
                .expect("refusing")
                .cause
        };

        // Abandoned, its fence lifted: the status still names the old
        // primary, and is no cause.
        let first = registry.begin(8, "pg-2").await.expect("begun");
        let since = registry.switchover(8).expect("status").started_at;
        registry.update(8, first, |status| {
            status.previous_primary = Some("pg-1".to_string());
            status.phase = SwitchoverPhase::Abandoned;
        });
        assert_eq!(refusal_cause("pg-1"), None);

        // While promoting, the fence is the cause; once lifted it is not.
        registry.switchover_fence_kept(
            8,
            first,
            "pg-1",
            "pg-2",
            since,
            SwitchoverFenceState::Promoting,
        );
        let cause = refusal_cause("pg-1").expect("a cause");
        assert!(cause.contains("is promoting 'pg-2'"), "{cause}");
        registry.switchover_fence_lifted(8, first, "pg-1");
        assert_eq!(refusal_cause("pg-1"), None);

        // Kept after an abandoned promotion; a writable check clears it.
        registry.switchover_fence_kept(
            8,
            first,
            "pg-1",
            "pg-2",
            since,
            SwitchoverFenceState::Abandoned,
        );
        let cause = refusal_cause("pg-1").expect("a cause");
        assert!(cause.contains("abandoned"), "{cause}");
        assert_eq!(
            registry.note_primary_access(
                8,
                Some("pg-1"),
                Some(PrimaryAppAccess::Writable),
                registry.access_probe_begins(8)
            ),
            None
        );
        let after_writable = registry
            .note_primary_access(
                8,
                Some("pg-1"),
                Some(PrimaryAppAccess::ReadOnly),
                registry.access_probe_begins(8),
            )
            .expect("refusing");
        assert_eq!(after_writable.cause, None);
        assert!(after_writable.since > since, "dated from the new refusal");

        // A later switchover fenced the member again: the earlier one's
        // late lift leaves that record alone.
        registry.switchover_fence_kept(
            8,
            first + 1,
            "pg-1",
            "pg-3",
            since,
            SwitchoverFenceState::Stalled,
        );
        registry.switchover_fence_lifted(8, first, "pg-1");
        let cause = refusal_cause("pg-1").expect("a cause");
        assert!(
            cause.contains("switchover to 'pg-3'") && cause.contains("did not finish"),
            "{cause}"
        );

        // A switchover that promotes the member lifted its fence first.
        registry.forget_switchover_fence(8, "pg-1");
        assert_eq!(refusal_cause("pg-1"), None);
    }

    /// A switchover that stopped before the promotion and left its fence on
    /// the old primary (kept unconfirmed, a failed lift, or a lift an
    /// earlier re-application may undo) is that primary's refusal cause,
    /// dated from when it began, until a writable reading clears it; one
    /// that changed nothing or lifted the fence is not.
    #[tokio::test]
    async fn a_switchover_that_stopped_with_its_fence_on_is_the_refusal_cause() {
        let failed = |stage, primary_after| SwitchoverError::Failed {
            stage,
            primary: "pg-1".to_string(),
            reason: "the target fell behind".to_string(),
            primary_after,
        };
        let refusal = |registry: &SwitchoverRegistry| {
            registry
                .note_primary_access(
                    8,
                    Some("pg-1"),
                    Some(PrimaryAppAccess::ReadOnly),
                    registry.access_probe_begins(8),
                )
                .expect("refusing")
        };
        for (primary_after, why) in [
            (
                PrimaryAfterFailure::KeptReadOnly {
                    reason: "it could not be read".to_string(),
                },
                "did not confirm",
            ),
            (
                PrimaryAfterFailure::StillReadOnly {
                    reason: "agent unreachable".to_string(),
                },
                "lifting the fence failed",
            ),
            (
                PrimaryAfterFailure::MayBeFencedAgain {
                    reason: "no answer".to_string(),
                },
                "may have landed",
            ),
        ] {
            let registry = SwitchoverRegistry::default();
            let switchover = registry.begin(8, "pg-2").await.expect("begun");
            let since = registry.switchover(8).expect("status").started_at;
            registry.switchover_failed_to_start(
                8,
                switchover,
                "pg-2",
                since,
                &failed(SwitchoverStage::CatchUp, primary_after),
            );
            let refused = refusal(&registry);
            assert_eq!(refused.since, since, "{refused:?}");
            let cause = refused.cause.expect("the kept fence is the cause");
            assert!(
                cause.contains("switchover to 'pg-2'")
                    && cause.contains("catch-up step")
                    && cause.contains(why),
                "{cause}"
            );
            assert_eq!(
                registry.note_primary_access(
                    8,
                    Some("pg-1"),
                    Some(PrimaryAppAccess::Writable),
                    registry.access_probe_begins(8)
                ),
                None
            );
            assert_eq!(
                refusal(&registry).cause,
                None,
                "a writable reading clears it"
            );
        }

        for error in [
            failed(SwitchoverStage::Fence, PrimaryAfterFailure::Untouched),
            failed(SwitchoverStage::CatchUp, PrimaryAfterFailure::WritableAgain),
        ] {
            let registry = SwitchoverRegistry::default();
            let switchover = registry.begin(8, "pg-2").await.expect("begun");
            let since = registry.switchover(8).expect("status").started_at;
            registry.switchover_failed_to_start(8, switchover, "pg-2", since, &error);
            assert_eq!(refusal(&registry).cause, None, "{error}");
        }
    }

    /// A failed switchover's record keeps its own start time even when the
    /// next switchover has begun by the time it is written; a later failure
    /// that lifted the fence clears an earlier switchover's record, but
    /// never a later switchover's.
    #[tokio::test]
    async fn a_failed_switchovers_record_keeps_its_time_and_a_later_lift_clears_it() {
        let failed = |primary_after| SwitchoverError::Failed {
            stage: SwitchoverStage::CatchUp,
            primary: "pg-1".to_string(),
            reason: "the target fell behind".to_string(),
            primary_after,
        };
        let kept = || {
            failed(PrimaryAfterFailure::KeptReadOnly {
                reason: "it could not be read".to_string(),
            })
        };
        let refusal = |registry: &SwitchoverRegistry| {
            registry
                .note_primary_access(
                    8,
                    Some("pg-1"),
                    Some(PrimaryAppAccess::ReadOnly),
                    registry.access_probe_begins(8),
                )
                .expect("refusing")
        };
        let registry = SwitchoverRegistry::default();

        // Switchover A fails; B begins before A's record is written.
        let a = registry.begin(8, "pg-2").await.expect("begun");
        let a_since = registry.switchover(8).expect("status").started_at;
        registry.update(8, a, |status| status.phase = SwitchoverPhase::Failed);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let b = registry.begin(8, "pg-3").await.expect("begun");
        let b_since = registry.switchover(8).expect("status").started_at;
        assert_ne!(a_since, b_since);
        registry.switchover_failed_to_start(8, a, "pg-2", a_since, &kept());
        assert_eq!(refusal(&registry).since, a_since, "A's own start time");

        // B fails too, but lifts the fence: A's record goes with it.
        registry.switchover_failed_to_start(
            8,
            b,
            "pg-3",
            b_since,
            &failed(PrimaryAfterFailure::WritableAgain),
        );
        assert_eq!(refusal(&registry).cause, None, "the fence was lifted");

        // A record from a later switchover survives an earlier one's lift.
        registry.switchover_failed_to_start(8, b, "pg-3", b_since, &kept());
        registry.switchover_failed_to_start(
            8,
            a,
            "pg-2",
            a_since,
            &failed(PrimaryAfterFailure::WritableAgain),
        );
        let cause = refusal(&registry).cause.expect("B's record stays");
        assert!(cause.contains("switchover to 'pg-3'"), "{cause}");
    }

    /// A switchover that stops after lifting an earlier fence from its target
    /// takes that fence's record with it: were the target the primary later,
    /// read-only by an operator's hand, Temps would not be named as the
    /// cause. Stopping before the lift, or a record written by a later
    /// switchover, keeps it.
    #[tokio::test]
    async fn a_switchover_that_stops_after_lifting_its_targets_fence_clears_the_record() {
        let refused = |lifted_from: Option<&str>| {
            SwitchoverError::Refused(SwitchoverRefusal::OperationRefused {
                member: "pg-1".to_string(),
                refusal: crate::externalsvc::postgres_switchover::command::OperationRefusal::AgentOutdated {
                    node: "worker-1".to_string(),
                    operation: "fence_primary",
                },
                lifted_from: lifted_from.map(str::to_string),
            })
        };
        let failed = |stage| SwitchoverError::Failed {
            stage,
            primary: "pg-1".to_string(),
            reason: "it never ran".to_string(),
            primary_after: PrimaryAfterFailure::Untouched,
        };
        for (error, record_is_later, cleared) in [
            (refused(Some("pg-2")), false, true),
            (failed(SwitchoverStage::Fence), false, true),
            (failed(SwitchoverStage::CatchUp), false, true),
            (failed(SwitchoverStage::Preflight), false, false),
            (refused(None), false, false),
            (refused(Some("pg-2")), true, false),
        ] {
            let registry = SwitchoverRegistry::default();
            let switchover = registry.begin(8, "pg-2").await.expect("begun");
            let since = registry.switchover(8).expect("status").started_at;
            // An earlier (or a later) switchover fenced today's target.
            registry.switchover_fence_kept(
                8,
                if record_is_later {
                    switchover + 1
                } else {
                    switchover - 1
                },
                "pg-2",
                "pg-1",
                since,
                SwitchoverFenceState::Promoting,
            );
            registry.switchover_failed_to_start(8, switchover, "pg-2", since, &error);
            let cause = registry
                .note_primary_access(
                    8,
                    Some("pg-2"),
                    Some(PrimaryAppAccess::ReadOnly),
                    registry.access_probe_begins(8),
                )
                .expect("refusing")
                .cause;
            assert_eq!(cause.is_none(), cleared, "{error}: {cause:?}");
        }
    }

    /// A health check's writable reading of a primary that a switchover
    /// fenced while the check was still running (between its app login and
    /// its report) is out of date: it leaves that fence's record, and the
    /// refusal the next check sees keeps the switchover as its cause and
    /// time. A reading begun after the record clears it.
    #[tokio::test]
    async fn a_writable_reading_from_before_a_switchover_fenced_the_primary_keeps_its_record() {
        let registry = SwitchoverRegistry::default();
        let switchover = registry.begin(8, "pg-2").await.expect("begun");
        let since = registry.switchover(8).expect("status").started_at;

        let probe = registry.access_probe_begins(8);
        registry.switchover_fence_kept(
            8,
            switchover,
            "pg-1",
            "pg-2",
            since,
            SwitchoverFenceState::Promoting,
        );
        assert_eq!(
            registry.note_primary_access(8, Some("pg-1"), Some(PrimaryAppAccess::Writable), probe),
            None
        );
        let refusal = registry
            .note_primary_access(
                8,
                Some("pg-1"),
                Some(PrimaryAppAccess::Rejected),
                registry.access_probe_begins(8),
            )
            .expect("refusing");
        assert_eq!(refusal.since, since, "{refusal:?}");
        let cause = refusal
            .cause
            .expect("the switchover's fence is still the cause");
        assert!(cause.contains("switchover to 'pg-2'"), "{cause}");

        assert_eq!(
            registry.note_primary_access(
                8,
                Some("pg-1"),
                Some(PrimaryAppAccess::Writable),
                registry.access_probe_begins(8),
            ),
            None
        );
        let later = registry
            .note_primary_access(
                8,
                Some("pg-1"),
                Some(PrimaryAppAccess::ReadOnly),
                registry.access_probe_begins(8),
            )
            .expect("refusing");
        assert_eq!(
            later.cause, None,
            "a reading begun after the record clears it"
        );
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

    /// The driver undoes a step it may have run and moves on from one it did
    /// not: a refusal is the second, any other failure may be the first.
    #[test]
    fn a_refused_member_operation_ran_nothing_and_keeps_its_answer() {
        let denied = ExternalServiceError::HostPolicyDenied {
            source: temps_host_policy::HostPolicyDenied {
                capability: temps_host_policy::HostCapability::ContainerExec,
                node: "worker-1".into(),
            },
        };
        let outdated = ExternalServiceError::ServiceOperationUnsupported {
            node: "worker-1".into(),
            operation: "fence_primary",
        };
        for (refused, status) in [(denied, 403), (outdated, 409)] {
            let error = member_command_error(refused);
            assert!(error.changed_nothing(), "{error:?}");
            let CommandError::TurnedDown { refusal, .. } = error else {
                panic!("{error:?}");
            };
            let refused = |lifted_from| {
                SwitchoverError::Refused(SwitchoverRefusal::OperationRefused {
                    member: "pg-1".into(),
                    refusal: refusal.clone(),
                    lifted_from,
                })
            };
            let stopped = refused(Some("pg-2".to_string()));
            let (phase, detail) = failure_status(&stopped, "pg-2");
            assert_eq!(phase, SwitchoverPhase::Refused);
            assert!(detail.contains("worker-1"), "{detail}");
            assert!(!detail.contains("nothing changed"), "{detail}");
            assert!(detail.contains("'pg-2' kept"), "{detail}");
            // What the promote endpoint answers: the same refusal either way,
            // which says "nothing was run" only when that is so.
            let answer = |error| {
                temps_providers_core::service_errors::service_operation_refused(&start_failure(
                    7,
                    "pg-2".into(),
                    error,
                ))
                .expect("a typed refusal")
            };
            let (untouched, lifted) = (answer(refused(None)), answer(stopped));
            for problem in [&untouched, &lifted] {
                assert_eq!(problem.status_code.as_u16(), status);
            }
            for key in ["error_code", "code", "node", "operation"] {
                assert_eq!(untouched.body.get(key), lifted.body.get(key), "{key}");
            }
            let detail = |problem: &temps_core::problemdetails::Problem| {
                problem.body["detail"].as_str().unwrap().to_string()
            };
            assert!(!detail(&untouched).contains("lifted"));
            assert!(!untouched.body.contains_key("fence_lifted_from"));
            let detail = detail(&lifted);
            assert!(!detail.contains("Nothing was run"), "{detail}");
            assert!(
                detail.contains("primary was not changed")
                    && detail.contains("fence 'pg-2' kept from an earlier switchover was lifted")
                    && detail.contains("worker-1"),
                "{detail}"
            );
            assert_eq!(lifted.body["fence_lifted_from"], "pg-2");
        }
        assert!(matches!(
            member_command_error(ExternalServiceError::InternalError {
                reason: "connection reset".into()
            }),
            CommandError::OutcomeUnknown { .. }
        ));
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
