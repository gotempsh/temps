// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A switchover as Temps runs it, over [`SwitchoverHost`] so the control plane
//! and the Docker regression test drive the very same steps:
//!
//! 1. **Preflight** ([`super::preflight`]): the monitor shows a settled,
//!    synchronous primary and a healthy, caught-up secondary target.
//! 2. **Fence** the primary ([`super::fence::FENCE_SCRIPT`]): read-only, its
//!    client sessions ended, the WAL position after that recorded.
//! 3. **Re-check** the monitor: if the primary left synchronous mode or the
//!    target is no longer a settled secondary, abort.
//! 4. **Catch up**: wait until the target has flushed that position.
//! 5. **Promote** with `pgautofailover.perform_promotion`, a bounded call.
//!
//! A failure in 1 changes nothing. A failure in 2–5 before the monitor took
//! the promotion lifts the fence, so the cluster is back as it was. Once the
//! monitor took it, the fence stays: the old primary is being demoted and
//! must take no write, whatever state its keeper ends up in. Every step is
//! bounded ([`SwitchoverTimings`]), so the request that runs this returns in
//! well under a minute; [`supervise_promotion`] follows the rest.

use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;
use tracing::{info, warn};

use super::fence::{
    catch_up_script, parse_catch_up, parse_fence, parse_unfence, CatchUp, FenceReport,
    FENCE_SCRIPT, UNFENCE_SCRIPT,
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
    async fn monitor_nodes(&self) -> Result<Vec<MonitorNode>, String>;

    /// Run `script` with `sh -c` as the `postgres` user in the container of
    /// the data member the monitor calls `nodename`.
    async fn run_in_member(&self, nodename: &str, script: &str) -> Result<ScriptOutput, String>;

    /// Call `pgautofailover.perform_promotion(formation, nodename)` on the
    /// monitor. `Ok(true)` when the monitor started the promotion.
    async fn perform_promotion(&self, formation: &str, nodename: &str) -> Result<bool, String>;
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
}

impl Default for SwitchoverTimings {
    fn default() -> Self {
        Self {
            step: Duration::from_secs(15),
            catch_up: Duration::from_secs(10),
            poll: Duration::from_millis(200),
            promotion: Duration::from_secs(120),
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
                 back on ({reason}). Run `ALTER SYSTEM RESET default_transaction_read_only; \
                 SELECT pg_reload_conf();` on it, or retry the switchover"
            ),
            Self::KeptReadOnly { reason } => format!(
                "'{primary}' stays READ-ONLY because the failover monitor does not confirm it \
                 may take writes again ({reason}). Temps lifts the fence once the monitor shows \
                 it as the cluster's settled primary with nothing being promoted"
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

/// Run `future` within `limit`, as `Err(what timed out)` past it.
async fn bounded<T>(
    limit: Duration,
    what: &str,
    future: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(limit, future)
        .await
        .unwrap_or_else(|_| Err(format!("{what} did not answer within {}s", limit.as_secs())))
}

/// Run `script` in `nodename` within `limit`; a non-zero exit is an error
/// that quotes the script's stderr.
async fn run_checked(
    host: &dyn SwitchoverHost,
    limit: Duration,
    nodename: &str,
    what: &str,
    script: &str,
) -> Result<String, String> {
    let output = bounded(limit, what, host.run_in_member(nodename, script)).await?;
    if output.exit_code != 0 {
        let detail = if output.stderr.trim().is_empty() {
            output.stdout.trim()
        } else {
            output.stderr.trim()
        };
        return Err(format!(
            "{what} on '{nodename}' exited with {}: {detail}",
            output.exit_code
        ));
    }
    Ok(output.stdout)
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
        Err(reason) => keep_fence(primary, format!("it could not be read: {reason}")),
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
        UNFENCE_SCRIPT,
    )
    .await
    .and_then(|stdout| parse_unfence(&stdout));
    match lifted {
        Ok(()) => PrimaryAfterFailure::WritableAgain,
        Err(reason) => {
            warn!(primary, %reason, "Could not lift the switchover fence; the primary stays read-only");
            PrimaryAfterFailure::StillReadOnly { reason }
        }
    }
}

/// The monitor's rows, within the step bound.
async fn read_monitor(
    host: &dyn SwitchoverHost,
    timings: &SwitchoverTimings,
) -> Result<Vec<MonitorNode>, String> {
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
        .map_err(|reason| SwitchoverError::Failed {
            stage: SwitchoverStage::Preflight,
            primary: String::new(),
            reason: format!("could not read the failover monitor: {reason}"),
            primary_after: PrimaryAfterFailure::Untouched,
        })?;
    let pair = preflight(&nodes, target_label, &is_target)?;
    let primary = pair.primary.nodename.clone();
    let target = pair.target.nodename.clone();
    let target_nodeid = pair.target.nodeid;
    let formation = pair.target.formation.clone();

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
        FENCE_SCRIPT,
    )
    .await
    .and_then(|stdout| parse_fence(&stdout));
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
        Err(reason) => {
            // The fence may have half-applied (read-only set, sessions not
            // ended): undo it once the monitor confirms that is safe.
            let after = release_fence(host, timings, &primary).await;
            return Err(failed(SwitchoverStage::Fence, reason, after));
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
        Err(reason) => Err(format!("could not read the failover monitor: {reason}")),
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
    let script = catch_up_script(target_nodeid, fence_lsn);
    let target_flushed = loop {
        let checked = run_checked(
            host,
            timings.step,
            &primary,
            "checking the target's replication",
            &script,
        )
        .await
        .and_then(|stdout| parse_catch_up(&stdout));
        let last = match checked {
            Ok(CatchUp::Reached { flushed }) => break flushed,
            Ok(CatchUp::Behind { flushed }) => format!("flushed up to {}", format_lsn(flushed)),
            Ok(CatchUp::NotStreaming) => "not streaming from the primary".to_string(),
            Err(reason) => reason,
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
        Err(reason) => {
            // The call may have committed although its answer was lost. Only
            // a monitor read showing the old primary kept as primary proves
            // it did not: anything else keeps the fence, because a fence
            // lifted under a promotion that goes ahead lets the old primary
            // acknowledge writes the new one never gets.
            match read_monitor(host, timings).await {
                Ok(nodes)
                    if promotion_progress(&nodes, &primary, &target)
                        == PromotionProgress::Abandoned =>
                {
                    let after = lift_fence(host, timings, &primary).await;
                    Err(failed(SwitchoverStage::Promote, reason, after))
                }
                Ok(_) => {
                    warn!(primary, target, %reason, "The promotion call failed but the monitor is promoting the target; keeping the fence");
                    Ok(started)
                }
                Err(read) => {
                    warn!(primary, target, %reason, %read, "The promotion call failed and the monitor cannot be read; keeping the fence until the monitor shows whether it took the promotion");
                    Ok(SwitchoverStarted {
                        unconfirmed: Some(format!(
                            "the promotion call failed ({reason}) and the failover monitor \
                             could not be read afterwards ({read})"
                        )),
                        ..started
                    })
                }
            }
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
    let mut last_fence = Instant::now();
    loop {
        let last_seen = match read_monitor(host, timings).await {
            Ok(nodes) => {
                match promotion_progress(&nodes, &started.primary, &started.target) {
                    PromotionProgress::Promoted => return PromotionEnd::Completed,
                    PromotionProgress::Abandoned => {
                        let primary_after = lift_fence(host, timings, &started.primary).await;
                        return PromotionEnd::Abandoned { primary_after };
                    }
                    PromotionProgress::InProgress => {}
                }
                let old_stuck = stuck_demotions(&nodes)
                    .iter()
                    .any(|n| n.nodename == started.primary);
                if old_stuck && last_fence.elapsed() >= refence_every {
                    last_fence = Instant::now();
                    if let Err(reason) = run_checked(
                        host,
                        timings.step,
                        &started.primary,
                        "re-applying the read-only fence",
                        FENCE_SCRIPT,
                    )
                    .await
                    {
                        // Stopped PostgreSQL (the keeper finally demoting it)
                        // also lands here: nothing takes writes then.
                        info!(primary = %started.primary, %reason, "Could not re-apply the fence to the old primary");
                    }
                }
                describe(&nodes)
            }
            Err(reason) => format!("monitor unreadable: {reason}"),
        };
        if Instant::now() >= deadline {
            return PromotionEnd::Stalled { last_seen };
        }
        tokio::time::sleep(timings.poll.max(Duration::from_millis(500))).await;
    }
}

#[cfg(test)]
mod tests;
