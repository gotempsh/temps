// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A switchover as Temps runs it, over [`SwitchoverHost`] so the control plane
//! and the Docker regression test drive the very same steps:
//!
//! 1. **Preflight** ([`super::preflight`]): the monitor shows a settled,
//!    synchronous primary and a healthy, caught-up secondary target.
//! 2. **Fence** the primary ([`super::fence::fence_script`]): its record in
//!    `pg_hba.conf` first, read-only, logins but pg_auto_failover's refused,
//!    its client sessions ended, the WAL insert position after that read.
//! 3. **Re-check** the monitor: the same primary, still in state `primary`
//!    and the only writer, no member moving, and a target the monitor may
//!    still promote; otherwise abort.
//! 4. **Catch up**: wait until the target has flushed that position.
//! 5. **Promote** with `pgautofailover.perform_promotion`, a bounded call.
//!
//! Two lifts keep a fence from outliving its switchover (F-ha-22): during
//! the preflight, before the primary is touched, any fence left on the
//! target from when it was a primary is lifted, so it takes writes the
//! moment it is promoted; and once the promotion is done,
//! [`lift_fence_once_standby`] lifts the old primary's fence as soon as the
//! monitor shows it back as a standby and PostgreSQL confirms it is in
//! recovery, so it serves reads and is ready for the next switchover.
//!
//! The fence's state, as the driver knows it, decides every way out:
//!
//! - **not applied** (preflight refused, or the fence command never reached
//!   the member): nothing to undo; the primary is reported untouched;
//! - **maybe applied** (the fence did not answer in time, so it may still
//!   be applying): kept, never raced by an unfence; the write guard lifts
//!   it once the monitor confirms the primary may take writes;
//! - **applied, switchover stopped** (the fence exited part way, the
//!   recheck or catch-up failed, or the monitor refused the promotion):
//!   lifted only if a fresh monitor read confirms the primary may take
//!   writes ([`super::primary_may_resume_writes`]), otherwise kept;
//! - **applied, promotion started or its answer lost**: kept.
//!   [`supervise_promotion`] follows the monitor; it lifts the fence only if
//!   the monitor shows the promotion abandoned, and after a lost answer only
//!   once the monitor's statement timeout has surely passed;
//! - **lifted**: confirmed from a new session, or reported still read-only.
//!
//! Every step is bounded ([`SwitchoverTimings`]); [`supervise_promotion`]
//! follows the rest.

use std::future::Future;
use std::time::Duration;

use temps_service_protocol::ServiceOperation;
use tokio::time::Instant;
use tracing::{info, warn};

use super::command::{CommandError, MemberScriptError, PROMOTION_OUTCOME_SETTLES};
use super::fence::{
    parse_catch_up, parse_fence, parse_standby_lift, parse_unfence, CatchUp, FenceReport,
    FenceToken, StandbyLift,
};
use super::{
    format_lsn, preflight, primary_may_resume_writes, promotion_progress, settled_writable,
    stuck_demotions, target_allows_promotion, PromotionProgress, SwitchoverRefusal,
};
use crate::externalsvc::postgres_role_reconciler::MonitorNode;

/// What a script printed in a member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptOutput {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// What a switchover needs from the platform.
#[async_trait::async_trait]
pub trait SwitchoverHost: Send + Sync {
    /// The monitor's rows now.
    async fn monitor_nodes(&self) -> Result<Vec<MonitorNode>, CommandError>;

    /// Run `operation` in the container of the data member the monitor calls
    /// `nodename`.
    async fn run_in_member(
        &self,
        nodename: &str,
        operation: &ServiceOperation,
    ) -> Result<ScriptOutput, CommandError>;

    /// Call `pgautofailover.perform_promotion(formation, nodename)` on the
    /// monitor. `Ok(true)` when the monitor started the promotion; an error
    /// says whether it may have ([`CommandError::OutcomeUnknown`]).
    async fn perform_promotion(
        &self,
        formation: &str,
        nodename: &str,
    ) -> Result<bool, CommandError>;

    /// The token this switchover's fences carry ([`FenceToken`]).
    fn fence_token(&self) -> FenceToken;
}

/// The bounds of each step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchoverTimings {
    /// One monitor read, one script, or the promotion call.
    pub step: Duration,
    /// How long the target may take to flush the fence position.
    pub catch_up: Duration,
    /// Pause between two catch-up checks or two monitor reads.
    pub poll: Duration,
    /// How long [`supervise_promotion`] follows a promotion. pg_auto_failover
    /// waits up to its demote timeout (30 s) for an old primary that does not
    /// answer before it promotes anyway.
    pub promotion: Duration,
    /// After a promotion call whose answer was lost, how long the monitor's
    /// rows may still change because of it: its statement may still be
    /// running, and commit, after Temps stopped waiting. Until then a monitor
    /// showing no promotion proves nothing, and the fence stays.
    pub promotion_outcome_settles: Duration,
    /// How long [`lift_fence_once_standby`] waits for the old primary to
    /// come back as a standby before it leaves its fence to the next
    /// switchover that promotes it.
    pub rejoin: Duration,
}

impl Default for SwitchoverTimings {
    fn default() -> Self {
        Self {
            step: Duration::from_secs(15),
            catch_up: Duration::from_secs(10),
            poll: Duration::from_millis(200),
            promotion: Duration::from_secs(120),
            promotion_outcome_settles: PROMOTION_OUTCOME_SETTLES,
            rejoin: Duration::from_secs(180),
        }
    }
}

/// A step of the switchover, for errors and the status the console shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SwitchoverStage {
    Preflight,
    Fence,
    CatchUp,
    Promote,
}

impl SwitchoverStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::Fence => "fence",
            Self::CatchUp => "catch-up",
            Self::Promote => "promote",
        }
    }
}

impl std::fmt::Display for SwitchoverStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The state a failed switchover left the old primary in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrimaryAfterFailure {
    /// The failure came before the fence: nothing was changed.
    Untouched,
    /// The fence was lifted: it takes writes again.
    WritableAgain,
    /// The fence could not be lifted; writes to it fail until it is.
    StillReadOnly { reason: String },
    /// The fence was kept: the failover monitor did not confirm the old
    /// primary may take writes again (`reason`). The write guard lifts it
    /// once the monitor shows it as the cluster's settled primary.
    KeptReadOnly { reason: String },
    /// The fence was lifted, but an earlier re-application of it did not
    /// answer (`reason`) and may still apply after the lift. It carries this
    /// switchover's token, so the write guard lifts it if it does.
    MayBeFencedAgain { reason: String },
}

impl PrimaryAfterFailure {
    /// The sentence the operator reads.
    pub fn describe(&self, primary: &str) -> String {
        match self {
            Self::Untouched => format!("Nothing was changed; '{primary}' is still the primary"),
            Self::WritableAgain => format!(
                "'{primary}' was made read-only for the switchover and is writable again; it is \
                 still the primary"
            ),
            Self::StillReadOnly { reason } => format!(
                "'{primary}' is still the primary but is READ-ONLY: Temps could not turn writes \
                 back on ({reason}). Temps keeps retrying while the failover monitor shows it as \
                 the settled primary. To lift it by hand, delete the block from `# temps-fence \
                 begin` to `# temps-fence end` in its pg_hba.conf, set \
                 default_transaction_read_only back to the `prior-read-only` value that block \
                 recorded (`ALTER SYSTEM RESET` only if it says `unset`), then run \
                 `SELECT pg_reload_conf();`"
            ),
            Self::KeptReadOnly { reason } => format!(
                "'{primary}' stays READ-ONLY because the failover monitor does not confirm it \
                 may take writes again ({reason}). Temps lifts the fence once the monitor shows \
                 it as the cluster's settled primary with nothing being promoted"
            ),
            Self::MayBeFencedAgain { reason } => format!(
                "'{primary}' is still the primary and its fence was lifted, but an earlier \
                 re-application of the fence did not answer ({reason}) and may still make it \
                 READ-ONLY. If it does, Temps lifts it again while the failover monitor shows \
                 '{primary}' as the settled primary"
            ),
        }
    }
}

/// Why a switchover did not start.
#[derive(Debug, thiserror::Error)]
pub enum SwitchoverError {
    #[error("switchover refused before any change: {0}")]
    Refused(#[from] SwitchoverRefusal),

    #[error("switchover from primary '{primary}' stopped at the {stage} step: {reason}")]
    Failed {
        stage: SwitchoverStage,
        primary: String,
        reason: String,
        primary_after: PrimaryAfterFailure,
    },
}

/// A promotion the monitor accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchoverStarted {
    pub formation: String,
    pub primary: String,
    pub target: String,
    /// Every write the primary acknowledged ends at or below this position.
    pub fence_lsn: u64,
    /// Where the target had flushed when the promotion was asked for.
    pub target_flushed: u64,
    /// Client sessions the fence ended.
    pub sessions_ended: u32,
    /// Set when the promotion call failed and the monitor could not be read
    /// afterwards, so whether it took the promotion is unknown: why. The
    /// fence stays and [`supervise_promotion`] finds out.
    pub unconfirmed: Option<String>,
}

/// Run `future` within `limit`. Past it the command was sent but its
/// answer is lost: [`CommandError::OutcomeUnknown`].
async fn bounded<T>(
    limit: Duration,
    what: &str,
    future: impl Future<Output = Result<T, CommandError>>,
) -> Result<T, CommandError> {
    tokio::time::timeout(limit, future)
        .await
        .unwrap_or_else(|_| {
            Err(CommandError::OutcomeUnknown {
                command: what.to_string(),
                reason: format!("no answer within {}s", limit.as_secs()),
            })
        })
}

/// Run `operation` in `nodename` within `limit`, and read its result with
/// `parse`.
async fn run_checked<T>(
    host: &dyn SwitchoverHost,
    limit: Duration,
    nodename: &str,
    what: &str,
    operation: &ServiceOperation,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, MemberScriptError> {
    let output = bounded(limit, what, host.run_in_member(nodename, operation))
        .await
        .map_err(|source| MemberScriptError::Command {
            what: what.to_string(),
            member: nodename.to_string(),
            source,
        })?;
    if output.exit_code != 0 {
        let detail = if output.stderr.trim().is_empty() {
            output.stdout.trim()
        } else {
            output.stderr.trim()
        };
        return Err(MemberScriptError::Exited {
            what: what.to_string(),
            member: nodename.to_string(),
            exit_code: output.exit_code,
            detail: detail.to_string(),
        });
    }
    parse(&output.stdout).map_err(|reason| MemberScriptError::Unparsed {
        what: what.to_string(),
        member: nodename.to_string(),
        reason,
    })
}

/// Undo the fence on `primary` for a switchover that stopped: only once a
/// fresh monitor read confirms it may take writes again
/// ([`primary_may_resume_writes`]); otherwise it stays read-only.
async fn release_fence(
    host: &dyn SwitchoverHost,
    timings: &SwitchoverTimings,
    primary: &str,
) -> PrimaryAfterFailure {
    match read_monitor(host, timings).await {
        Ok(nodes) if primary_may_resume_writes(&nodes, primary) => {
            lift_fence(host, timings, primary).await
        }
        Ok(nodes) => keep_fence(primary, format!("it shows {}", describe(&nodes))),
        Err(error) => keep_fence(primary, format!("it could not be read: {error}")),
    }
}

fn keep_fence(primary: &str, reason: String) -> PrimaryAfterFailure {
    warn!(primary, %reason, "Keeping the switchover fence: the failover monitor does not confirm the primary may take writes again");
    PrimaryAfterFailure::KeptReadOnly { reason }
}

/// Lift the fence on `primary` unconditionally: callers have confirmed it
/// may take writes ([`release_fence`]) or that it is a standby.
async fn lift_fence(
    host: &dyn SwitchoverHost,
    timings: &SwitchoverTimings,
    primary: &str,
) -> PrimaryAfterFailure {
    let lifted = run_checked(
        host,
        timings.step,
        primary,
        "lifting the read-only fence",
        &ServiceOperation::LiftPrimaryFence {
            token: host.fence_token().into(),
        },
        parse_unfence,
    )
    .await;
    match lifted {
        Ok(()) => PrimaryAfterFailure::WritableAgain,
        Err(error) => {
            warn!(primary, %error, "Could not lift the switchover fence; the primary stays read-only");
            PrimaryAfterFailure::StillReadOnly {
                reason: error.to_string(),
            }
        }
    }
}

/// The monitor's rows, within the step bound.
async fn read_monitor(
    host: &dyn SwitchoverHost,
    timings: &SwitchoverTimings,
) -> Result<Vec<MonitorNode>, CommandError> {
    bounded(timings.step, "the failover monitor", host.monitor_nodes()).await
}

/// After the fence: the monitor must still show the same pair, settled.
/// The primary's replication may read asynchronous by now and the target
/// trail a little (the fence stopped writes, and the catch-up wait covers
/// both), but nothing else is relaxed: no member is moving; the fenced
/// member is the only writable one and still in state `primary` (a
/// `wait_primary` means the monitor no longer counts the standby as
/// synchronous); and the target is still one the monitor may promote.
fn recheck(nodes: &[MonitorNode], primary: &str, target: &str) -> Result<(), SwitchoverRefusal> {
    if let Some(moving) = nodes.iter().find(|n| n.reported_state != n.goal_state) {
        return Err(SwitchoverRefusal::InTransition {
            node: moving.nodename.clone(),
            reported: moving.reported_state.clone(),
            goal: moving.goal_state.clone(),
        });
    }
    let writers: Vec<&MonitorNode> = nodes.iter().filter(|n| settled_writable(n)).collect();
    if !matches!(writers.as_slice(), [only] if only.nodename == primary) {
        return Err(SwitchoverRefusal::NoSettledPrimary {
            found: if writers.is_empty() {
                "no writable node".to_string()
            } else {
                writers
                    .iter()
                    .map(|n| format!("'{}' as '{}'", n.nodename, n.reported_state))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        });
    }
    if let Some(fenced) = writers.first() {
        if fenced.reported_state != "primary" {
            return Err(SwitchoverRefusal::PrimaryNotSynchronousState {
                primary: fenced.nodename.clone(),
                reported: fenced.reported_state.clone(),
            });
        }
    }
    let target_node = nodes.iter().find(|n| n.nodename == target).ok_or_else(|| {
        SwitchoverRefusal::TargetNotListed {
            target: target.to_string(),
        }
    })?;
    target_allows_promotion(target_node).map(|_| ())
}

/// Preflight, fence, catch up and ask the monitor to promote the member
/// `is_target` picks (`target_label` names it in messages). Returns once the
/// monitor accepted the promotion; [`supervise_promotion`] follows the rest.
pub async fn start_switchover(
    host: &dyn SwitchoverHost,
    target_label: &str,
    is_target: impl Fn(&str) -> bool,
    timings: &SwitchoverTimings,
    on_stage: &(dyn Fn(SwitchoverStage) + Send + Sync),
) -> Result<SwitchoverStarted, SwitchoverError> {
    // ---- 1. preflight: nothing changes if this fails ----
    on_stage(SwitchoverStage::Preflight);
    let nodes = read_monitor(host, timings)
        .await
        .map_err(|error| SwitchoverError::Failed {
            stage: SwitchoverStage::Preflight,
            primary: String::new(),
            reason: format!("could not read the failover monitor: {error}"),
            primary_after: PrimaryAfterFailure::Untouched,
        })?;
    let pair = preflight(&nodes, target_label, &is_target)?;
    let primary = pair.primary.nodename.clone();
    let target = pair.target.nodename.clone();
    let target_nodeid = pair.target.nodeid;
    let formation = pair.target.formation.clone();

    // ---- 1b. lift a fence the target kept from when it was a primary ----
    //
    // Before the primary is touched, so it costs no write time: promoted
    // with it, the target would refuse every app login until the write
    // guard lifted it.
    let lifted = run_checked(
        host,
        timings.step,
        &target,
        "lifting an earlier fence from the target",
        &ServiceOperation::LiftStandbyFence {
            token: host.fence_token().into(),
        },
        parse_standby_lift,
    )
    .await;
    let lifted_from = matches!(lifted, Ok(StandbyLift::Lifted)).then(|| target.clone());
    match lifted {
        Ok(StandbyLift::Unfenced) => {}
        Ok(StandbyLift::Lifted) => {
            info!(
                target,
                "Lifted a read-only fence the switchover's target kept from when it was a primary"
            );
        }
        Ok(StandbyLift::Newer) => {
            return Err(SwitchoverRefusal::TargetStillFenced {
                target,
                reason: "a fence issued after this switchover's check is in place".to_string(),
            }
            .into());
        }
        Ok(StandbyLift::NotInRecovery) => {
            return Err(SwitchoverRefusal::TargetStillFenced {
                target,
                reason: "PostgreSQL says it is not in recovery, so it is not a standby".to_string(),
            }
            .into());
        }
        Err(error) => {
            if let Some(refusal) = error.refusal().cloned() {
                return Err(SwitchoverRefusal::OperationRefused {
                    member: target,
                    refusal,
                    lifted_from: None,
                }
                .into());
            }
            return Err(SwitchoverRefusal::TargetStillFenced {
                target,
                reason: error.to_string(),
            }
            .into());
        }
    }

    let failed = |stage, reason: String, primary_after| SwitchoverError::Failed {
        stage,
        primary: primary.clone(),
        reason,
        primary_after,
    };

    // ---- 2. fence the primary ----
    on_stage(SwitchoverStage::Fence);
    let fenced = run_checked(
        host,
        timings.step,
        &primary,
        "making the primary read-only",
        &ServiceOperation::FencePrimary {
            token: host.fence_token().into(),
        },
        parse_fence,
    )
    .await;
    let (fence_lsn, sessions_ended) = match fenced {
        Ok(FenceReport::Fenced {
            lsn,
            sessions_ended,
        }) => (lsn, sessions_ended),
        Ok(FenceReport::InRecovery) => {
            let after = lift_fence(host, timings, &primary).await;
            return Err(failed(
                SwitchoverStage::Fence,
                format!("'{primary}' is in recovery: the monitor's primary is a standby"),
                after,
            ));
        }
        Err(error) if error.changed_nothing() => {
            if let Some(refusal) = error.refusal().cloned() {
                return Err(SwitchoverRefusal::OperationRefused {
                    member: primary.clone(),
                    refusal,
                    lifted_from,
                }
                .into());
            }
            return Err(failed(
                SwitchoverStage::Fence,
                error.to_string(),
                PrimaryAfterFailure::Untouched,
            ));
        }
        Err(error) if error.outcome_unknown() => {
            // The fence may still be applying: an unfence now could run
            // before it and be overtaken. It records itself in pg_hba.conf
            // first, so the write guard finds it and lifts it once the
            // monitor confirms the primary may take writes.
            let after = keep_fence(
                &primary,
                "the fence did not answer in time and may still be applying; the write guard \
                 lifts it once the failover monitor confirms the primary may take writes"
                    .to_string(),
            );
            return Err(failed(SwitchoverStage::Fence, error.to_string(), after));
        }
        Err(error) => {
            // The fence stopped part way (read-only set, sessions not
            // ended): undo it once the monitor confirms that is safe.
            let after = release_fence(host, timings, &primary).await;
            return Err(failed(SwitchoverStage::Fence, error.to_string(), after));
        }
    };
    info!(
        primary,
        target,
        fence_lsn = %format_lsn(fence_lsn),
        sessions_ended,
        "Switchover: primary is read-only; waiting for the target to flush its last write"
    );

    // ---- 3. the monitor must still show the same settled pair ----
    let recheck_result = match read_monitor(host, timings).await {
        Ok(nodes) => recheck(&nodes, &primary, &target).map_err(|r| r.to_string()),
        Err(error) => Err(format!("could not read the failover monitor: {error}")),
    };
    if let Err(reason) = recheck_result {
        let after = release_fence(host, timings, &primary).await;
        return Err(failed(
            SwitchoverStage::Fence,
            format!("the cluster changed while '{primary}' was being fenced: {reason}"),
            after,
        ));
    }

    // ---- 4. the target must hold every acknowledged write ----
    on_stage(SwitchoverStage::CatchUp);
    let deadline = Instant::now() + timings.catch_up;
    let catch_up = ServiceOperation::CheckStandbyCatchUp {
        standby_node_id: target_nodeid,
        fence_lsn,
    };
    let target_flushed = loop {
        let checked = run_checked(
            host,
            timings.step,
            &primary,
            "checking the target's replication",
            &catch_up,
            parse_catch_up,
        )
        .await;
        let last = match checked {
            Ok(CatchUp::Reached { flushed }) => break flushed,
            Ok(CatchUp::Behind { flushed }) => format!("flushed up to {}", format_lsn(flushed)),
            Ok(CatchUp::NotStreaming) => "not streaming from the primary".to_string(),
            // Asking again after a refusal gets the same answer, and the
            // primary is read-only meanwhile.
            Err(error) => match error.refusal() {
                Some(refusal) => {
                    let after = release_fence(host, timings, &primary).await;
                    return Err(failed(
                        SwitchoverStage::CatchUp,
                        format!(
                            "'{primary}' could not be asked whether '{target}' caught up: {}",
                            refusal.with_remedy()
                        ),
                        after,
                    ));
                }
                None => error.to_string(),
            },
        };
        if Instant::now() >= deadline {
            let after = release_fence(host, timings, &primary).await;
            return Err(failed(
                SwitchoverStage::CatchUp,
                format!(
                    "'{target}' did not flush the primary's last write ({}) within {}s: {last}",
                    format_lsn(fence_lsn),
                    timings.catch_up.as_secs()
                ),
                after,
            ));
        }
        tokio::time::sleep(timings.poll).await;
    };

    // ---- 5. promote ----
    on_stage(SwitchoverStage::Promote);
    // The catch-up can take seconds, in which the target can lose its
    // candidacy (a priority set to 0, a failed health check) or the cluster
    // change: read the monitor again, as close to the call as possible.
    let recheck_result = match read_monitor(host, timings).await {
        Ok(nodes) => recheck(&nodes, &primary, &target).map_err(|r| r.to_string()),
        Err(error) => Err(format!("could not read the failover monitor: {error}")),
    };
    if let Err(reason) = recheck_result {
        let after = release_fence(host, timings, &primary).await;
        return Err(failed(
            SwitchoverStage::Promote,
            format!(
                "the failover monitor no longer allows promoting '{target}' after it caught up: \
                 {reason}"
            ),
            after,
        ));
    }
    let promoted = bounded(
        timings.step,
        "the failover monitor's perform_promotion",
        host.perform_promotion(&formation, &target),
    )
    .await;
    let started = SwitchoverStarted {
        formation: formation.clone(),
        primary: primary.clone(),
        target: target.clone(),
        fence_lsn,
        target_flushed,
        sessions_ended,
        unconfirmed: None,
    };
    match promoted {
        Ok(true) => Ok(started),
        Ok(false) => {
            let after = release_fence(host, timings, &primary).await;
            Err(failed(
                SwitchoverStage::Promote,
                format!("the failover monitor did not start a promotion of '{target}'"),
                after,
            ))
        }
        Err(error) if error.changed_nothing() => {
            // The call never reached the monitor, or the monitor refused it
            // and rolled it back: no promotion is coming.
            let after = release_fence(host, timings, &primary).await;
            Err(failed(SwitchoverStage::Promote, error.to_string(), after))
        }
        Err(error) => {
            // The call may have committed although its answer was lost, and
            // its statement may still be running: a monitor read now could
            // show no promotion and be wrong a moment later. The fence stays;
            // supervision trusts a monitor showing none only once the
            // statement has surely ended.
            warn!(primary, target, %error, "The promotion call's answer was lost; keeping the fence until the failover monitor shows whether it took the promotion");
            Ok(SwitchoverStarted {
                unconfirmed: Some(error.to_string()),
                ..started
            })
        }
    }
}

/// How a promotion the monitor accepted ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionEnd {
    /// The target takes writes.
    Completed,
    /// The monitor gave the old primary back its writable state; the fence
    /// was lifted (or could not be: `primary_after`).
    Abandoned { primary_after: PrimaryAfterFailure },
    /// Not done within [`SwitchoverTimings::promotion`]. The old primary
    /// stays read-only.
    Stalled { last_seen: String },
}

/// What became of the old primary's fence after a completed promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldPrimaryFence {
    /// It came back as a standby and its fence was lifted.
    Lifted,
    /// It came back as a standby without a fence (a rejoin that copied the
    /// new primary's configuration replaced it).
    NoFence,
    /// It holds a fence issued after this lift: left alone.
    Newer,
    /// PostgreSQL says it is not in recovery: it was promoted again since,
    /// and its fence is the write guard's (or that switchover's) to lift.
    NotStandby,
    /// It did not come back as a standby within [`SwitchoverTimings::rejoin`],
    /// or its fence could not be lifted (`reason`). It stays fenced, taking
    /// no write and serving no read, until a switchover promotes it (which
    /// lifts it first) or a failover does (then the write guard lifts it).
    Kept { reason: String },
}

impl OldPrimaryFence {
    /// The sentence the operator reads.
    pub fn describe(&self, old_primary: &str) -> String {
        match self {
            Self::Lifted => {
                format!("'{old_primary}' is back as a standby and its read-only fence was lifted")
            }
            Self::NoFence => format!("'{old_primary}' is back as a standby"),
            Self::Newer => format!(
                "'{old_primary}' is back as a standby; a fence applied to it since was left in \
                 place"
            ),
            Self::NotStandby => format!(
                "'{old_primary}' was promoted again before its fence was lifted; Temps lifts it \
                 once the failover monitor shows it as the settled primary"
            ),
            Self::Kept { reason } => format!(
                "'{old_primary}' still carries the switchover's read-only fence ({reason}): it \
                 refuses app connections until a switchover promotes it, which lifts the fence \
                 first"
            ),
        }
    }
}

/// Whether the monitor shows `nodename` back as a standby after its
/// demotion: reporting `catchingup` or `secondary`, the states of a member
/// running PostgreSQL in recovery and streaming from the new primary.
fn back_as_standby(nodes: &[MonitorNode], nodename: &str) -> bool {
    nodes.iter().any(|n| {
        n.nodename == nodename
            && matches!(n.reported_state.as_str(), "catchingup" | "secondary")
            && matches!(n.goal_state.as_str(), "catchingup" | "secondary")
    })
}

/// After a completed promotion, lift the old primary's fence once it is a
/// standby (F-ha-22). The monitor read decides when to try; the lift
/// itself checks, under the fence lock, that PostgreSQL is in recovery,
/// and never touches a member that is not: a member in recovery takes no
/// write, so its fence protects nothing. Waits at most
/// [`SwitchoverTimings::rejoin`] for the monitor to show it back.
pub async fn lift_fence_once_standby(
    host: &dyn SwitchoverHost,
    old_primary: &str,
    timings: &SwitchoverTimings,
) -> OldPrimaryFence {
    let deadline = Instant::now() + timings.rejoin;
    loop {
        let last = match read_monitor(host, timings).await {
            Ok(nodes) if back_as_standby(&nodes, old_primary) => {
                let lifted = run_checked(
                    host,
                    timings.step,
                    old_primary,
                    "lifting the old primary's fence",
                    &ServiceOperation::LiftStandbyFence {
                        token: host.fence_token().into(),
                    },
                    parse_standby_lift,
                )
                .await;
                match lifted {
                    Ok(StandbyLift::Lifted) => return OldPrimaryFence::Lifted,
                    Ok(StandbyLift::Unfenced) => return OldPrimaryFence::NoFence,
                    Ok(StandbyLift::Newer) => return OldPrimaryFence::Newer,
                    Ok(StandbyLift::NotInRecovery) => return OldPrimaryFence::NotStandby,
                    // Its PostgreSQL restarting as a standby also lands here.
                    Err(error) => error.to_string(),
                }
            }
            Ok(nodes) => format!(
                "the failover monitor shows {} instead of it back as a standby",
                describe(&nodes)
            ),
            Err(error) => format!("the failover monitor could not be read: {error}"),
        };
        if Instant::now() >= deadline {
            warn!(old_primary, reason = %last, "The old primary's switchover fence was not lifted");
            return OldPrimaryFence::Kept {
                reason: format!("within {}s: {last}", timings.rejoin.as_secs()),
            };
        }
        tokio::time::sleep(timings.poll.max(Duration::from_millis(500))).await;
    }
}

/// What one monitor row says, for messages.
fn describe(nodes: &[MonitorNode]) -> String {
    nodes
        .iter()
        .map(|n| format!("{} {} -> {}", n.nodename, n.reported_state, n.goal_state))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Follow a started promotion to its end. While the monitor is demoting the
/// old primary but it still reports a writable state (the F-ha-21 keeper
/// that cannot reach `demote_timeout`), the fence is applied again every
/// `refence_every`, ending any session that started since.
pub async fn supervise_promotion(
    host: &dyn SwitchoverHost,
    started: &SwitchoverStarted,
    timings: &SwitchoverTimings,
) -> PromotionEnd {
    let refence_every = Duration::from_secs(5);
    let deadline = Instant::now() + timings.promotion;
    // A promotion call whose answer was lost may still commit until its
    // statement has surely ended: until then "no promotion" is not final.
    let abandoned_is_final_at = if started.unconfirmed.is_some() {
        Instant::now() + timings.promotion_outcome_settles
    } else {
        Instant::now()
    };
    let mut last_fence = Instant::now();
    // A re-fence whose answer was lost may still be waiting for the fence
    // lock, and apply after a lift: the lift cannot be reported final.
    let mut refence_in_doubt: Option<String> = None;
    loop {
        // When the read began, not when it answered: a read that began
        // before the cutoff may show rows from before the promotion
        // committed, however late its answer comes.
        let read_began = Instant::now();
        let last_seen = match read_monitor(host, timings).await {
            Ok(nodes) => {
                match promotion_progress(&nodes, &started.primary, &started.target) {
                    PromotionProgress::Promoted => return PromotionEnd::Completed,
                    PromotionProgress::Abandoned if read_began >= abandoned_is_final_at => {
                        let primary_after = match (
                            lift_fence(host, timings, &started.primary).await,
                            refence_in_doubt,
                        ) {
                            (PrimaryAfterFailure::WritableAgain, Some(reason)) => {
                                PrimaryAfterFailure::MayBeFencedAgain { reason }
                            }
                            (after, _) => after,
                        };
                        return PromotionEnd::Abandoned { primary_after };
                    }
                    PromotionProgress::Abandoned | PromotionProgress::InProgress => {}
                }
                let old_stuck = stuck_demotions(&nodes)
                    .iter()
                    .any(|n| n.nodename == started.primary);
                if old_stuck && last_fence.elapsed() >= refence_every {
                    last_fence = Instant::now();
                    if let Err(error) = run_checked(
                        host,
                        timings.step,
                        &started.primary,
                        "re-applying the read-only fence",
                        &ServiceOperation::FencePrimary {
                            token: host.fence_token().into(),
                        },
                        parse_fence,
                    )
                    .await
                    {
                        // Stopped PostgreSQL (the keeper finally demoting it)
                        // also lands here: nothing takes writes then.
                        info!(primary = %started.primary, %error, "Could not re-apply the fence to the old primary");
                        if error.outcome_unknown() {
                            refence_in_doubt = Some(error.to_string());
                        }
                    }
                }
                describe(&nodes)
            }
            Err(error) => format!("monitor unreadable: {error}"),
        };
        if Instant::now() >= deadline {
            return PromotionEnd::Stalled { last_seen };
        }
        tokio::time::sleep(timings.poll.max(Duration::from_millis(500))).await;
    }
}

#[cfg(test)]
mod tests;
